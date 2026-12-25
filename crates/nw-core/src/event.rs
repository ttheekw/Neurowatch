//! Application event types published on the EventBus.

use crate::camera::CameraId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NeuroEvent {
    /// Camera pipeline changed state (streaming, reconnecting, error, stopped).
    PipelineState {
        cam_id: CameraId,
        state: String,
        detail: Option<String>,
    },
    /// Motion detected on a camera (V2+).
    Motion {
        cam_id: CameraId,
        timestamp_us: i64,
        sensitivity: u8,
    },
    /// AI object detected on a camera (V3+).
    ObjectDetected {
        cam_id: CameraId,
        timestamp_us: i64,
        label: String,
        confidence: f32,
        bbox: [f32; 4], // [x, y, width, height] normalised 0..1
        payload: serde_json::Value,
    },
    /// Recording segment completed (V2+).
    RecordingSegment {
        cam_id: CameraId,
        path: String,
        start_us: i64,
        end_us: i64,
        flags: u32,
    },
}

/// What happened. Stored as its snake_case name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Motion,
    /// Something entered a watched area (camera analytics).
    Intrusion,
    LineCrossing,
    /// The camera was covered, moved or defocused.
    Tamper,
    /// A camera's alarm input changed.
    DigitalInput,
    /// Another camera event, named by its ONVIF topic.
    CameraEvent,
    /// A plugin raised this (an object-detection plugin's class, named by
    /// the plugin: its label is the event's `detail`, "Forklift"). Never
    /// offered as a choice: rules and filters name the plugin instead.
    /// `person`, `vehicle` and `animal` were kinds of their own until
    /// 2026-11-28; stored history with those names reads as this kind (see
    /// [`EventKind::parse_legacy`]).
    Object,
    CameraOffline,
    RecordingFailed,
    DiskLow,
    /// A recording location is not there (an unmounted drive or network
    /// share): nothing is recorded to it until it is back.
    StorageMissing,
    /// An analytics plugin stopped answering; the recorder keeps trying.
    PluginOffline,
    /// A camera with a Cloud Backup plan is not being backed up (no
    /// connection to the backup server, a camera problem, or footage piling
    /// up unsent); the recorder keeps trying.
    BackupFailed,
    /// A camera's stream sends more than its Cloud Backup plan was priced
    /// for (bitrate, frame rate, size or codec); it is still backed up.
    BackupStreamChanged,
    /// A plugin over the network is not getting a camera's video fast enough
    /// (the connection is too slow, so the recorder skips some of it).
    PluginLagging,
    /// A camera is recorded, but something about its recording is wrong
    /// (its detector reports no events while only events are kept; its
    /// stream's format keeps changing; its timestamps do not advance). The
    /// detail says which.
    RecordingWarning,
    /// The archive keeps failing: recordings due for it stay on the
    /// recording drive, where cleanup deletes the oldest.
    ArchiveFailed,
    /// The recording index cannot be written (the drive holding the
    /// recorder's data is full): new recordings do not show in playback and
    /// cleanup does not see them.
    IndexFailed,
    /// A network camera was found at another IP address by its hardware
    /// identity (`crate::camera_move`): suggested, or moved there. The detail
    /// says which, with both addresses.
    CameraMoved,
    BackendStarted,
    Bookmark,
}

impl EventKind {
    pub const ALL: [EventKind; 21] = [
        Self::Motion,
        Self::Intrusion,
        Self::LineCrossing,
        Self::Tamper,
        Self::DigitalInput,
        Self::CameraEvent,
        Self::Object,
        Self::CameraOffline,
        Self::RecordingFailed,
        Self::DiskLow,
        Self::StorageMissing,
        Self::PluginOffline,
        Self::BackupFailed,
        Self::BackupStreamChanged,
        Self::PluginLagging,
        Self::RecordingWarning,
        Self::ArchiveFailed,
        Self::IndexFailed,
        Self::CameraMoved,
        Self::BackendStarted,
        Self::Bookmark,
    ];

    /// Names an older recorder stored for what plugins found, with the
    /// detail each reads as now (`Object`, detail "Person").
    pub const LEGACY: [(&'static str, &'static str); 3] = [
        ("person", "Person"),
        ("vehicle", "Vehicle"),
        ("animal", "Animal"),
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Motion => "motion",
            Self::Intrusion => "intrusion",
            Self::LineCrossing => "line_crossing",
            Self::Tamper => "tamper",
            Self::DigitalInput => "digital_input",
            Self::CameraEvent => "camera_event",
            Self::Object => "object",
            Self::CameraOffline => "camera_offline",
            Self::RecordingFailed => "recording_failed",
            Self::DiskLow => "disk_low",
            Self::StorageMissing => "storage_missing",
            Self::PluginOffline => "plugin_offline",
            Self::BackupFailed => "backup_failed",
            Self::BackupStreamChanged => "backup_stream_changed",
            Self::PluginLagging => "plugin_lagging",
            Self::RecordingWarning => "recording_warning",
            Self::ArchiveFailed => "archive_failed",
            Self::IndexFailed => "index_failed",
            Self::CameraMoved => "camera_moved",
            Self::BackendStarted => "backend_started",
            Self::Bookmark => "bookmark",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }

    /// A kind removed on 2026-11-28 (`person`, `vehicle`, `animal`) as stored
    /// history has it: [`Self::Object`] and the detail it reads as.
    pub fn parse_legacy(name: &str) -> Option<(Self, &'static str)> {
        Self::LEGACY
            .iter()
            .find(|(legacy, _)| *legacy == name)
            .map(|(_, detail)| (Self::Object, *detail))
    }

    /// [`Self::parse`], else [`Self::parse_legacy`] (the kind only).
    pub fn parse_any(name: &str) -> Option<Self> {
        Self::parse(name).or_else(|| Self::parse_legacy(name).map(|(kind, _)| kind))
    }

    /// Something seen happening on a camera: what tiles flag, event
    /// pictures are taken for and event-based recording keeps.
    pub fn is_activity(self) -> bool {
        matches!(
            self,
            Self::Motion | Self::Intrusion | Self::LineCrossing | Self::Object
        )
    }

    /// [`Self::is_activity`] kinds as an SQL list: `('motion', …)`, with the
    /// [`Self::LEGACY`] names old history was stored under.
    pub const ACTIVITY_SQL: &'static str =
        "('motion','intrusion','line_crossing','object','person','vehicle','animal')";
}

/// Who reported an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    /// NeuroWatch's own motion detector.
    Builtin,
    /// The camera, over ONVIF.
    Onvif,
    /// NeuroWatch itself (camera offline, recording failed, disk).
    System,
    /// A person (bookmarks).
    User,
    /// An analytics plugin; the event's `topic` holds the plugin's id.
    Plugin,
}

impl EventSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Onvif => "onvif",
            Self::System => "system",
            Self::User => "user",
            Self::Plugin => "plugin",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [
            Self::Builtin,
            Self::Onvif,
            Self::System,
            Self::User,
            Self::Plugin,
        ]
        .into_iter()
        .find(|source| source.as_str() == name)
    }
}

/// One stored event. Times are milliseconds since the Unix epoch, like the
/// recording index. `end_ms` is `None` while the event is still going on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub id: i64,
    /// `None` for events of the whole node (disk low, backend started).
    pub camera_id: Option<CameraId>,
    pub kind: EventKind,
    pub source: EventSource,
    pub start_ms: i64,
    pub end_ms: Option<i64>,
    /// The camera's ONVIF topic, for camera events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Strength, 0..1 (motion area, analytics confidence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    /// Ids of the zones that fired.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zones: Vec<String>,
    /// Union of the moving area, normalised `[x, y, width, height]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f32; 4]>,
    /// Picture of the event, relative to the events directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
    /// Short human-readable detail (the failure, the input's name, a note).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub acknowledged: bool,
    /// A bookmark whose recordings are kept: cleanup never deletes the
    /// footage it covers, and the bookmark never expires.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept: bool,
    /// A plugin marked it a detection: recorded and listed, never fires
    /// alert rules. `false` (alert) for every other event.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detection: bool,
    /// Stored by an older recorder as `person`, `vehicle` or `animal`: read
    /// as kind `object` with that name as the `detail`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
}

/// What changed about an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventPhase {
    Start,
    Update,
    End,
}

/// An event as it starts, changes and ends, numbered in order (`seq`) so a
/// client can ask for everything after the last one it saw.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventNotice {
    pub seq: u64,
    pub phase: EventPhase,
    pub event: EventRecord,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_through_their_names() {
        for kind in EventKind::ALL {
            assert_eq!(EventKind::parse(kind.as_str()), Some(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::json!(kind.as_str())
            );
        }
        assert_eq!(EventKind::parse("nope"), None);
    }

    #[test]
    fn removed_kinds_read_as_objects_named_by_their_old_kind() {
        assert_eq!(EventKind::parse("person"), None);
        assert_eq!(
            EventKind::parse_legacy("person"),
            Some((EventKind::Object, "Person"))
        );
        assert_eq!(
            EventKind::parse_legacy("animal"),
            Some((EventKind::Object, "Animal"))
        );
        assert_eq!(EventKind::parse_legacy("object"), None);
        assert_eq!(EventKind::parse_any("vehicle"), Some(EventKind::Object));
        assert_eq!(EventKind::parse_any("motion"), Some(EventKind::Motion));
        assert_eq!(EventKind::parse_any("nope"), None);
    }

    #[test]
    fn the_activity_sql_list_is_the_activity_kinds() {
        let names: Vec<String> = EventKind::ALL
            .into_iter()
            .filter(|kind| kind.is_activity())
            .map(|kind| format!("'{}'", kind.as_str()))
            .chain(
                EventKind::LEGACY
                    .iter()
                    .map(|(name, _)| format!("'{name}'")),
            )
            .collect();
        assert_eq!(EventKind::ACTIVITY_SQL, format!("({})", names.join(",")));
    }

    #[test]
    fn event_records_read_both_older_and_extended_relay_payloads() {
        let mut payload = serde_json::json!({
            "id": 1, "camera_id": "camera", "kind": "motion", "source": "builtin",
            "start_ms": 10, "end_ms": null, "acknowledged": false
        });
        let old: EventRecord = serde_json::from_value(payload.clone()).unwrap();
        assert!(old.score.is_none() && old.zones.is_empty());
        payload["score"] = serde_json::Value::Null;
        let unscored: EventRecord = serde_json::from_value(payload.clone()).unwrap();
        assert!(unscored.score.is_none());
        payload["score"] = serde_json::json!(0.75);
        payload["zones"] = serde_json::json!(["1", "2", "3", "4", "5", "6", "7", "8"]);
        payload["has_image"] = serde_json::json!(true);
        let extended: EventRecord = serde_json::from_value(payload).unwrap();
        assert_eq!(extended.id, old.id);
        assert_eq!(extended.score, Some(0.75));
        assert_eq!(extended.zones.len(), 8);
    }

    #[test]
    fn sources_round_trip_through_their_names() {
        for source in [
            EventSource::Builtin,
            EventSource::Onvif,
            EventSource::System,
            EventSource::User,
        ] {
            assert_eq!(EventSource::parse(source.as_str()), Some(source));
        }
    }
}
