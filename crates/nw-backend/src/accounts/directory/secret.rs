//! The service account's password, sealed in the configuration.
//!
//! The password is encrypted (AES-256-GCM, as the two-step secrets are) under
//! its own key file, `accounts/directory.key` next to `config.json`
//! (owner-only on Unix, DPAPI on Windows: `nw_analytics_sdk::secrets`). A
//! copy of the configuration without the key file does not give the
//! password away. It is never returned by any request, written to the log or
//! the audit log: `accounts.get` says only whether one is stored.

use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::accounts::two_step::{self, OpenError, SealedSecret};

const KEY_PURPOSE: &[u8] = b"NeuroWatch directory bind password key v1";
const AAD: &[u8] = b"neurowatch directory bind password v1";

/// The key file of the configuration at `config_path`.
pub fn key_path(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("accounts")
        .join("directory.key")
}

/// `password` sealed under the key at `key_path` (created when missing).
pub fn seal(key_path: &Path, password: &str) -> Result<SealedSecret, String> {
    let key = two_step::load_or_create_key_for(key_path, KEY_PURPOSE).map_err(|error| {
        tracing::error!(kind = ?error.kind(), "Could not create or read the directory password key");
        "Could not store the service account password".to_owned()
    })?;
    two_step::seal_with(&key, AAD, password.as_bytes())
        .ok_or_else(|| "Could not seal the service account password".to_owned())
}

/// The stored password, or why it cannot be read (the key file is missing
/// or not the one it was sealed with: enter the password again).
/// The stored service account password, if there is one.
pub fn open_stored(
    key_path: &Path,
    sealed: Option<&SealedSecret>,
) -> Result<Zeroizing<String>, String> {
    match sealed {
        Some(sealed) => open(key_path, sealed),
        None => {
            Err("No service account password is stored; enter it in the directory settings".into())
        }
    }
}

pub fn open(key_path: &Path, sealed: &SealedSecret) -> Result<Zeroizing<String>, String> {
    let cannot = "The stored service account password cannot be read on this recorder; \
                  enter it again in the directory settings";
    let key = two_step::load_key_for(key_path, KEY_PURPOSE).map_err(|error| {
        tracing::error!(kind = ?error.kind(), "Directory password key missing or unreadable");
        cannot.to_owned()
    })?;
    let bytes = two_step::open_with(&key, AAD, sealed).map_err(|error| {
        let reason = match error {
            OpenError::OtherKey => "sealed under another key",
            OpenError::Damaged => "damaged",
        };
        tracing::error!(reason, "The stored directory password does not open");
        cannot.to_owned()
    })?;
    let text = String::from_utf8(bytes.to_vec()).map_err(|_| cannot.to_owned())?;
    Ok(Zeroizing::new(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_is_sealed_under_its_own_key() {
        let dir = std::env::temp_dir().join(format!("nw-dir-secret-{}", uuid::Uuid::new_v4()));
        let path = key_path(&dir.join("config.json"));
        assert_eq!(path, dir.join("accounts").join("directory.key"));
        let sealed = seal(&path, "Service-Pass-1").unwrap();
        let stored = serde_json::to_string(&sealed).unwrap();
        assert!(!stored.contains("Service-Pass-1"));
        assert!(
            !format!("{sealed:?}").contains(&sealed.data),
            "Debug hides it"
        );
        assert_eq!(open(&path, &sealed).unwrap().as_str(), "Service-Pass-1");
        // The two-step key does not open it, nor does a new key.
        let two_step_key =
            two_step::load_or_create_key(&two_step::key_path(&dir.join("config.json"))).unwrap();
        assert!(two_step::open_with(&two_step_key, AAD, &sealed).is_err());
        std::fs::remove_file(&path).unwrap();
        let error = open(&path, &sealed).unwrap_err();
        assert!(error.contains("enter it again") && !error.contains("Service-Pass-1"));
        let _ = seal(&path, "other").unwrap();
        assert!(open(&path, &sealed).is_err(), "another key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
