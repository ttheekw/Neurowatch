//! Recording coverage: where a camera's recordings have gaps, why, and how
//! much of each day was recorded.
//!
//! Wire contract for the `playback.get_coverage` JSON-RPC method. Read-only
//! and additive: a client that does not know it keeps showing recordings as
//! before.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::camera::CameraId;

/// Why nothing was recorded during a gap, most specific first (see
/// [`GapCause::PRIORITY`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapCause {
    /// Before the camera's oldest kept recording: older ones were deleted to
    /// make room, or it did not record yet. Which cannot be told, so this
    /// time is left out of the share recorded.
    NotKept,
    /// The camera could not be reached.
    CameraOffline,
    /// A recording location (drive or network share) was not there.
    DriveMissing,
    /// Recording, or writing the recording index, failed.
    RecordingFailed,
    /// The recorder did not shut down cleanly (power cut, crash or forced
    /// stop) and started again after the gap.
    StoppedUnexpectedly,
    /// The recorder was stopped on purpose and started again after the gap.
    RecorderStopped,
    /// The camera's recording schedule did not ask for continuous recording.
    ScheduleOff,
    /// No known reason.
    Unknown,
}

impl GapCause {
    /// The order causes are tried in: the first that matches is the gap's
    /// cause, the others that match are listed with it.
    pub const PRIORITY: [GapCause; 8] = [
        Self::NotKept,
        Self::CameraOffline,
        Self::DriveMissing,
        Self::RecordingFailed,
        Self::StoppedUnexpectedly,
        Self::RecorderStopped,
        Self::ScheduleOff,
        Self::Unknown,
    ];

    /// The cause as sent on the wire (`camera_offline`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotKept => "not_kept",
            Self::CameraOffline => "camera_offline",
            Self::DriveMissing => "drive_missing",
            Self::RecordingFailed => "recording_failed",
            Self::StoppedUnexpectedly => "stopped_unexpectedly",
            Self::RecorderStopped => "recorder_stopped",
            Self::ScheduleOff => "schedule_off",
            Self::Unknown => "unknown",
        }
    }

    /// The cause in plain words.
    pub fn label(self) -> &'static str {
        match self {
            Self::NotKept => "No longer kept",
            Self::CameraOffline => "Camera offline",
            Self::DriveMissing => "Drive missing",
            Self::RecordingFailed => "Recording failed",
            Self::StoppedUnexpectedly => "Stopped unexpectedly",
            Self::RecorderStopped => "Recorder stopped",
            Self::ScheduleOff => "Schedule off",
            Self::Unknown => "Not recorded",
        }
    }
}

/// A stretch of time with nothing recorded (ms since 1970, end exclusive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageGap {
    pub start_ms: i64,
    pub end_ms: i64,
    pub cause: GapCause,
    /// Other causes that matched too, in priority order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<GapCause>,
    /// More about the cause, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// How much of one local day (or the part of it asked about) was recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DayCoverage {
    /// The local day's bounds (ms since 1970); 23 or 25 hours on a day the
    /// clocks change.
    pub start_ms: i64,
    pub end_ms: i64,
    /// The part of the day inside the range asked about, up to now.
    pub elapsed_ms: i64,
    /// Of that, the time the schedule asked to be recorded. Time that cannot
    /// be judged (recordings no longer kept, before the recording settings
    /// last changed) is not in it.
    pub expected_ms: i64,
    /// Of that, the time recorded.
    pub recorded_ms: i64,
    /// `recorded_ms / expected_ms` as 0..=100; `None` when nothing was
    /// expected.
    pub percent: Option<f64>,
    /// Gap time per cause within the day (ms).
    #[serde(default)]
    pub causes: BTreeMap<GapCause, i64>,
}

/// A camera's coverage over the range asked about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CameraCoverage {
    pub camera_id: CameraId,
    /// Gaps shorter than this are segment rollover, not gaps (ms).
    pub threshold_ms: i64,
    /// The recorder's clock when this was computed (ms since 1970).
    pub now_ms: i64,
    /// `false` when a limit was reached or an input could not be read: the
    /// gaps and percentages may then be incomplete.
    pub complete: bool,
    pub gaps: Vec<CoverageGap>,
    pub days: Vec<DayCoverage>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn causes_go_on_the_wire_by_their_snake_case_names() {
        for cause in GapCause::PRIORITY {
            let wire = serde_json::to_value(cause).unwrap();
            assert_eq!(wire, serde_json::json!(cause.as_str()));
            let back: GapCause = serde_json::from_value(wire).unwrap();
            assert_eq!(back, cause);
            assert!(!cause.label().is_empty());
        }
        assert_eq!(GapCause::Unknown.label(), "Not recorded");
    }

    #[test]
    fn causes_are_tried_from_the_most_specific() {
        assert_eq!(
            GapCause::PRIORITY,
            [
                GapCause::NotKept,
                GapCause::CameraOffline,
                GapCause::DriveMissing,
                GapCause::RecordingFailed,
                GapCause::StoppedUnexpectedly,
                GapCause::RecorderStopped,
                GapCause::ScheduleOff,
                GapCause::Unknown,
            ]
        );
        // The derived order matches, so sorted lists read in priority order.
        let mut sorted = GapCause::PRIORITY;
        sorted.sort();
        assert_eq!(sorted, GapCause::PRIORITY);
    }

    #[test]
    fn coverage_round_trips_and_leaves_out_empty_extras() {
        let coverage = CameraCoverage {
            camera_id: "cam-1".into(),
            threshold_ms: 15_000,
            now_ms: 10_000_000,
            complete: true,
            gaps: vec![
                CoverageGap {
                    start_ms: 1_000,
                    end_ms: 61_000,
                    cause: GapCause::CameraOffline,
                    also: vec![GapCause::StoppedUnexpectedly],
                    detail: None,
                },
                CoverageGap {
                    start_ms: 100_000,
                    end_ms: 200_000,
                    cause: GapCause::Unknown,
                    also: Vec::new(),
                    detail: Some("more".into()),
                },
            ],
            days: vec![DayCoverage {
                start_ms: 0,
                end_ms: 86_400_000,
                elapsed_ms: 10_000_000,
                expected_ms: 10_000_000,
                recorded_ms: 9_840_000,
                percent: Some(98.4),
                causes: BTreeMap::from([
                    (GapCause::CameraOffline, 60_000),
                    (GapCause::Unknown, 100_000),
                ]),
            }],
        };
        let wire = serde_json::to_value(&coverage).unwrap();
        assert!(wire["gaps"][0].get("detail").is_none());
        assert!(wire["gaps"][1].get("also").is_none());
        assert_eq!(
            wire["gaps"][0]["also"],
            serde_json::json!(["stopped_unexpectedly"])
        );
        assert_eq!(wire["days"][0]["causes"]["camera_offline"], 60_000);
        let back: CameraCoverage = serde_json::from_value(wire).unwrap();
        assert_eq!(back, coverage);
    }

    #[test]
    fn a_day_without_expected_time_has_no_percent() {
        let day = DayCoverage {
            start_ms: 0,
            end_ms: 1,
            elapsed_ms: 1,
            expected_ms: 0,
            recorded_ms: 0,
            percent: None,
            causes: BTreeMap::new(),
        };
        let wire = serde_json::to_value(&day).unwrap();
        assert!(wire["percent"].is_null());
        let back: DayCoverage = serde_json::from_value(wire).unwrap();
        assert_eq!(back, day);
    }
}
