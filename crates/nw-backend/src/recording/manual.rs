//! Cameras that record because someone pressed **Start recording**.
//!
//! A manual start lived in memory only: after any restart of the recorder
//! (an update, a crash, and since 2026-12-04 the recorder restarting itself)
//! a camera started by hand silently stopped being recorded unless its own
//! settings said to record. The ids are kept in
//! `<state>/manual-recordings.json` and started again at the next start. A
//! manual *stop* is not kept: after a restart the camera's settings apply
//! again, which records more, never less.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub fn default_path() -> PathBuf {
    crate::logging::state_dir().join("manual-recordings.json")
}

/// The cameras started by hand, as kept in `path` (none if unreadable).
pub fn read(path: &Path) -> BTreeSet<String> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write(path: &Path, ids: &BTreeSet<String>) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(error) = std::fs::write(path, serde_json::to_vec(ids).unwrap_or_default()) {
        tracing::warn!(%error, "Could not keep the manual recordings for the next start");
    }
}

/// `id` was started by hand.
pub fn remember(path: &Path, id: &str) {
    let mut ids = read(path);
    if ids.insert(id.to_owned()) {
        write(path, &ids);
    }
}

/// `id` was stopped by hand, or removed.
pub fn forget(path: &Path, id: &str) {
    let mut ids = read(path);
    if ids.remove(id) {
        write(path, &ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_starts_are_kept_until_stopped() {
        let dir = std::env::temp_dir().join(format!("nw-manual-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("manual-recordings.json");
        assert!(read(&path).is_empty(), "no file yet");
        remember(&path, "door");
        remember(&path, "yard");
        remember(&path, "door");
        assert_eq!(
            read(&path).into_iter().collect::<Vec<_>>(),
            vec!["door".to_owned(), "yard".to_owned()]
        );
        forget(&path, "door");
        forget(&path, "never-started");
        assert_eq!(
            read(&path).into_iter().collect::<Vec<_>>(),
            vec!["yard".to_owned()]
        );
        std::fs::write(&path, b"not json").unwrap();
        assert!(
            read(&path).is_empty(),
            "an unreadable file is no manual recording"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
