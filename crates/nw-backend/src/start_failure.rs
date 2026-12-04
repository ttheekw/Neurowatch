//! Why the recorder could not start, for whoever looks: the tray, the
//! command line, a headless status line.
//!
//! A recorder that cannot start (a settings file or a recording index that
//! cannot be read, its control address taken) records nothing, and all
//! anyone saw was "Stopped"; a headless recorder said nothing at all. The
//! reason is written to `<state>/start-failure.json`
//! (`{"reason", "at_ms"}`) and removed once a start succeeded.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// The start succeeded: failures from here on are not start failures.
static STARTED: AtomicBool = AtomicBool::new(false);

fn path() -> PathBuf {
    crate::logging::state_dir().join("start-failure.json")
}

pub fn is_started() -> bool {
    STARTED.load(Ordering::SeqCst)
}

/// The recorder is up: forget an earlier failed start.
pub fn started() {
    STARTED.store(true, Ordering::SeqCst);
    let _ = std::fs::remove_file(path());
}

/// The recorder could not start for `error` (while it was still starting;
/// later failures are not noted).
pub fn note(error: &str) {
    if is_started() {
        return;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    write(&path(), &plain(error), now_ms);
}

fn write(path: &Path, reason: &str, now_ms: i64) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let body = serde_json::json!({ "reason": reason, "at_ms": now_ms });
    let _ = std::fs::write(path, body.to_string());
}

/// `error` as one plain sentence, with the technical text after it.
pub fn plain(error: &str) -> String {
    let error = error.trim();
    let lower = error.to_ascii_lowercase();
    let what = if lower.contains("sqlite") || lower.contains("database") {
        "The recording index (neurowatch.db) could not be opened"
    } else if lower.contains("settings file") || lower.contains("config") {
        "The settings file could not be read"
    } else if lower.contains("address already in use")
        || lower.contains("only one usage of each socket address")
    {
        "Its control address is in use: another NeuroWatch is probably running"
    } else if lower.contains("no space left") || lower.contains("not enough space") {
        "The drive holding NeuroWatch's data is full"
    } else {
        "It stopped while starting"
    };
    format!("{what} ({error})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_start_is_told_in_plain_words() {
        assert!(
            plain("Failed to open SQLite database: file is not a database")
                .starts_with("The recording index (neurowatch.db) could not be opened (")
        );
        assert!(plain(
            "The settings file /home/u/.config/neurowatch/config.json could not be read: \
             expected value at line 3 column 9"
        )
        .starts_with("The settings file could not be read ("));
        assert!(plain("Address already in use (os error 98)")
            .starts_with("Its control address is in use"));
        assert!(plain(
            "Only one usage of each socket address (protocol/network address/port) is normally permitted."
        )
        .starts_with("Its control address is in use"));
        assert!(plain("something else").starts_with("It stopped while starting (something else)"));
    }

    #[test]
    fn the_note_is_what_the_desktop_reads() {
        let dir = std::env::temp_dir().join(format!(
            "nw-start-failure-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let file = dir.join("start-failure.json");
        write(
            &file,
            "The settings file could not be read (x)",
            1_800_000_000_000,
        );
        let read: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(read["reason"], "The settings file could not be read (x)");
        assert_eq!(read["at_ms"], 1_800_000_000_000i64);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
