//! The public half of the node key, kept beside it in `node.pub`.
//!
//! On Windows the key file (`node.key`) is encrypted for the user, and a
//! recorder started at boot cannot open it: it is handed the key by the
//! user's own app instead ([`super::key_handover`]). `node.pub` lets that
//! recorder check that a handed-over key is its own without opening
//! anything: a key whose public half is not this one is refused.
//!
//! - **What it names.** The key in `node.key`, the key every link of this
//!   recorder is made with: unlinking keeps the key, and linking again uses
//!   it again, so the file stays right across both. Locking the key file to
//!   the computer or back to the user (the app's `key_lock`) keeps the key,
//!   and so the file.
//! - **Who writes it.** A recorder that opened (or made) `node.key`
//!   itself, each time it does and the file does not already say so; never
//!   one that was handed its key. And, only where there is no such file
//!   (never replacing one), the user's app during a handover, from the key
//!   it decrypted from `node.key` itself in the signed-in session
//!   (`neurowatch.cloud.key_handover`), in the same format. So the file
//!   names the key in `node.key`, and a key handed to the recorder can never
//!   put itself there.
//! - **Why a file of its own.** Versions before it rewrite
//!   `cloud-state.json` without the fields they do not know, and none of
//!   them touches this file.
//! - **When it is missing or cannot be read** (a key file only ever opened
//!   by an older version), no handed-over key is taken until it is saved.
//!
//! It holds no secret. It is still written like the other files here:
//! private (0600 on Unix) and replaced in one step.

use std::path::Path;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::VerifyingKey;

use super::devices::{read_private, write_private};
use super::{CloudError, Result};

/// The file beside `node.key`.
pub const FILE: &str = "node.pub";

fn encode(key: &VerifyingKey) -> String {
    format!("{}\n", URL_SAFE_NO_PAD.encode(key.as_bytes()))
}

fn decode(bytes: &[u8]) -> Option<VerifyingKey> {
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    let raw: [u8; 32] = URL_SAFE_NO_PAD.decode(text).ok()?.try_into().ok()?;
    VerifyingKey::from_bytes(&raw).ok()
}

/// The public key saved in the cloud folder `dir`: `None` when none was
/// saved yet, an error when the file is there but cannot be used.
pub fn read(dir: &Path) -> Result<Option<VerifyingKey>> {
    match read_private(&dir.join(FILE))? {
        None => Ok(None),
        Some(bytes) => decode(&bytes)
            .map(Some)
            .ok_or_else(|| CloudError::Store(format!("{FILE} is not an Ed25519 public key"))),
    }
}

/// Saves `key`, the public half of the key this process has just opened from
/// (or made in) `node.key` in `dir`, unless the file already holds it. Only
/// for a key from the key file itself, never for one that was handed over.
/// `true` when the file was written.
pub(super) fn record(dir: &Path, key: &VerifyingKey) -> Result<bool> {
    if matches!(read(dir), Ok(Some(saved)) if saved.as_bytes() == key.as_bytes()) {
        return Ok(false);
    }
    write_private(dir, FILE, encode(key).as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use std::fs;
    use std::path::PathBuf;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn private_dir() -> Dir {
        let path = std::env::temp_dir().join(format!("nw-node-pub-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Dir(path)
    }

    fn public(seed: u8) -> VerifyingKey {
        SigningKey::from_bytes(&[seed; 32]).verifying_key()
    }

    #[test]
    fn a_recorded_key_reads_back_and_is_written_only_when_it_changes() {
        let dir = private_dir();
        assert!(read(&dir.0).unwrap().is_none());
        assert!(record(&dir.0, &public(1)).unwrap());
        assert_eq!(read(&dir.0).unwrap(), Some(public(1)));
        let text = fs::read_to_string(dir.0.join(FILE)).unwrap();
        assert_eq!(text, encode(&public(1)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.0.join(FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // The same key again: left as it is.
        assert!(!record(&dir.0, &public(1)).unwrap());
        // Another key (the key file was made anew): replaced.
        assert!(record(&dir.0, &public(2)).unwrap());
        assert_eq!(read(&dir.0).unwrap(), Some(public(2)));
        // No temporary file is left behind.
        let names: Vec<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![FILE.to_owned()]);
    }

    #[test]
    fn a_damaged_file_is_an_error_and_is_replaced_by_the_next_record() {
        let dir = private_dir();
        for damaged in [
            &b"not base64 !"[..],
            b"",
            // 31 bytes.
            b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n",
            // Two lines.
            b"x\nx\n",
        ] {
            write_private(&dir.0, FILE, damaged).unwrap();
            assert!(read(&dir.0).is_err(), "{damaged:?}");
        }
        assert!(record(&dir.0, &public(3)).unwrap());
        assert_eq!(read(&dir.0).unwrap(), Some(public(3)));
    }

    /// Opening the node from its key file saves the public half (also when
    /// the state cannot be read, and over a file for another key); opening
    /// it with a handed-over key does not.
    #[test]
    fn a_recorder_that_opens_its_key_file_saves_it_and_a_handed_over_key_does_not() {
        use super::super::{CloudNode, CloudOptions, ProtectedKeyStore};
        let dir = private_dir();
        let cloud = dir.0.join("cloud-node");
        // A new key is made.
        drop(CloudNode::open_with_options(cloud.clone(), CloudOptions::default()).unwrap());
        let own = ProtectedKeyStore::open(cloud.join("node.key"))
            .unwrap()
            .load_or_generate()
            .unwrap()
            .verifying_key();
        assert_eq!(read(&cloud).unwrap(), Some(own));

        // A file for another key is put right.
        write_private(&cloud, FILE, encode(&public(9)).as_bytes()).unwrap();
        drop(CloudNode::open_with_options(cloud.clone(), CloudOptions::default()).unwrap());
        assert_eq!(read(&cloud).unwrap(), Some(own));

        // Saved before the state is read: a state that cannot be read does
        // not keep it from being saved.
        fs::remove_file(cloud.join(FILE)).unwrap();
        write_private(&cloud, "cloud-state.json", b"not json").unwrap();
        assert!(CloudNode::open_with_options(cloud.clone(), CloudOptions::default()).is_err());
        assert_eq!(read(&cloud).unwrap(), Some(own));
        fs::remove_file(cloud.join("cloud-state.json")).unwrap();

        // A handed-over key leaves the saved one as it is, or missing.
        let handed = SigningKey::from_bytes(&[8u8; 32]);
        drop(
            CloudNode::open_with_key(cloud.clone(), CloudOptions::default(), handed.clone())
                .unwrap(),
        );
        assert_eq!(read(&cloud).unwrap(), Some(own));
        fs::remove_file(cloud.join(FILE)).unwrap();
        drop(CloudNode::open_with_key(cloud.clone(), CloudOptions::default(), handed).unwrap());
        assert!(read(&cloud).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_others_can_read_or_a_link_is_not_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = private_dir();
        record(&dir.0, &public(4)).unwrap();
        let path = dir.0.join(FILE);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read(&dir.0).is_err());
        fs::remove_file(&path).unwrap();
        let elsewhere = dir.0.join("elsewhere");
        fs::write(&elsewhere, encode(&public(4))).unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert!(read(&dir.0).is_err());
        // The recorder that holds the key replaces the link with the file.
        assert!(record(&dir.0, &public(4)).unwrap());
        assert!(!fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(read(&dir.0).unwrap(), Some(public(4)));
    }
}
