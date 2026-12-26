//! Where an evidence pack's files go, and what they are called.
//!
//! A pack is built in a staging folder beside its destination,
//! `.<name>.evidence-pack.part/`, and only moved into place (a folder) or
//! archived (`<name>.zip`, through `<name>.zip.part`) once every file is
//! written: a failed or cancelled pack leaves nothing under its name. The
//! exports folder's cleanup removes a staging folder a crash left behind
//! ([`crate::export::delete_older_than`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::PackFormat;
use crate::export::ExportError;

/// The end of a staging folder's name.
pub const STAGING_SUFFIX: &str = ".evidence-pack.part";
/// The pack's folder of clips.
pub const CLIPS: &str = "clips";
/// Longest part of a pack's name taken from its title (characters).
const MAX_TITLE_CHARS: usize = 40;

/// `text` reduced to characters every file system takes (as clip names
/// are), at most `max` of them; `None` when nothing is left.
fn safe_part(text: &str, max: usize) -> Option<String> {
    let name: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(max)
        .collect();
    let name = name.trim_matches('_');
    (!name.is_empty()).then(|| name.to_owned())
}

/// `Evidence_<YYYY-MM-DD_HH-MM-SS>[_<title>]`, the start in the recorder's
/// time zone (as clip names give it), with `.zip` for an archive.
pub fn pack_name(title: &str, start_ms: i64, format: PackFormat) -> String {
    // A clip name gives the time; its camera part is replaced.
    let clip = crate::export::default_file_name("x", start_ms);
    let stamp = clip
        .strip_prefix("x_")
        .and_then(|rest| rest.strip_suffix(".mp4"))
        .unwrap_or("pack");
    let mut name = format!("Evidence_{stamp}");
    if let Some(title) = safe_part(title, MAX_TITLE_CHARS) {
        name.push('_');
        name.push_str(&title);
    }
    if format == PackFormat::Zip {
        name.push_str(".zip");
    }
    name
}

/// Clip names in one pack, each used once (`Door.mp4`, `Door_2.mp4`; case
/// does not tell names apart, so a pack unpacks the same on Windows).
#[derive(Default)]
pub struct ClipNames(HashSet<String>);

impl ClipNames {
    /// A new name in the pack for `wanted` (`<stem>.mp4`).
    pub fn take(&mut self, wanted: &str) -> String {
        let (stem, extension) = wanted.rsplit_once('.').unwrap_or((wanted, "mp4"));
        let name = (1..)
            .map(|n| {
                if n == 1 {
                    format!("{stem}.{extension}")
                } else {
                    format!("{stem}_{n}.{extension}")
                }
            })
            .find(|candidate| !self.0.contains(&candidate.to_lowercase()))
            .unwrap_or_else(|| wanted.to_owned());
        self.0.insert(name.to_lowercase());
        name
    }
}

/// The destination a request names, checked: absolute, in an existing
/// folder, and new (a pack is never written over anything). An archive's
/// name gets `.zip` when it has none. `None`: a new name in `default_dir`.
pub fn resolve(
    asked: Option<&Path>,
    default_dir: &Path,
    name: &str,
    format: PackFormat,
) -> Result<PathBuf, ExportError> {
    let Some(asked) = asked else {
        std::fs::create_dir_all(default_dir)?;
        return Ok(unused(default_dir, name, format));
    };
    if !asked.is_absolute() {
        return Err(ExportError::Invalid(
            "The evidence pack's destination must be a full path".into(),
        ));
    }
    let mut path = asked.to_path_buf();
    let is_zip = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"));
    if format == PackFormat::Zip && !is_zip {
        let mut file = path.file_name().unwrap_or_default().to_os_string();
        file.push(".zip");
        path.set_file_name(file);
    }
    let Some(file) = path.file_name().and_then(|name| name.to_str()) else {
        return Err(ExportError::Invalid(
            "Choose a name for the evidence pack".into(),
        ));
    };
    if file.ends_with(STAGING_SUFFIX) || file.ends_with(".part") {
        return Err(ExportError::Invalid(
            "Choose another name for the evidence pack".into(),
        ));
    }
    match path.parent() {
        Some(dir) if dir.is_dir() => {}
        _ => {
            return Err(ExportError::Invalid(
                "The folder to save the evidence pack in does not exist".into(),
            ))
        }
    }
    if path.exists() {
        return Err(ExportError::Invalid(format!(
            "{} already exists; an evidence pack is never saved over anything",
            path.display()
        )));
    }
    Ok(path)
}

/// `name` in `dir`, or `name (2)`, `name (3)`… when it, or its staging
/// folder, is taken.
fn unused(dir: &Path, name: &str, format: PackFormat) -> PathBuf {
    let (stem, extension) = match format {
        PackFormat::Zip => (name.strip_suffix(".zip").unwrap_or(name), ".zip"),
        PackFormat::Folder => (name, ""),
    };
    (1..)
        .map(|n| {
            if n == 1 {
                dir.join(format!("{stem}{extension}"))
            } else {
                dir.join(format!("{stem} ({n}){extension}"))
            }
        })
        .find(|candidate| !candidate.exists() && !staging_for(candidate).exists())
        .unwrap_or_else(|| dir.join(name))
}

/// The staging folder of the pack at `destination`.
pub fn staging_for(destination: &Path) -> PathBuf {
    let name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    destination.with_file_name(format!(".{name}{STAGING_SUFFIX}"))
}

/// The file an archive is written to before it is moved into place.
pub fn archive_part(destination: &Path) -> PathBuf {
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    destination.with_file_name(name)
}

/// Make the staging folder of `destination`, with its `clips` folder. A
/// staging folder left by an earlier attempt at the same name goes first.
pub fn make_staging(destination: &Path) -> std::io::Result<PathBuf> {
    let staging = staging_for(destination);
    if staging.is_dir() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir(&staging)?;
    std::fs::create_dir(staging.join(CLIPS))?;
    Ok(staging)
}

/// Remove what a failed or cancelled pack left: its staging folder and a
/// half-written archive. Never the destination itself.
pub fn clean_up(destination: &Path) {
    let staging = staging_for(destination);
    if staging.is_dir() {
        if let Err(error) = std::fs::remove_dir_all(&staging) {
            tracing::warn!(path = %staging.display(), %error, "Could not remove an evidence pack's staging folder");
        }
    }
    let _ = std::fs::remove_file(archive_part(destination));
}

/// Move a finished staging folder to `destination` (never over anything).
pub fn finish_folder(staging: &Path, destination: &Path) -> std::io::Result<()> {
    if destination.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} appeared while the pack was made", destination.display()),
        ));
    }
    std::fs::rename(staging, destination)
}

/// Every file in the staging folder, as paths in the pack (`clips/a.mp4`),
/// sorted.
pub fn files_in(staging: &Path) -> std::io::Result<Vec<String>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(staging)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            for inner in std::fs::read_dir(entry.path())? {
                let inner = inner?;
                if inner.file_type()?.is_file() {
                    files.push(format!("{name}/{}", inner.file_name().to_string_lossy()));
                }
            }
        } else if kind.is_file() {
            files.push(name);
        }
    }
    files.sort();
    Ok(files)
}

/// When anything in a staging folder was last written (a long clip changes
/// its file, not the folder).
pub fn last_written(staging: &Path) -> Option<std::time::SystemTime> {
    let modified = |path: &Path| {
        std::fs::symlink_metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    };
    let inside = [staging.to_path_buf(), staging.join(CLIPS)]
        .into_iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .filter_map(|entry| modified(&entry.path()));
    inside.chain(modified(staging)).max()
}

/// The note of the pack being made: where it goes. A pack may be saved
/// anywhere, so what one cut off by a crash or power cut left is found
/// through it and removed at the next start.
#[derive(Debug, Clone)]
pub struct Unfinished(PathBuf);

impl Unfinished {
    pub fn new(note: PathBuf) -> Self {
        Self(note)
    }

    /// The pack at `destination` is being made.
    pub fn begin(&self, destination: &Path) {
        let note = serde_json::json!({ "destination": destination });
        let written = self
            .0
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&self.0, note.to_string()));
        if let Err(error) = written {
            tracing::debug!(%error, "Could not note the evidence pack being made");
        }
    }

    pub fn end(&self) {
        let _ = std::fs::remove_file(&self.0);
    }

    /// Remove what the noted pack left, on a thread of its own: its folder
    /// may be on a share that does not answer.
    pub fn clean_up_last(&self) {
        let Some(destination) = std::fs::read(&self.0)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|note| Some(PathBuf::from(note.get("destination")?.as_str()?)))
            .filter(|destination| destination.is_absolute() && destination.file_name().is_some())
        else {
            return;
        };
        self.end();
        let spawned = std::thread::Builder::new()
            .name("nw-pack-cleanup".into())
            .spawn(move || {
                tracing::info!(path = %destination.display(), "Removing what an unfinished evidence pack left");
                clean_up(&destination);
            });
        if let Err(error) = spawned {
            tracing::debug!(%error, "An unfinished evidence pack was not removed");
        }
    }
}

/// Whether `name` (a folder in the exports folder) is a pack's staging
/// folder.
pub fn is_staging(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(STAGING_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nw-pack-layout-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn what_a_cut_off_pack_left_goes_at_the_next_start_wherever_it_was_saved() {
        let dir = temp_dir("unfinished");
        let destination = dir.join("Case 12");
        let note = Unfinished::new(dir.join("state/evidence-pack.json"));
        note.begin(&destination);
        make_staging(&destination).unwrap();
        std::fs::write(staging_for(&destination).join("clips/a.mp4"), b"half").unwrap();
        std::fs::write(dir.join("Other.mp4"), b"mine").unwrap();
        note.clean_up_last();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while staging_for(&destination).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!staging_for(&destination).exists());
        assert!(dir.join("Other.mp4").exists());
        assert!(!dir.join("state/evidence-pack.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pack_is_named_by_its_start_and_title() {
        let _zone = crate::local_time::testing::change_blocking();
        crate::local_time::set_zone(Some("Asia/Tokyo")).unwrap();
        // 2026-07-01 23:30:05 UTC.
        let start = 1_782_948_605_000;
        assert_eq!(
            pack_name("", start, PackFormat::Folder),
            "Evidence_2026-07-02_08-30-05"
        );
        assert_eq!(
            pack_name("Break-in / back door!", start, PackFormat::Zip),
            "Evidence_2026-07-02_08-30-05_Break-in___back_door.zip"
        );
        let long = pack_name(&"x".repeat(100), start, PackFormat::Folder);
        assert_eq!(
            long.len(),
            "Evidence_2026-07-02_08-30-05_".len() + MAX_TITLE_CHARS
        );
    }

    #[test]
    fn clip_names_are_used_once_whatever_their_case() {
        let mut names = ClipNames::default();
        assert_eq!(names.take("Door_1.mp4"), "Door_1.mp4");
        assert_eq!(names.take("door_1.mp4"), "door_1_2.mp4");
        assert_eq!(names.take("Door_1.mp4"), "Door_1_3.mp4");
        assert_eq!(names.take("Yard.mp4"), "Yard.mp4");
    }

    #[test]
    fn a_destination_must_be_new_full_and_in_an_existing_folder() {
        let dir = temp_dir("resolve");
        let folder = resolve(None, &dir, "Evidence_a", PackFormat::Folder).unwrap();
        assert_eq!(folder, dir.join("Evidence_a"));
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(
            resolve(None, &dir, "Evidence_a", PackFormat::Folder).unwrap(),
            dir.join("Evidence_a (2)")
        );
        // A staging folder (a pack being made) takes its name too.
        std::fs::create_dir(staging_for(&dir.join("Evidence_b.zip"))).unwrap();
        assert_eq!(
            resolve(None, &dir, "Evidence_b.zip", PackFormat::Zip).unwrap(),
            dir.join("Evidence_b (2).zip")
        );
        assert_eq!(
            resolve(Some(&dir.join("case")), &dir, "", PackFormat::Zip).unwrap(),
            dir.join("case.zip")
        );
        for refused in [
            PathBuf::from("relative"),
            dir.join("missing").join("pack"),
            folder.clone(),
            dir.join("x.zip.part"),
        ] {
            assert!(
                resolve(Some(&refused), &dir, "", PackFormat::Folder).is_err(),
                "{refused:?}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn staging_is_beside_the_destination_and_cleaned_up_without_touching_it() {
        let dir = temp_dir("staging");
        let destination = dir.join("Evidence_c");
        let staging = make_staging(&destination).unwrap();
        assert_eq!(staging, dir.join(".Evidence_c.evidence-pack.part"));
        assert!(is_staging(".Evidence_c.evidence-pack.part"));
        assert!(!is_staging("Evidence_c"));
        std::fs::write(staging.join("summary.txt"), b"x").unwrap();
        std::fs::write(staging.join(CLIPS).join("a.mp4"), b"x").unwrap();
        assert_eq!(files_in(&staging).unwrap(), ["clips/a.mp4", "summary.txt"]);
        // Made again after a crash: the leftover goes.
        let again = make_staging(&destination).unwrap();
        assert!(files_in(&again).unwrap().is_empty());
        std::fs::write(archive_part(&dir.join("Evidence_c.zip")), b"half").unwrap();
        clean_up(&destination);
        clean_up(&dir.join("Evidence_c.zip"));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        let staging = make_staging(&destination).unwrap();
        finish_folder(&staging, &destination).unwrap();
        assert!(destination.join(CLIPS).is_dir());
        let staging = make_staging(&destination).unwrap();
        assert!(
            finish_folder(&staging, &destination).is_err(),
            "never over a pack"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
