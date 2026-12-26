//! Checking an evidence pack against its manifest (`export.verify`,
//! `nw-backend --verify-export`), as a folder or as the `.zip` archive it
//! was saved as.
//!
//! The signature, key and canonical form are checked as for one export
//! ([`signing::open_signed`]); then every file the manifest lists, by its
//! path in the pack, and every file in the pack it does not list (an extra
//! file: reported as `added`). A pack holds at most [`MAX_ENTRIES`] files
//! two folders deep; anything else is not a pack this recorder made.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use ed25519_dalek::VerifyingKey;

use crate::export::signing::{
    self, FileCheck, Signed, Verdict, Verification, PACK_MANIFEST, PACK_SIGNATURE,
};

/// Most files (and folders) a pack checked here may hold.
pub const MAX_ENTRIES: usize = 10_000;
/// `kind` of a pack's verification.
pub const KIND: &str = "evidence_pack";

fn invalid(why: impl Into<String>) -> Verification {
    let mut result = Verification::new(Verdict::Invalid, why);
    result.kind = Some(KIND);
    result
}

/// Whether two paths in a pack are the same file's: case is ignored, so a
/// pack checks the same on Windows as where it was made.
fn key_of(name: &str) -> String {
    name.to_lowercase()
}

/// Check the files of the pack `signed` describes: each listed one through
/// `digest` (`NotFound`: missing), then `present` (every file in the pack)
/// for those it does not list.
fn check_files(
    signed: Signed,
    recorder: Option<&VerifyingKey>,
    container: &'static str,
    mut digest: impl FnMut(&str) -> io::Result<(String, u64)>,
    present: Result<Vec<String>, String>,
) -> Verification {
    let invalid = |why: String| {
        let mut result = invalid(why);
        result.container = Some(container);
        result
    };
    let Some(listed) = signing::field(&signed.manifest, "/files")
        .as_array()
        .filter(|files| !files.is_empty())
    else {
        return invalid("The manifest lists no files.".into());
    };
    let mut result = signed.verification();
    result.kind = Some(KIND);
    result.container = Some(container);
    let mut names = HashSet::new();
    for entry in listed {
        let (Some(name), Some(sha256), Some(size)) = (
            entry["name"].as_str(),
            entry["sha256"].as_str(),
            entry["size"].as_u64(),
        ) else {
            return invalid("A file in the manifest has no name, hash or size.".into());
        };
        if !signing::pack_name_ok(name) || !names.insert(key_of(name)) {
            return invalid(format!("The manifest names the file {name:?} unsafely."));
        }
        let state = match digest(name) {
            Ok((found, length)) if length == size && found.eq_ignore_ascii_case(sha256) => "ok",
            Ok(_) => "changed",
            Err(error) if error.kind() == io::ErrorKind::NotFound => "missing",
            Err(_) => "changed",
        };
        result.files.push(FileCheck {
            name: name.to_owned(),
            state,
        });
    }
    let present = match present {
        Ok(present) => present,
        Err(why) => return invalid(why),
    };
    let mut added: Vec<String> = present
        .into_iter()
        .filter(|name| name != PACK_MANIFEST && name != PACK_SIGNATURE)
        .filter(|name| !names.contains(&key_of(name)))
        .collect();
    added.sort();
    result.files.extend(added.into_iter().map(|name| FileCheck {
        name,
        state: "added",
    }));
    signing::conclude(result, signed, recorder)
}

/// Check the pack folder `root` against its manifest, `signed`.
pub(crate) fn check_folder(
    root: &Path,
    signed: Signed,
    recorder: Option<&VerifyingKey>,
) -> Verification {
    check_files(
        signed,
        recorder,
        "folder",
        |name| signing::digest_file(&signing::pack_path(root, name)),
        files_of(root),
    )
}

/// Every file in the pack folder `root` (paths in the pack), at most two
/// folders deep: a folder deeper down is listed as itself (`clips/more/`).
fn files_of(root: &Path) -> Result<Vec<String>, String> {
    let too_many =
        || format!("The pack holds more than {MAX_ENTRIES} files; it was not made by a recorder.");
    let unreadable = |error: io::Error| format!("The pack's folder could not be read: {error}");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry.file_type().map_err(unreadable)?;
        if kind.is_dir() {
            for inner in std::fs::read_dir(entry.path()).map_err(unreadable)? {
                let inner = inner.map_err(unreadable)?;
                let inner_name = inner.file_name().to_string_lossy().into_owned();
                let deeper = inner.file_type().map_err(unreadable)?.is_dir();
                files.push(if deeper {
                    format!("{name}/{inner_name}/")
                } else {
                    format!("{name}/{inner_name}")
                });
                if files.len() > MAX_ENTRIES {
                    return Err(too_many());
                }
            }
        } else {
            files.push(name);
        }
        if files.len() > MAX_ENTRIES {
            return Err(too_many());
        }
    }
    Ok(files)
}

/// Whether the intact pack `result` (whose manifest is in `root`) vouches for
/// `chosen`: the pack folder itself, its manifest or signature, or a file it
/// lists.
pub(crate) fn vouches(result: &Verification, root: &Path, chosen: &Path) -> bool {
    let canonical = |path: &Path| path.canonicalize().ok();
    let (Some(root), Some(chosen)) = (canonical(root), canonical(chosen)) else {
        return false;
    };
    if chosen == root {
        return true;
    }
    let Ok(inside) = chosen.strip_prefix(&root) else {
        return false;
    };
    let name = inside
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    [PACK_MANIFEST, PACK_SIGNATURE]
        .into_iter()
        .chain(result.files.iter().map(|file| file.name.as_str()))
        .any(|listed| signing::same_name(listed, &name))
}

/// Check the evidence pack archive `path`.
pub(crate) fn check_zip(path: &Path, recorder: Option<&VerifyingKey>) -> Verification {
    let zip_invalid = |why: String| {
        let mut result = invalid(why);
        result.container = Some("zip");
        result
    };
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => return zip_invalid(format!("The archive could not be read: {error}")),
    };
    let mut archive = match zip::ZipArchive::new(io::BufReader::new(file)) {
        Ok(archive) => archive,
        Err(error) => return zip_invalid(format!("This is not a readable ZIP archive: {error}")),
    };
    if archive.len() > MAX_ENTRIES {
        return zip_invalid(format!(
            "The archive holds more than {MAX_ENTRIES} files; it was not made by a recorder."
        ));
    }
    if archive.has_duplicate_names() {
        return zip_invalid("The archive holds two entries of the same name.".into());
    }
    // Every entry: a file, or a folder (ending in `/`, not checked).
    let mut entries = Vec::with_capacity(archive.len());
    let mut seen = HashSet::new();
    for name in archive.file_names() {
        let Ok(name) = name else {
            return zip_invalid("An entry of the archive has a name that cannot be read.".into());
        };
        let name = name.into_owned();
        let file_name = name.strip_suffix('/').unwrap_or(&name);
        let safe = file_name.split('/').count() <= 3
            && !file_name.is_empty()
            && !file_name.contains(['\\', ':', '\0'])
            && file_name
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..");
        if !safe || !seen.insert(key_of(&name)) {
            return zip_invalid(format!("The archive names an entry {name:?} unsafely."));
        }
        if !name.ends_with('/') {
            entries.push(name);
        }
    }
    let manifest = match read_entry(&mut archive, PACK_MANIFEST, signing::MAX_MANIFEST_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut result = Verification::new(
                Verdict::Unsigned,
                format!("The archive holds no {PACK_MANIFEST}: it is not a signed evidence pack."),
            );
            result.kind = Some(KIND);
            result.container = Some("zip");
            return result;
        }
        Err(error) => return zip_invalid(format!("The manifest could not be read: {error}")),
    };
    let signature = read_entry(&mut archive, PACK_SIGNATURE, 64);
    let signed = match signing::open_signed(&manifest, signature) {
        Ok(signed) => signed,
        Err(mut result) => {
            result.kind = Some(KIND);
            result.container = Some("zip");
            return *result;
        }
    };
    if !signed.is_pack() {
        return zip_invalid("The archive's manifest is not an evidence pack's.".into());
    }
    check_files(
        signed,
        recorder,
        "zip",
        |name| {
            let entry = archive.by_name(name).map_err(zip_error)?;
            signing::digest_reader(entry)
        },
        Ok(entries),
    )
}

/// The entry `name` of `archive`, refused when larger than `limit` bytes.
fn read_entry<R: io::Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
    limit: u64,
) -> io::Result<Vec<u8>> {
    let entry = archive.by_name(name).map_err(zip_error)?;
    signing::read_limited_from(entry, limit)
}

/// A ZIP error as an I/O error: a missing entry is `NotFound`; one whose
/// compression this build cannot read says so.
fn zip_error(error: zip::result::ZipError) -> io::Error {
    match error {
        zip::result::ZipError::FileNotFound => io::Error::from(io::ErrorKind::NotFound),
        zip::result::ZipError::Io(error) => error,
        zip::result::ZipError::UnsupportedArchive(what) => io::Error::other(format!(
            "{what}: the archive was compressed again after it was made; unpack it and check \
             the folder"
        )),
        zip::result::ZipError::CompressionMethodNotSupported(_) => io::Error::other(
            "the archive was compressed again after it was made; unpack it and check the folder",
        ),
        other => io::Error::other(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::signing::{sign_pack, PackFacts};
    use ed25519_dalek::SigningKey;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    fn facts() -> PackFacts {
        PackFacts {
            recorder_name: "Shop".into(),
            title: "Break-in".into(),
            notes: "Back door".into(),
            requested_start_ms: 1_700_000_000_000,
            requested_end_ms: 1_700_000_060_000,
            time_zone: "Europe/Berlin".into(),
            cameras: vec![
                serde_json::json!({"id": "cam-1", "name": "Door", "clip": "clips/Door.mp4"}),
                serde_json::json!({"id": "cam-2", "name": "Yard", "clip": null}),
            ],
            exported_at_ms: 1_700_000_100_000,
        }
    }

    /// A signed pack folder: two files at the root, one in `clips/`.
    fn signed_pack(key: Option<&SigningKey>) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("nw-pack-verify-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("clips")).unwrap();
        std::fs::write(root.join("clips/Door.mp4"), b"\0\0\0\x18ftypisom video").unwrap();
        std::fs::write(root.join("summary.json"), b"{}").unwrap();
        std::fs::write(root.join("summary.txt"), b"Summary").unwrap();
        let files = crate::export::pack::layout::files_in(&root).unwrap();
        sign_pack(key, &facts(), &root, &files, &AtomicBool::new(false)).unwrap();
        root
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn states(result: &Verification) -> Vec<(String, &'static str)> {
        result
            .files
            .iter()
            .map(|file| (file.name.clone(), file.state))
            .collect()
    }

    #[test]
    fn an_untouched_pack_verifies_from_its_folder_manifest_or_any_file() {
        let key = key(21);
        let root = signed_pack(Some(&key));
        for chosen in [
            root.clone(),
            root.join(PACK_MANIFEST),
            root.join(PACK_SIGNATURE),
            root.join("summary.txt"),
            root.join("clips/Door.mp4"),
        ] {
            let result = signing::verify(&chosen, Some(&key.verifying_key()));
            assert_eq!(
                result.status,
                Verdict::Valid,
                "{chosen:?}: {}",
                result.detail
            );
            assert_eq!(result.kind, Some(KIND));
            assert_eq!(result.container, Some("folder"));
            assert_eq!(
                states(&result),
                [
                    ("clips/Door.mp4".to_owned(), "ok"),
                    ("summary.json".to_owned(), "ok"),
                    ("summary.txt".to_owned(), "ok")
                ]
            );
            let manifest = result.manifest.unwrap();
            assert_eq!(manifest["version"], 2);
            assert_eq!(manifest["kind"], "evidence-pack");
            assert_eq!(manifest["cameras"][1]["clip"], serde_json::Value::Null);
        }
        let text = signing::describe(&signing::verify(&root, None));
        assert!(text.starts_with("INTACT, SIGNER NOT CONFIRMED: "), "{text}");
        assert!(text.contains("Evidence pack: Break-in"), "{text}");
        assert!(text.contains("Yard (cam-2, no clip)"), "{text}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_changed_missing_or_extra_file_is_named() {
        let key = key(22);
        let root = signed_pack(Some(&key));
        std::fs::write(root.join("clips/Door.mp4"), b"\0\0\0\x18ftypisom VIDEO").unwrap();
        std::fs::remove_file(root.join("summary.txt")).unwrap();
        std::fs::write(root.join("clips/Forged.mp4"), b"forged").unwrap();
        std::fs::write(root.join("notes.txt"), b"mine").unwrap();
        let result = signing::verify(&root, Some(&key.verifying_key()));
        assert_eq!(result.status, Verdict::Modified, "{}", result.detail);
        assert_eq!(
            states(&result),
            [
                ("clips/Door.mp4".to_owned(), "changed"),
                ("summary.json".to_owned(), "ok"),
                ("summary.txt".to_owned(), "missing"),
                ("clips/Forged.mp4".to_owned(), "added"),
                ("notes.txt".to_owned(), "added"),
            ]
        );
        assert!(
            result.detail.contains("clips/Door.mp4 changed"),
            "{}",
            result.detail
        );
        assert!(signing::describe(&result).contains("extra    notes.txt"));
        // An unlisted file is not vouched for by the intact rest.
        std::fs::remove_dir_all(&root).unwrap();
        let root = signed_pack(Some(&key));
        std::fs::write(root.join("clips/Forged.mp4"), b"forged").unwrap();
        let result = signing::verify(&root.join("clips/Forged.mp4"), Some(&key.verifying_key()));
        assert_eq!(
            result.status,
            Verdict::Modified,
            "the pack holds an extra file"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unsigned_pack_or_a_bad_signature_is_reported() {
        let root = signed_pack(None);
        assert!(
            root.join(PACK_MANIFEST).is_file(),
            "the checksums are still written"
        );
        assert!(!root.join(PACK_SIGNATURE).exists());
        assert_eq!(signing::verify(&root, None).status, Verdict::Unsigned);
        std::fs::remove_dir_all(root).unwrap();

        let key = key(23);
        let root = signed_pack(Some(&key));
        let path = root.join(PACK_MANIFEST);
        let edited = String::from_utf8(std::fs::read(&path).unwrap())
            .unwrap()
            .replace("Break-in", "Break_in");
        std::fs::write(&path, edited).unwrap();
        assert_eq!(signing::verify(&root, None).status, Verdict::BadSignature);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsafe_names_and_misnamed_pack_manifests_are_invalid() {
        let key = key(24);
        let root = signed_pack(Some(&key));
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(PACK_MANIFEST)).unwrap()).unwrap();
        let sign_raw = |value: &serde_json::Value, name: &str| {
            let bytes = signing::canonical_json(value);
            let stem = name.strip_suffix(".manifest.json").unwrap();
            std::fs::write(root.join(name), &bytes).unwrap();
            std::fs::write(
                root.join(format!("{stem}.manifest.sig")),
                ed25519_dalek::Signer::sign(&key, &bytes).to_bytes(),
            )
            .unwrap();
            signing::verify(&root.join(name), None)
        };
        for bad in [
            "../x.mp4",
            "/etc/passwd",
            "clips/../../x",
            "a/b/c.mp4",
            "clips\\x.mp4",
            "C:x",
            "",
            PACK_SIGNATURE,
        ] {
            let mut forged = manifest.clone();
            forged["files"][0]["name"] = serde_json::json!(bad);
            let result = sign_raw(&forged, PACK_MANIFEST);
            assert_eq!(
                result.status,
                Verdict::Invalid,
                "{bad:?}: {}",
                result.detail
            );
        }
        let mut twice = manifest.clone();
        twice["files"][1]["name"] = serde_json::json!("CLIPS/door.mp4");
        assert_eq!(sign_raw(&twice, PACK_MANIFEST).status, Verdict::Invalid);
        // A pack manifest saved under another name vouches for nothing.
        let result = sign_raw(&manifest, "other.manifest.json");
        assert_eq!(result.status, Verdict::Invalid, "{}", result.detail);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The pack folder archived as the pack worker does.
    fn zipped(root: &Path) -> PathBuf {
        let destination = root.with_extension("zip");
        let files = crate::export::pack::layout::files_in(root).unwrap();
        crate::export::pack::zip::archive(
            root,
            &files,
            &destination,
            0,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        destination
    }

    #[test]
    fn a_pack_archive_verifies_and_a_changed_entry_is_named() {
        let key = key(25);
        let root = signed_pack(Some(&key));
        let archive = zipped(&root);
        let result = signing::verify(&archive, Some(&key.verifying_key()));
        assert_eq!(result.status, Verdict::Valid, "{}", result.detail);
        assert_eq!(result.container, Some("zip"));
        assert_eq!(result.kind, Some(KIND));
        assert_eq!(
            result.manifest_path.as_deref(),
            Some(archive.to_str().unwrap())
        );
        assert_eq!(result.files.len(), 3);
        assert!(signing::describe(&result).contains("Archive: "));

        // Rewritten with one entry changed (same size) and one extra entry.
        let bytes = std::fs::read(&archive).unwrap();
        let mut source = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let forged = root.with_extension("forged.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&forged).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for index in 0..source.len() {
            let mut entry = source.by_index(index).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
            if name == "summary.txt" {
                data = b"SUMMARY".to_vec();
            }
            writer.start_file(name.as_str(), options).unwrap();
            std::io::Write::write_all(&mut writer, &data).unwrap();
        }
        writer.start_file("extra.txt", options).unwrap();
        writer.finish().unwrap();
        let result = signing::verify(&forged, Some(&key.verifying_key()));
        assert_eq!(result.status, Verdict::Modified, "{}", result.detail);
        assert_eq!(
            states(&result),
            [
                ("clips/Door.mp4".to_owned(), "ok"),
                ("summary.json".to_owned(), "ok"),
                ("summary.txt".to_owned(), "changed"),
                ("extra.txt".to_owned(), "added"),
            ]
        );
        // Not a ZIP at all, or one without a manifest.
        std::fs::write(&forged, b"not a zip").unwrap();
        assert_eq!(signing::verify(&forged, None).status, Verdict::Invalid);
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&forged).unwrap());
        writer.start_file("clip.mp4", options).unwrap();
        writer.finish().unwrap();
        assert_eq!(signing::verify(&forged, None).status, Verdict::Unsigned);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_file(archive).unwrap();
        std::fs::remove_file(forged).unwrap();
    }

    #[test]
    fn unsafe_archive_entries_are_invalid() {
        let key = key(26);
        let root = signed_pack(Some(&key));
        let archive = zipped(&root);
        let bytes = std::fs::read(&archive).unwrap();
        for bad in ["../evil.txt", "a/b/c/d.txt", "clips\\x.mp4"] {
            let mut source = zip::ZipArchive::new(std::io::Cursor::new(bytes.clone())).unwrap();
            let forged = root.with_extension("unsafe.zip");
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&forged).unwrap());
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for index in 0..source.len() {
                writer
                    .raw_copy_file(source.by_index(index).unwrap())
                    .unwrap();
            }
            writer.start_file(bad, options).unwrap();
            writer.finish().unwrap();
            let result = signing::verify(&forged, Some(&key.verifying_key()));
            assert_eq!(result.status, Verdict::Invalid, "{bad}: {}", result.detail);
            std::fs::remove_file(forged).unwrap();
        }
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_file(archive).unwrap();
    }
}
