//! An evidence pack as one `.zip` archive.
//!
//! The files go in as they are (stored, not compressed: clips and JPEGs do
//! not get smaller), at the archive's root under their paths in the pack
//! (`clips/…`, `summary.json`, `evidence-pack.manifest.json`), so the
//! archive unpacks to a folder that checks like a pack saved as one. Entries
//! of 4 GiB and more use ZIP64. The archive is written to `<name>.zip.part`,
//! flushed to disk and only then renamed: a failed or cancelled archive is
//! never left under its name. Each staged file is removed once it is in the
//! archive, so a pack needs little more room than itself while archiving.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use zip::write::SimpleFileOptions;
use zip::CompressionMethod;

use super::layout;
use crate::export::ExportError;

/// Entries this large or larger need ZIP64.
const ZIP64_FROM: u64 = 0xFFFF_FFFF;

/// When the entries say they were written: the pack's export time in UTC
/// (ZIP times have no zone), or 1980-01-01 when it cannot be said.
fn entry_time(exported_at_ms: i64) -> zip::DateTime {
    let at = time::OffsetDateTime::from_unix_timestamp(exported_at_ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    zip::DateTime::from_date_and_time(
        u16::try_from(at.year()).unwrap_or(1980),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
    )
    .unwrap_or_default()
}

/// Archive the staged pack `files` (paths in the pack, under `staging`) as
/// `destination`; `progress` hears the fraction archived. Never writes over
/// an existing file. On error nothing is left at `destination` (the
/// caller removes the staging folder).
pub fn archive(
    staging: &Path,
    files: &[String],
    destination: &Path,
    exported_at_ms: i64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<(), ExportError> {
    if destination.exists() {
        return Err(ExportError::Output(format!(
            "{} already exists; an evidence pack is never saved over anything",
            destination.display()
        )));
    }
    let part = layout::archive_part(destination);
    let result =
        write_archive(staging, files, &part, exported_at_ms, cancel, progress).and_then(|()| {
            if destination.exists() {
                return Err(ExportError::Output(format!(
                    "{} appeared while the pack was made",
                    destination.display()
                )));
            }
            std::fs::rename(&part, destination).map_err(ExportError::from)
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

fn write_archive(
    staging: &Path,
    files: &[String],
    part: &Path,
    exported_at_ms: i64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<(), ExportError> {
    let failed = |error: zip::result::ZipError| ExportError::Output(error.to_string());
    let file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(part)?;
    let mut writer = zip::ZipWriter::new(std::io::BufWriter::new(file));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(entry_time(exported_at_ms))
        .unix_permissions(0o644);
    let total = files.len().max(1) as f64;
    for (done, name) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExportError::Cancelled);
        }
        let source = crate::export::signing::pack_path(staging, name);
        let size = std::fs::metadata(&source)?.len();
        writer
            .start_file(name.as_str(), options.large_file(size >= ZIP64_FROM))
            .map_err(failed)?;
        let mut input = std::fs::File::open(&source)?;
        copy_cancellable(&mut input, &mut writer, cancel)?;
        drop(input);
        std::fs::remove_file(&source)?;
        progress((done + 1) as f64 / total);
    }
    let mut inner = writer.finish().map_err(failed)?;
    inner.flush()?;
    let file = inner
        .into_inner()
        .map_err(|error| ExportError::Io(error.into_error()))?;
    file.sync_all()?;
    Ok(())
}

/// Copy `input` into `output`, stopping soon after `cancel` is set.
fn copy_cancellable(
    input: &mut impl std::io::Read,
    output: &mut impl Write,
    cancel: &AtomicBool,
) -> Result<(), ExportError> {
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExportError::Cancelled);
        }
        let read = input.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        output.write_all(buffer.get(..read).unwrap_or_default())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn staged() -> (std::path::PathBuf, Vec<String>) {
        let dir =
            std::env::temp_dir().join(format!("nw-pack-zip-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let staging = layout::make_staging(&dir.join("Evidence")).unwrap();
        std::fs::write(staging.join("clips").join("a.mp4"), b"video bytes").unwrap();
        std::fs::write(staging.join("summary.txt"), b"summary").unwrap();
        let files = layout::files_in(&staging).unwrap();
        (staging, files)
    }

    #[test]
    fn the_archive_holds_every_file_stored_under_its_pack_path() {
        let (staging, files) = staged();
        let destination = staging.parent().unwrap().join("Evidence.zip");
        let mut seen = Vec::new();
        archive(
            &staging,
            &files,
            &destination,
            1_767_225_600_000,
            &AtomicBool::new(false),
            &mut |fraction| seen.push(fraction),
        )
        .unwrap();
        assert_eq!(seen, [0.5, 1.0]);
        assert!(!layout::archive_part(&destination).exists());
        assert!(
            !staging.join("clips").join("a.mp4").exists(),
            "removed once archived"
        );
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&destination).unwrap()).unwrap();
        assert_eq!(archive.len(), 2);
        let mut entry = archive.by_name("clips/a.mp4").unwrap();
        assert_eq!(entry.compression(), CompressionMethod::Stored);
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"video bytes");
        drop(entry);
        let entry = archive.by_name("summary.txt").unwrap();
        let modified = entry.last_modified().unwrap();
        assert_eq!(
            (modified.year(), modified.month(), modified.day()),
            (2026, 1, 1)
        );
        std::fs::remove_dir_all(staging.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_cancelled_archive_leaves_nothing_under_its_name() {
        let (staging, files) = staged();
        let destination = staging.parent().unwrap().join("Evidence.zip");
        let result = archive(
            &staging,
            &files,
            &destination,
            0,
            &AtomicBool::new(true),
            &mut |_| {},
        );
        assert!(matches!(result, Err(ExportError::Cancelled)));
        assert!(!destination.exists());
        assert!(!layout::archive_part(&destination).exists());
        // And never over an existing file.
        std::fs::write(&destination, b"mine").unwrap();
        let result = archive(
            &staging,
            &files,
            &destination,
            0,
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"mine");
        std::fs::remove_dir_all(staging.parent().unwrap()).unwrap();
    }
}
