//! Event choices by source (2026-11-28): the one list of what rules, filters
//! and notices can name, the same everywhere (the desktop, the portal and
//! the inventory). Four groups:
//!
//! - **On the camera**: the camera's own ONVIF events, only the kinds it
//!   supports (`GetEventProperties`, asked once per camera address); when it
//!   does not answer, every camera kind while its events are subscribed
//!   (`onvif_assumed`). A camera without ONVIF events has none.
//! - **From plugins**: each event-raising plugin bound to the camera (its
//!   manifest declares an event kind), or any plugin (`"*"`). NeuroWatch
//!   never names a plugin's classes: the plugin's own settings choose them.
//! - **Recorder problems** and **NeuroWatch Cloud** kinds.
//!
//! `events.sources` answers all of it; the inventory carries each camera's
//! part as `event_sources`.

use std::collections::BTreeMap;

use nw_core::event::EventKind;
use serde::Serialize;
use serde_json::{json, Value};

use crate::app_state::AppState;
pub use crate::plugin_host::EventPlugin;

/// `(id, label)` of each group, in the order shown.
pub const GROUPS: [(&str, &str); 4] = [
    ("camera", "On the camera"),
    ("plugins", "From plugins"),
    ("recorder", "Recorder problems"),
    ("cloud", "NeuroWatch Cloud"),
];

/// `(kind, label, group)`, in the order shown. Plugins are not kinds: they
/// are named per camera (`cameras.<id>.plugins`) or as any plugin (`*`).
pub const KINDS: [(EventKind, &str, &str); 18] = [
    (EventKind::Motion, "Motion", "camera"),
    (EventKind::Intrusion, "Intrusion", "camera"),
    (EventKind::LineCrossing, "Line crossed", "camera"),
    (EventKind::Tamper, "Tampering", "camera"),
    (EventKind::DigitalInput, "Alarm input", "camera"),
    (EventKind::CameraEvent, "Other camera events", "camera"),
    (EventKind::CameraOffline, "Camera offline", "recorder"),
    (EventKind::RecordingFailed, "Recording failed", "recorder"),
    (EventKind::DiskLow, "Disk low", "recorder"),
    (EventKind::StorageMissing, "Storage missing", "recorder"),
    (EventKind::PluginOffline, "Plugin offline", "recorder"),
    (
        EventKind::PluginLagging,
        "Plugin connection too slow",
        "recorder",
    ),
    (EventKind::RecordingWarning, "Recording problem", "recorder"),
    (EventKind::ArchiveFailed, "Archive failing", "recorder"),
    (
        EventKind::IndexFailed,
        "Recording index not written",
        "recorder",
    ),
    (EventKind::CameraMoved, "Camera address changed", "recorder"),
    (EventKind::BackupFailed, "Backup failed", "cloud"),
    (
        EventKind::BackupStreamChanged,
        "Backup stream changed",
        "cloud",
    ),
];

/// What one camera offers: the inventory's `event_sources`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CameraSources {
    /// Kind names of the camera's own events (`motion`, `intrusion`, …).
    pub onvif: Vec<&'static str>,
    /// The camera did not say what it supports: `onvif` is every camera
    /// kind, because its events are subscribed.
    pub onvif_assumed: bool,
    pub plugins: Vec<EventPlugin>,
}

impl CameraSources {
    /// What a camera with nothing to choose from offers.
    pub fn none() -> Self {
        Self {
            onvif: Vec::new(),
            onvif_assumed: false,
            plugins: Vec::new(),
        }
    }
}

/// The camera's own event kinds: declared by the camera, else all of them
/// while its events are subscribed, else none.
pub fn onvif_kinds(
    uses_onvif: bool,
    declared: Option<Vec<EventKind>>,
    subscribed: bool,
) -> (Vec<&'static str>, bool) {
    if !uses_onvif {
        return (Vec::new(), false);
    }
    match declared {
        Some(kinds) => (kinds.into_iter().map(EventKind::as_str).collect(), false),
        None if subscribed => (
            crate::onvif_events::tracker::CAMERA_KINDS
                .into_iter()
                .map(EventKind::as_str)
                .collect(),
            true,
        ),
        None => (Vec::new(), false),
    }
}

/// Every camera's choices, by the camera's own (local) id.
pub fn cameras(state: &AppState) -> BTreeMap<String, CameraSources> {
    let mut plugins = state.plugins.event_plugins(&state.config.plugins);
    state
        .config
        .cameras
        .iter()
        .chain(&state.config.cameras_over_limit)
        .map(|camera| {
            let subscribed = state.onvif_events.status(&camera.id).is_some_and(|status| {
                status.state == crate::onvif_events::SubscriptionState::Subscribed
            });
            let (onvif, onvif_assumed) = onvif_kinds(
                camera.motion.effective_source().uses_onvif(),
                state.onvif_events.declared_kinds(&camera.id),
                subscribed,
            );
            (
                camera.id.clone(),
                CameraSources {
                    onvif,
                    onvif_assumed,
                    plugins: plugins.remove(&camera.id).unwrap_or_default(),
                },
            )
        })
        .collect()
}

/// The answer of `events.sources`.
pub fn answer(state: &AppState) -> Value {
    let groups: Vec<Value> = GROUPS
        .iter()
        .map(|(id, label)| json!({"id": id, "label": label}))
        .collect();
    let kinds: Vec<Value> = KINDS
        .iter()
        .map(|(kind, label, group)| json!({"kind": kind.as_str(), "label": label, "group": group}))
        .collect();
    json!({"groups": groups, "kinds": kinds, "cameras": cameras(state)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_has_one_label_and_a_known_group() {
        let groups: Vec<&str> = GROUPS.iter().map(|(id, _)| *id).collect();
        let mut seen = std::collections::HashSet::new();
        for (kind, label, group) in KINDS {
            assert!(seen.insert(kind), "{kind:?} twice");
            assert!(!label.is_empty() && groups.contains(&group));
        }
        // Not offered: an object (a plugin's: chosen by plugin), and the two
        // kinds that are not alerts.
        for hidden in [
            EventKind::Object,
            EventKind::BackendStarted,
            EventKind::Bookmark,
        ] {
            assert!(!seen.contains(&hidden), "{hidden:?}");
        }
        assert_eq!(seen.len(), EventKind::ALL.len() - 3);
    }

    #[test]
    fn the_cameras_own_kinds_are_declared_assumed_or_none() {
        let declared = Some(vec![EventKind::Motion, EventKind::Intrusion]);
        assert_eq!(
            onvif_kinds(true, declared.clone(), true),
            (vec!["motion", "intrusion"], false)
        );
        // Declared, though not subscribed right now: still what it supports.
        assert_eq!(
            onvif_kinds(true, declared.clone(), false),
            (vec!["motion", "intrusion"], false)
        );
        // A camera that declares nothing it can send offers nothing, not "all".
        assert_eq!(onvif_kinds(true, Some(vec![]), true), (vec![], false));
        // No answer: every camera kind while subscribed, nothing otherwise.
        let (all, assumed) = onvif_kinds(true, None, true);
        assert!(assumed);
        assert_eq!(
            all,
            [
                "motion",
                "intrusion",
                "line_crossing",
                "tamper",
                "digital_input",
                "camera_event"
            ]
        );
        assert_eq!(onvif_kinds(true, None, false), (vec![], false));
        // No ONVIF events on the camera: no such group, whatever was declared.
        assert_eq!(onvif_kinds(false, declared, true), (vec![], false));
    }
}
