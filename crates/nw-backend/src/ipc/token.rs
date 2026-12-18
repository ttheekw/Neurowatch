//! The per-user secret that marks this user's own clients on a TCP endpoint.
//!
//! A Unix socket is owner-only and checks the peer's uid. Every TCP request
//! (Windows always uses TCP) carries the user's local connection token: the
//! backend writes a random token to a file only this user can read, `<data_local_dir>/
//! neurowatch/ipc-token-<address>` (the Local AppData known folder on
//! Windows, inside the user's profile), and serves a TCP request only when it
//! carries the token (`"auth"`); it is then treated like one from the Unix
//! socket. A new token is written each time the recorder starts. The UI reads
//! the same file for every request (`neurowatch.ipc.auth`).
//!
//! The file is owner-only: on Unix 0600 in the 0700 `neurowatch` folder; on
//! Windows a protected access list naming only the current user
//! (`windows_acl`). If that access list cannot be set the token is still
//! written and served (the file then keeps its folder's access, the user's
//! profile), and a warning is logged: the user's own apps keep working.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub(crate) mod windows_acl;

/// Where the token for TCP address `addr` (`host:port`) is kept.
pub fn path_for(addr: &str) -> Option<PathBuf> {
    Some(
        dirs::data_local_dir()?
            .join("neurowatch")
            .join(format!("ipc-token-{}", file_label(addr))),
    )
}

/// `127.0.0.1:7676` → `127.0.0.1-7676`: letters, digits and dots kept.
fn file_label(addr: &str) -> String {
    addr.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Writes a new token for `addr`; returns its file and the token.
pub fn publish(addr: &str) -> anyhow::Result<(PathBuf, String)> {
    let path = path_for(addr).ok_or_else(|| anyhow::anyhow!("no local data directory"))?;
    let token = generate()?;
    write_private(&path, &token)?;
    Ok((path, token))
}

fn generate() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("random token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Replaces `path` with `token`, readable only by this user.
fn write_private(path: &Path, token: &str) -> anyhow::Result<()> {
    write_private_with(path, token, restrict_to_owner)
}

/// Makes the (still empty) token file owner-only: 0600 on Unix; on Windows a
/// protected access list for the current user only.
fn restrict_to_owner(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
    #[cfg(windows)]
    {
        windows_acl::restrict_to_current_user(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// [`write_private`] with the owner-only step given (a seam for tests). The
/// file is made owner-only before the token is written into it, and renamed
/// into place afterwards (the rename keeps its access list). A failing
/// `restrict` is logged and the token is written all the same (fail-safe for
/// the user's own apps; the file keeps its folder's access).
fn write_private_with(
    path: &Path,
    token: &str,
    restrict: impl Fn(&Path) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("token path has no folder"))?;
    fs::create_dir_all(dir)?;
    // The recording index makes the same folder 0700 when it opens; do it here
    // too so the order of start-up does not matter (Unix only, logged on error).
    crate::db::connection::private_dir(dir);
    let temp = dir.join(format!(".ipc-token-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        // Nobody else may open the file while it is created and its access
        // list is set.
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let result = (|| {
        let mut file = options.open(&temp)?;
        if let Err(error) = restrict(&temp) {
            tracing::warn!(
                path = %path.display(),
                %error,
                "Could not make the IPC token file owner-only; it keeps its folder's access"
            );
        }
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    Ok(result?)
}

/// Whether `request` carries `token` (compared in constant time).
pub fn presented(request: &serde_json::Value, token: &str) -> bool {
    let Some(given) = request.get("auth").and_then(|value| value.as_str()) else {
        return false;
    };
    given.len() == token.len()
        && given
            .bytes()
            .zip(token.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_token_file_is_named_after_the_address() {
        assert_eq!(file_label("127.0.0.1:7676"), "127.0.0.1-7676");
        assert_eq!(file_label("[::1]:7676"), "---1--7676");
    }

    #[test]
    fn only_the_exact_token_is_accepted() {
        let token = generate().unwrap();
        assert_eq!(token.len(), 64);
        assert_ne!(token, generate().unwrap());
        assert!(presented(
            &json!({"method": "cloud.status", "auth": token}),
            &token
        ));
        assert!(!presented(&json!({"method": "cloud.status"}), &token));
        assert!(!presented(&json!({"auth": ""}), &token));
        assert!(!presented(&json!({"auth": &token[..63]}), &token));
        assert!(!presented(&json!({"auth": 7}), &token));
        let mut wrong = token.clone().into_bytes();
        wrong[10] ^= 1;
        assert!(!presented(
            &json!({"auth": String::from_utf8(wrong).unwrap()}),
            &token
        ));
    }

    #[test]
    fn the_token_is_written_privately_and_replaced_on_restart() {
        let dir = std::env::temp_dir().join(format!("nw-token-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nested").join("ipc-token-x");
        write_private(&path, "first").unwrap();
        write_private(&path, "second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!("nw-token-{}", uuid::Uuid::new_v4()))
    }

    #[cfg(unix)]
    #[test]
    fn the_token_file_is_0600_in_a_0700_folder_even_when_the_folder_was_loose() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let folder = dir.join("neurowatch");
        fs::create_dir_all(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        let path = folder.join("ipc-token-127.0.0.1-7676");
        // An older file with loose permissions is replaced, not reused.
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, "fresh").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(fs::read_to_string(&path).unwrap(), "fresh");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_file_is_made_owner_only_before_the_token_is_written() {
        let dir = scratch();
        let path = dir.join("ipc-token-x");
        let seen = std::sync::Mutex::new(Vec::new());
        write_private_with(&path, "secret", |temp| {
            seen.lock().unwrap().push((
                temp.to_path_buf(),
                fs::read_to_string(temp).unwrap_or_default(),
            ));
            Ok(())
        })
        .unwrap();
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 1);
        let (temp, contents) = &seen[0];
        assert_ne!(temp, &path, "the temporary file, not the final one");
        assert_eq!(temp.parent(), path.parent());
        assert!(contents.is_empty(), "restricted before the token is in it");
        assert!(!temp.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "secret");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failure_to_restrict_the_file_still_writes_the_token() {
        let dir = scratch();
        let path = dir.join("ipc-token-x");
        write_private_with(&path, "still-served", |_| {
            Err(std::io::Error::other("access list refused"))
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "still-served");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The file was created 0600 before the (failing) extra step.
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_only_the_current_user_is_allowed_and_nothing_is_inherited() {
        let dir = scratch();
        let path = dir.join("neurowatch").join("ipc-token-127.0.0.1-7676");
        write_private(&path, "first").unwrap();
        let (protected, entries) = windows_acl::inspect::dacl(&path).unwrap();
        assert!(protected, "the access list is protected from inheritance");
        assert_eq!(entries, vec![true], "one entry: the current user");
        // A restart replaces the file; the new one is owner-only too.
        write_private(&path, "second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        let (protected, entries) = windows_acl::inspect::dacl(&path).unwrap();
        assert!(protected);
        assert_eq!(entries, vec![true]);
        fs::remove_dir_all(dir).unwrap();
    }
}
