//! A confidential client's secret, sealed in the configuration.
//!
//! Encrypted (AES-256-GCM, as the two-step secrets and the directory's
//! service account password are) under its own key file, `accounts/oidc.key`
//! next to `config.json` (owner-only on Unix, DPAPI on Windows). A copy of the
//! configuration without the key file does not give the secret away. It is
//! never returned by any request, written to the log or the audit log:
//! `accounts.oidc.get` says only whether one is stored.

use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::accounts::two_step::{self, OpenError, SealedSecret};

const KEY_PURPOSE: &[u8] = b"NeuroWatch single sign-on client secret key v1";
const AAD: &[u8] = b"neurowatch oidc client secret v1";
/// The longest client secret accepted.
pub const MAX_SECRET: usize = 1024;

/// The key file of the configuration at `config_path`.
pub fn key_path(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("accounts")
        .join("oidc.key")
}

/// `secret` sealed under the key at `key_path` (created when missing).
pub fn seal(key_path: &Path, secret: &str) -> Result<SealedSecret, String> {
    let key = two_step::load_or_create_key_for(key_path, KEY_PURPOSE).map_err(|error| {
        tracing::error!(kind = ?error.kind(), "Could not create or read the single sign-on key");
        "Could not store the client secret".to_owned()
    })?;
    two_step::seal_with(&key, AAD, secret.as_bytes())
        .ok_or_else(|| "Could not seal the client secret".to_owned())
}

/// The stored secret, none for a public client, or why it cannot be read
/// (the key file is missing or not the one it was sealed with: enter the
/// secret again).
pub fn open_stored(
    key_path: &Path,
    sealed: Option<&SealedSecret>,
) -> Result<Option<Zeroizing<String>>, String> {
    sealed.map(|sealed| open(key_path, sealed)).transpose()
}

pub fn open(key_path: &Path, sealed: &SealedSecret) -> Result<Zeroizing<String>, String> {
    let cannot = "The stored client secret cannot be read on this recorder; enter it again \
                  in the single sign-on settings";
    let key = two_step::load_key_for(key_path, KEY_PURPOSE).map_err(|error| {
        tracing::error!(kind = ?error.kind(), "Single sign-on key missing or unreadable");
        cannot.to_owned()
    })?;
    let bytes = two_step::open_with(&key, AAD, sealed).map_err(|error| {
        let reason = match error {
            OpenError::OtherKey => "sealed under another key",
            OpenError::Damaged => "damaged",
        };
        tracing::error!(reason, "The stored client secret does not open");
        cannot.to_owned()
    })?;
    let text = String::from_utf8(bytes.to_vec()).map_err(|_| cannot.to_owned())?;
    Ok(Zeroizing::new(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secret_is_sealed_under_its_own_key() {
        let dir = std::env::temp_dir().join(format!("nw-oidc-secret-{}", uuid::Uuid::new_v4()));
        let path = key_path(&dir.join("config.json"));
        assert_eq!(path, dir.join("accounts").join("oidc.key"));
        let sealed = seal(&path, "Client-Secret-1").unwrap();
        let stored = serde_json::to_string(&sealed).unwrap();
        assert!(!stored.contains("Client-Secret-1"));
        assert_eq!(open(&path, &sealed).unwrap().as_str(), "Client-Secret-1");
        assert_eq!(open_stored(&path, None).unwrap(), None, "a public client");
        // The directory's key does not open it.
        let directory_key = crate::accounts::directory::secret::key_path(&dir.join("config.json"));
        let _ = crate::accounts::directory::secret::seal(&directory_key, "x").unwrap();
        let other =
            two_step::load_key_for(&directory_key, b"NeuroWatch directory bind password key v1")
                .unwrap();
        assert!(two_step::open_with(&other, AAD, &sealed).is_err());
        std::fs::remove_file(&path).unwrap();
        let error = open(&path, &sealed).unwrap_err();
        assert!(error.contains("enter it again") && !error.contains("Client-Secret-1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = seal(&path, "again").unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
