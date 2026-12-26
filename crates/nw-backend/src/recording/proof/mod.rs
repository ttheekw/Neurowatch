//! Recording proof: did every camera record when it was meant to?
//!
//! A read-only look back over a day (yesterday, midnight to midnight in the
//! recorder's time zone, `crate::local_time`) or the last 24 hours: each
//! camera's recording schedule (`recording::policy`) against the recordings
//! the index holds (`segments`), with the gaps between them; how old the
//! oldest footage is; the recording drives' free space and the storage
//! problems of the last day (`events`); how recent alert deliveries went;
//! optionally each camera's clock (ONVIF `GetSystemDateAndTime`, no password)
//! and whether its latest recording opens.
//!
//! Isolation: nothing here changes a camera, a recording or a setting. The
//! index is read on the blocking pool, on its own read-only connection when
//! the index is a file (a shared one otherwise, held one camera at a time);
//! files are only opened to read their first bytes; every network call and
//! drive read has a short timeout. A check that fails says so in its report
//! (or in the log, for the daily digest) and nothing else.
//!
//! - [`coverage`]: schedules, recordings and gaps (pure).
//! - [`digest`]: the report in a few plain sentences (pure).
//! - [`index`]: what is read from the recording index.
//! - [`checks`]: drives, storage problems, alert deliveries, clocks, playback.
//! - [`runner`]: one check from start to report, and the "Test my system" job.
//! - [`daily`]: the daily digest at the time the user chose.

pub mod checks;
pub mod coverage;
pub mod daily;
pub mod digest;
pub mod index;
pub mod runner;
pub mod settings_log;

use serde::{Deserialize, Serialize};

pub use runner::{JobState, ProofJob, ProofService};

/// The daily digest's default time, recorder local time.
pub const DEFAULT_SEND_TIME: &str = "08:00";

/// A camera clock further than this from the recorder's is called out.
pub const CLOCK_DRIFT_WARN_SECS: i64 = 60;

/// Settings of the daily recording proof (`config.json` `daily_proof`). Off
/// until the user turns it on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DailyProofConfig {
    /// Send the digest every day.
    pub enabled: bool,
    /// When, `HH:MM` on the recorder's clock (its time zone setting).
    pub send_time: String,
    /// Ask each camera with ONVIF for its clock (no password is sent).
    pub include_clock_check: bool,
    /// Alert channels it goes to; empty: every enabled channel.
    pub channel_ids: Vec<String>,
}

impl Default for DailyProofConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            send_time: DEFAULT_SEND_TIME.to_owned(),
            include_clock_check: true,
            channel_ids: Vec::new(),
        }
    }
}

impl DailyProofConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The send time's minute of the day; `None` when it is not `HH:MM`.
    pub fn send_minute(&self) -> Option<usize> {
        crate::recording::policy::minute_of_day(self.send_time.trim()).ok()
    }

    /// Checked as `recording.proof.config.set` takes it: a valid time, and
    /// channels that exist (`channels`, the configured alert channels'
    /// ids), each once. The time is trimmed.
    pub fn validated(mut self, channels: &[&str]) -> Result<Self, String> {
        self.send_time = self.send_time.trim().to_owned();
        if self.send_minute().is_none() {
            return Err(format!(
                "Send time \"{}\" is not a time; use HH:MM between 00:00 and 23:59",
                self.send_time
            ));
        }
        if self.channel_ids.len() > crate::alerts::config::MAX_CHANNELS {
            return Err("Too many channels".into());
        }
        let mut seen = std::collections::HashSet::new();
        for id in &self.channel_ids {
            if !seen.insert(id.as_str()) {
                return Err(format!("Channel \"{id}\" is listed twice"));
            }
            if !channels.contains(&id.as_str()) {
                return Err(format!("There is no alert channel \"{id}\""));
            }
        }
        Ok(self)
    }
}

/// Which stretch of time a check looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Window {
    /// The recorder's previous local calendar day.
    #[default]
    #[serde(rename = "yesterday")]
    Yesterday,
    /// The 24 hours up to a few minutes ago (the index catches up with the
    /// newest recordings within that).
    #[serde(rename = "last_24h")]
    Last24h,
}

impl Window {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "yesterday" => Some(Self::Yesterday),
            "last_24h" => Some(Self::Last24h),
            _ => None,
        }
    }

    /// How the digest names the period: "yesterday".
    pub fn phrase(self) -> &'static str {
        match self {
            Self::Yesterday => "yesterday",
            Self::Last24h => "in the last 24 hours",
        }
    }
}

/// What a check does beyond the schedules and recordings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProofOptions {
    pub window: Window,
    /// Open each camera's latest recording (its first bytes).
    pub verify_playback: bool,
    /// Ask cameras with ONVIF for their clock.
    pub check_clocks: bool,
}

/// What a camera was set to record during the period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    /// Continuously, all the time.
    Continuous,
    /// Continuously in some hours (a weekly schedule).
    Scheduled,
    /// Only around events (motion, analytics).
    EventOnly,
    /// Not at all: recording off for the camera, or its schedule says off.
    Off,
}

/// The outcome for one camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Recorded for all the time it was meant to, gaps shorter than
    /// [`coverage::MIN_GAP_MS`] aside.
    Full,
    /// Recorded, with gaps.
    Gaps,
    /// Meant to record and nothing was recorded.
    NoFootage,
    /// Records only around events: there is no schedule to hold it to.
    EventOnly,
    /// Not meant to record in the period.
    NotScheduled,
}

/// A stretch the camera was meant to record and did not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Gap {
    pub start_ts: i64,
    pub end_ts: i64,
    pub duration_secs: i64,
    /// "14:02–14:09" on the recorder's clock.
    pub label: String,
}

/// Whether a camera's latest recording opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    /// A Matroska file whose header and timing read.
    Verified,
    /// The file is there and is not a readable recording.
    Unreadable,
    /// The index lists a file that is not there.
    Missing,
    /// The file is there and empty.
    Empty,
    /// No finished recording in the period.
    NoRecentFile,
    /// The file did not answer in time (a slow drive or share).
    TimedOut,
}

/// The latest recording of a camera, as opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlaybackCheck {
    pub status: PlaybackStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// A camera's clock, as its ONVIF service told it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClockCheck {
    /// Camera UTC minus recorder UTC, in seconds; `None` when not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_secs: Option<i64>,
    /// Why there is no offset: "no ONVIF service", "no answer"…
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Further from the recorder than [`CLOCK_DRIFT_WARN_SECS`].
    pub drifting: bool,
}

/// One camera in a report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CameraProof {
    pub id: String,
    pub name: String,
    pub schedule: ScheduleKind,
    pub verdict: Verdict,
    /// Seconds it was meant to record continuously (from its oldest
    /// recording kept, when that is later than the period's start).
    pub scheduled_secs: i64,
    /// Of those, seconds recorded.
    pub recorded_secs: i64,
    /// `recorded / scheduled`, 0–100 with one decimal; 100 with nothing scheduled.
    pub coverage_pct: f64,
    pub gaps: Vec<Gap>,
    /// Recordings (files) in the period, for event-only cameras above all.
    pub segment_count: u64,
    /// Why the period was checked from later than its start, and the like.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<ClockCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playback: Option<PlaybackCheck>,
}

/// A recording drive's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveState {
    Ok,
    /// Little room left (under [`checks::LOW_SPACE_BYTES`], or
    /// [`checks::LOW_USED_PERCENT`] full).
    Low,
    /// Not there, or cannot be written.
    Missing,
    /// Its space could not be read.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DriveProof {
    pub path: String,
    pub state: DriveState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The recording drives and the storage problems of the last 24 hours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageProof {
    /// The worst of the drives' states.
    pub state: DriveState,
    pub drives: Vec<DriveProof>,
    /// Free bytes on the fullest drive (the one that runs out first).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// Storage and recording problem events (failed recordings, missing or
    /// full drives, the archive or index failing) that started in the last
    /// 24 hours; `None` when the events could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_events_24h: Option<u64>,
}

/// How alert delivery went lately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertHealth {
    /// Recent deliveries went out.
    Healthy,
    /// The latest delivery on some channel failed.
    Failing,
    /// Channels are set up and nothing was sent lately.
    Quiet,
    /// No alert channel is set up (or none is on).
    NoChannels,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AlertDeliveryProof {
    pub state: AlertHealth,
    /// Enabled channels.
    pub channels: usize,
    /// Deliveries in the last 24 hours that went out, and that failed.
    pub recent_ok: usize,
    pub recent_failed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// A whole check.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProofReport {
    pub generated_at_ms: i64,
    pub window: Window,
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    /// "Thu 24 Dec" (yesterday) or "24 Dec 09:14 – 25 Dec 09:14", recorder local time.
    pub window_label: String,
    /// The time zone local times are in (its name when known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub cameras: Vec<CameraProof>,
    /// Cameras stopped by the camera limit after a trial, by name: they do
    /// not record, whatever their settings say.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stopped_cameras: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_footage_ts: Option<i64>,
    /// Whole days since the oldest footage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_footage_days: Option<i64>,
    pub storage: StorageProof,
    pub alerts: AlertDeliveryProof,
    pub clocks_checked: bool,
    pub playback_checked: bool,
    /// The digest: a few plain sentences ([`digest::summary`]).
    pub summary: String,
    /// "ok", "warning" or "error" ([`digest::level`]).
    pub level: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daily_proof_is_off_by_default_and_old_configs_load_without_it() {
        let config: crate::config::AppConfig = serde_json::from_value(
            serde_json::to_value(crate::config::AppConfig::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(config.daily_proof, DailyProofConfig::default());
        let defaults = DailyProofConfig::default();
        assert!(!defaults.enabled);
        assert_eq!(defaults.send_time, "08:00");
        assert!(defaults.include_clock_check);
        assert!(defaults.channel_ids.is_empty());
        // Not written while it is at its defaults.
        let saved = serde_json::to_value(crate::config::AppConfig::default()).unwrap();
        assert!(saved.get("daily_proof").is_none());
        // A part written keeps the rest at its defaults.
        let partial: DailyProofConfig =
            serde_json::from_value(serde_json::json!({"enabled": true})).unwrap();
        assert!(partial.enabled && partial.send_time == "08:00" && partial.include_clock_check);
        let mut config = crate::config::AppConfig::default();
        config.daily_proof.enabled = true;
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(saved["daily_proof"]["enabled"], true);
        assert_eq!(saved["daily_proof"]["send_time"], "08:00");
    }

    #[test]
    fn the_send_time_and_channels_are_checked() {
        let channels = ["phone", "desk"];
        let with = |time: &str, ids: &[&str]| DailyProofConfig {
            enabled: true,
            send_time: time.into(),
            include_clock_check: false,
            channel_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        };
        for good in ["00:00", "08:00", "23:59", " 07:30 "] {
            let checked = with(good, &[]).validated(&channels).unwrap();
            assert_eq!(checked.send_time, good.trim());
        }
        for bad in ["24:00", "8:00", "08:60", "0800", "", "ab:cd", "08:00:00"] {
            let error = with(bad, &[]).validated(&channels).unwrap_err();
            assert!(error.contains("HH:MM"), "{bad}: {error}");
        }
        assert!(with("08:00", &["phone"]).validated(&channels).is_ok());
        assert!(with("08:00", &["nope"])
            .validated(&channels)
            .unwrap_err()
            .contains("no alert channel"));
        assert!(with("08:00", &["phone", "phone"])
            .validated(&channels)
            .unwrap_err()
            .contains("twice"));
        assert_eq!(with("08:15", &[]).send_minute(), Some(8 * 60 + 15));
        assert_eq!(with("nope", &[]).send_minute(), None);
    }

    #[test]
    fn windows_are_named_as_clients_send_them() {
        assert_eq!(Window::parse("yesterday"), Some(Window::Yesterday));
        assert_eq!(Window::parse("last_24h"), Some(Window::Last24h));
        assert_eq!(Window::parse("week"), None);
        assert_eq!(
            serde_json::to_value(Window::Last24h).unwrap(),
            serde_json::json!("last_24h")
        );
        assert_eq!(Window::default(), Window::Yesterday);
    }
}
