//! The recorder restarting itself: the last resort of its own checks.
//!
//! Two things ask for it: the memory guard ([`crate::resource_guard`]) when
//! the process holds far more than a recorder should, and the recording
//! watchdog when several cameras stay unrecorded after their own recordings
//! and connections were restarted. The owner's rule (2026-12-04): at most
//! once an hour, never while an export runs, and always said: the reason is
//! in the log and in the "NeuroWatch started" event of the next start.
//!
//! What was done is kept in `<state>/self-restart.json`, so the spacing
//! holds across the restarts themselves.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock};

use crate::app_state::AppState;

/// Least time between two restarts of any kind.
pub const SPACING: Duration = Duration::from_secs(3600);

/// Why the recorder restarts itself; each kind has its own spacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The process holds too much memory, or too many threads or handles.
    Resources,
    /// Several cameras are not recorded and nothing smaller helped. A
    /// restart either fixes that or does not: not again for a day.
    Recording,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Kind::Resources => "resources",
            Kind::Recording => "recording",
        }
    }

    fn spacing(self) -> Duration {
        match self {
            Kind::Resources => SPACING,
            Kind::Recording => Duration::from_secs(24 * 3600),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    /// When the recorder last restarted itself, per kind (ms since 1970).
    #[serde(default)]
    last_ms: HashMap<String, i64>,
    /// The reason of a restart the next start has not reported yet.
    #[serde(default)]
    pending: Option<String>,
}

impl Record {
    fn read(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn write(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_vec(self).unwrap_or_default())
    }

    /// Whether a restart of `kind` may be made at `now_ms`. A time in the
    /// future (the clock went back) does not hold a restart off.
    fn allows(&self, kind: Kind, now_ms: i64) -> bool {
        let passed = |at: i64, spacing: Duration| {
            now_ms < at || u128::from((now_ms - at).unsigned_abs()) >= spacing.as_millis()
        };
        self.last_ms.values().all(|at| passed(*at, SPACING))
            && self
                .last_ms
                .get(kind.key())
                .is_none_or(|at| passed(*at, kind.spacing()))
    }
}

/// What became of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Restarting,
    /// The recorder restarted itself too recently.
    TooSoon,
    /// A restart would break the export that is running.
    ExportRunning,
}

fn record_path() -> PathBuf {
    crate::logging::state_dir().join("self-restart.json")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Decide on a restart of `kind` and note it in `path`.
fn decide(path: &Path, kind: Kind, reason: &str, exports_running: usize, now_ms: i64) -> Outcome {
    let mut record = Record::read(path);
    if !record.allows(kind, now_ms) {
        return Outcome::TooSoon;
    }
    if exports_running > 0 {
        return Outcome::ExportRunning;
    }
    record.last_ms.insert(kind.key().to_owned(), now_ms);
    record.pending = Some(reason.to_owned());
    if let Err(error) = record.write(path) {
        // Without the note the spacing would not hold: no restart.
        tracing::error!(%error, "Could not note the restart; not restarting");
        return Outcome::TooSoon;
    }
    Outcome::Restarting
}

/// Restart the recorder for `reason`, if the rules allow it now.
pub async fn request(
    state: &Arc<RwLock<AppState>>,
    shutdown: &broadcast::Sender<()>,
    kind: Kind,
    reason: &str,
) -> Outcome {
    let exports_running = state.read().await.exports.running();
    let outcome = decide(&record_path(), kind, reason, exports_running, now_ms());
    match &outcome {
        Outcome::Restarting => {
            tracing::error!(reason, "NeuroWatch is restarting itself");
            crate::runtime::request_restart();
            let _ = shutdown.send(());
        }
        Outcome::TooSoon => {
            tracing::warn!(
                reason,
                "Not restarting: NeuroWatch restarted itself not long ago"
            );
        }
        Outcome::ExportRunning => {
            tracing::warn!(reason, "Not restarting while an export runs");
        }
    }
    outcome
}

/// Note `reason` for the next start to report, when the recorder ends
/// itself outside the rules above (it is stuck: nothing else can be done).
pub fn note(reason: &str) {
    let path = record_path();
    let mut record = Record::read(&path);
    record.pending = Some(reason.to_owned());
    let _ = record.write(&path);
}

/// The starts of the last [`RECENT`], this one included: more than a few is
/// a recorder that keeps stopping.
pub const RECENT: Duration = Duration::from_secs(600);

#[derive(Debug, Default, Serialize, Deserialize)]
struct Starts {
    #[serde(default)]
    at_ms: Vec<i64>,
}

static STARTS: std::sync::OnceLock<Vec<i64>> = std::sync::OnceLock::new();

/// Note this start (once, first thing), keeping the last twenty.
pub fn note_start() {
    STARTS.get_or_init(|| note_start_at(&starts_path(), now_ms()));
}

fn starts_path() -> PathBuf {
    crate::logging::state_dir().join("starts.json")
}

fn note_start_at(path: &Path, now_ms: i64) -> Vec<i64> {
    let mut starts: Starts = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    starts.at_ms.push(now_ms);
    let keep = starts.at_ms.len().saturating_sub(20);
    starts.at_ms.drain(..keep);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, serde_json::to_vec(&starts).unwrap_or_default());
    starts.at_ms
}

fn restarts_within(starts: &[i64], now_ms: i64, window: Duration) -> usize {
    let window = i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
    starts
        .iter()
        .filter(|at| (0..=window).contains(&now_ms.saturating_sub(**at)))
        .count()
        .saturating_sub(1)
}

/// How often the recorder was started again in the last [`RECENT`] (0 for a
/// recorder that simply runs).
pub fn recent_restarts() -> usize {
    STARTS
        .get()
        .map_or(0, |starts| restarts_within(starts, now_ms(), RECENT))
}

/// At start: why the previous recorder restarted itself, told once.
pub fn take_report() -> Option<String> {
    take_report_at(&record_path())
}

fn take_report_at(path: &Path) -> Option<String> {
    let mut record = Record::read(path);
    let reason = record.pending.take()?;
    let _ = record.write(path);
    Some(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nw-self-restart-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("self-restart.json")
    }

    const HOUR: i64 = 3_600_000;

    #[test]
    fn at_most_once_an_hour_and_the_next_start_says_why_once() {
        let path = file("hourly");
        let start = 1_800_000_000_000;
        assert_eq!(
            decide(
                &path,
                Kind::Resources,
                "its memory reached 1600 MB",
                0,
                start
            ),
            Outcome::Restarting
        );
        // The new process reports it, once.
        assert_eq!(
            take_report_at(&path).as_deref(),
            Some("its memory reached 1600 MB")
        );
        assert_eq!(take_report_at(&path), None);
        // Still growing ten minutes later: not again yet.
        assert_eq!(
            decide(&path, Kind::Resources, "again", 0, start + HOUR / 6),
            Outcome::TooSoon
        );
        assert_eq!(take_report_at(&path), None, "nothing was done");
        assert_eq!(
            decide(&path, Kind::Resources, "again", 0, start + HOUR),
            Outcome::Restarting
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn never_while_an_export_runs() {
        let path = file("export");
        assert_eq!(
            decide(&path, Kind::Resources, "memory", 1, 1_800_000_000_000),
            Outcome::ExportRunning
        );
        assert_eq!(take_report_at(&path), None);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Cameras that stay broken must not cost every camera a restart an hour.
    #[test]
    fn unrecorded_cameras_restart_the_recorder_once_a_day_at_most() {
        let path = file("daily");
        let start = 1_800_000_000_000;
        assert_eq!(
            decide(&path, Kind::Recording, "3 cameras", 0, start),
            Outcome::Restarting
        );
        assert_eq!(
            decide(&path, Kind::Recording, "3 cameras", 0, start + 2 * HOUR),
            Outcome::TooSoon
        );
        // Memory is another matter, an hour after any restart.
        assert_eq!(
            decide(&path, Kind::Resources, "memory", 0, start + HOUR / 2),
            Outcome::TooSoon
        );
        assert_eq!(
            decide(&path, Kind::Resources, "memory", 0, start + 2 * HOUR),
            Outcome::Restarting
        );
        assert_eq!(
            decide(&path, Kind::Recording, "3 cameras", 0, start + 24 * HOUR),
            Outcome::Restarting
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_clock_that_went_back_does_not_block_a_restart_for_ever() {
        let path = file("clock");
        let start = 1_800_000_000_000;
        assert_eq!(
            decide(&path, Kind::Resources, "memory", 0, start),
            Outcome::Restarting
        );
        // The clock is corrected to a day earlier.
        assert_eq!(
            decide(&path, Kind::Resources, "memory", 0, start - 24 * HOUR),
            Outcome::Restarting
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// A recorder that keeps stopping was started again for ever with no
    /// word to anyone: the starts of the last ten minutes are counted.
    #[test]
    fn restarts_of_the_last_ten_minutes_are_counted() {
        let path = file("starts").with_file_name("starts.json");
        let start = 1_800_000_000_000;
        let minute = 60_000;
        assert_eq!(
            restarts_within(&note_start_at(&path, start), start, RECENT),
            0,
            "a first start is no restart"
        );
        let mut starts = Vec::new();
        for crash in 1..=5 {
            starts = note_start_at(&path, start + crash * minute);
        }
        assert_eq!(restarts_within(&starts, start + 5 * minute, RECENT), 5);
        // Running fine since: they age out.
        assert_eq!(restarts_within(&starts, start + 14 * minute, RECENT), 1);
        assert_eq!(restarts_within(&starts, start + 60 * minute, RECENT), 0);
        // Only the last twenty are kept.
        for crash in 6..=40 {
            starts = note_start_at(&path, start + crash * minute);
        }
        assert_eq!(starts.len(), 20);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_unreadable_note_is_no_note() {
        let path = file("garbage");
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(take_report_at(&path), None);
        assert_eq!(
            decide(&path, Kind::Resources, "memory", 0, 1_800_000_000_000),
            Outcome::Restarting
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
