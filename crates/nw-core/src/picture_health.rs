//! Camera picture health: what the recorder found when it compared a
//! camera's picture with the reference picture it keeps for that camera
//! (covered, blinded, moved, out of focus, stuck in night mode), and the
//! settings of those checks.
//!
//! Plain data shared by the backend and its clients; the checks themselves
//! live in the backend (`nw_backend::picture_health`).

use serde::{Deserialize, Serialize};

use crate::camera::CameraId;

/// Shortest time between two scheduled checks of one camera, in minutes.
pub const MIN_INTERVAL_MINUTES: u32 = 5;
/// Longest time between two scheduled checks of one camera, in minutes.
pub const MAX_INTERVAL_MINUTES: u32 = 240;
/// Time between two scheduled checks of one camera unless set otherwise.
pub const DEFAULT_INTERVAL_MINUTES: u32 = 20;

/// Where a camera's picture checks stand.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PictureStatus {
    /// The picture matches its reference.
    Ok,
    /// A problem was confirmed ([`CameraPictureHealth::findings`]).
    Warning,
    /// No reference picture yet: one is taken once the camera streams
    /// cleanly, or when a user confirms the view.
    #[default]
    NoReference,
    /// Checks are off for this camera or for every camera.
    Disabled,
    /// A check asked for is waiting or running.
    Checking,
    /// No live picture could be had without opening a connection.
    Unavailable,
}

impl PictureStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warning => "warning",
            Self::NoReference => "no_reference",
            Self::Disabled => "disabled",
            Self::Checking => "checking",
            Self::Unavailable => "unavailable",
        }
    }
}

/// A problem with a camera's picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// The picture is flat and dark or a flat colour: the lens is covered,
    /// taped or painted.
    Covered,
    /// The picture is flat and bright: a flashlight, a laser or white paint.
    Blinded,
    /// A large part of the picture that had detail is now flat.
    PartlyCovered,
    /// The view no longer matches the reference: moved or re-aimed.
    Moved,
    /// The picture lost most of its detail: out of focus or a dirty lens.
    Defocused,
    /// A colour camera shows a grey picture in daylight: its IR cut filter
    /// is stuck in night mode.
    StuckNightMode,
}

impl FindingKind {
    pub const ALL: [FindingKind; 6] = [
        Self::Covered,
        Self::Blinded,
        Self::PartlyCovered,
        Self::Moved,
        Self::Defocused,
        Self::StuckNightMode,
    ];

    /// Its snake_case name (the event topic's last part).
    pub fn slug(self) -> &'static str {
        match self {
            Self::Covered => "covered",
            Self::Blinded => "blinded",
            Self::PartlyCovered => "partly_covered",
            Self::Moved => "moved",
            Self::Defocused => "defocused",
            Self::StuckNightMode => "stuck_night_mode",
        }
    }

    /// The kind a [`Self::slug`] names.
    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.slug() == slug)
    }

    /// Whether this finding means the picture no longer shows what zones
    /// and privacy masks were drawn on. A stuck night mode keeps the view.
    pub fn moves_the_view(self) -> bool {
        !matches!(self, Self::StuckNightMode)
    }
}

/// A hint about the picture that is never an alert.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HintKind {
    /// Bright blobs or strands near the lens at night: a spider web, or IR
    /// light reflected back into the lens.
    #[default]
    SpiderwebOrIrGlare,
}

/// How readily a change is reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    /// Only clear changes, confirmed once more.
    Low,
    #[default]
    Normal,
    /// Smaller changes too.
    High,
}

impl Sensitivity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

/// One confirmed problem with a camera's picture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Finding {
    pub kind: FindingKind,
    /// A short plain-English title ("Camera may have been moved").
    pub title: String,
    /// What was seen and what to do, in plain English.
    pub detail: String,
    /// When it was confirmed, ms since the Unix epoch.
    pub since_ms: i64,
    /// The event raised for it; `None` inside the cooldown.
    pub event_id: Option<i64>,
    /// For [`FindingKind::Moved`]: how far the view moved, `[x, y]` in
    /// pixels of the 80 × 45 analysis picture (positive: right, down).
    pub shift: Option<[i32; 2]>,
}

impl Default for Finding {
    fn default() -> Self {
        Self {
            kind: FindingKind::Covered,
            title: String::new(),
            detail: String::new(),
            since_ms: 0,
            event_id: None,
            shift: None,
        }
    }
}

/// A hint shown with a camera's picture health; never an event.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hint {
    pub kind: HintKind,
    pub text: String,
    pub since_ms: i64,
    /// Motion and intrusion events of the camera in the last hour.
    pub motion_last_hour: u32,
}

/// The settings of the picture checks. Kept in their own file, never in the
/// recorder's configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PictureHealthSettings {
    /// Checks on for every camera (each may still be turned off). Off until
    /// a user turns them on: they decode pictures.
    pub enabled: bool,
    /// Minutes between two scheduled checks of one camera.
    pub interval_minutes: u32,
    pub sensitivity: Sensitivity,
    /// Take a camera's reference picture by itself once the camera has
    /// streamed cleanly for a while.
    pub auto_reference: bool,
    /// Cameras whose checks are off.
    pub disabled_cameras: Vec<CameraId>,
}

impl Default for PictureHealthSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_minutes: DEFAULT_INTERVAL_MINUTES,
            sensitivity: Sensitivity::Normal,
            auto_reference: true,
            disabled_cameras: Vec::new(),
        }
    }
}

impl PictureHealthSettings {
    /// These settings with the interval within its limits and each camera
    /// named once.
    pub fn clamped(mut self) -> Self {
        self.interval_minutes = self
            .interval_minutes
            .clamp(MIN_INTERVAL_MINUTES, MAX_INTERVAL_MINUTES);
        let mut seen = std::collections::HashSet::new();
        self.disabled_cameras.retain(|id| seen.insert(id.clone()));
        self
    }

    /// Whether `camera_id` is checked.
    pub fn checks(&self, camera_id: &str) -> bool {
        self.enabled && !self.disabled_cameras.iter().any(|id| id == camera_id)
    }

    /// Turn the checks of `camera_id` on or off.
    pub fn set_camera(&mut self, camera_id: &str, enabled: bool) {
        self.disabled_cameras.retain(|id| id != camera_id);
        if !enabled {
            self.disabled_cameras.push(camera_id.to_owned());
        }
    }
}

/// A camera's picture health as the backend reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraPictureHealth {
    pub status: PictureStatus,
    /// Whether this camera is checked.
    pub enabled: bool,
    /// Why the status is what it is, when that is not obvious ("Waiting for
    /// a live picture").
    pub reason: Option<String>,
    pub findings: Vec<Finding>,
    pub hint: Option<Hint>,
    /// When the camera's picture was last analysed, ms since the Unix epoch.
    pub last_checked_ms: Option<i64>,
    /// When its reference picture was taken, ms since the Unix epoch.
    pub reference_captured_ms: Option<i64>,
    /// A finding moved the view while the camera has detection zones or
    /// privacy masks: they may no longer line up.
    pub zones_may_not_line_up: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_round_trips_through_json_with_snake_case_names() {
        let health = CameraPictureHealth {
            status: PictureStatus::Warning,
            enabled: true,
            reason: None,
            findings: vec![Finding {
                kind: FindingKind::StuckNightMode,
                title: "t".into(),
                detail: "d".into(),
                since_ms: 5,
                event_id: Some(9),
                shift: Some([-3, 1]),
            }],
            hint: Some(Hint {
                kind: HintKind::SpiderwebOrIrGlare,
                text: "h".into(),
                since_ms: 7,
                motion_last_hour: 31,
            }),
            last_checked_ms: Some(10),
            reference_captured_ms: Some(1),
            zones_may_not_line_up: true,
        };
        let json = serde_json::to_value(&health).unwrap();
        assert_eq!(json["status"], "warning");
        assert_eq!(json["findings"][0]["kind"], "stuck_night_mode");
        assert_eq!(json["hint"]["kind"], "spiderweb_or_ir_glare");
        let back: CameraPictureHealth = serde_json::from_value(json).unwrap();
        assert_eq!(back, health);
    }

    #[test]
    fn missing_fields_take_their_defaults() {
        let health: CameraPictureHealth = serde_json::from_str("{}").unwrap();
        assert_eq!(health.status, PictureStatus::NoReference);
        assert!(health.findings.is_empty());
        let settings: PictureHealthSettings =
            serde_json::from_str(r#"{"sensitivity":"high"}"#).unwrap();
        assert!(!settings.enabled, "off until a user turns it on");
        assert!(settings.auto_reference);
        assert_eq!(settings.interval_minutes, DEFAULT_INTERVAL_MINUTES);
        assert_eq!(settings.sensitivity, Sensitivity::High);
    }

    #[test]
    fn settings_are_clamped_and_cameras_toggle() {
        let mut settings = PictureHealthSettings {
            enabled: true,
            interval_minutes: 1,
            disabled_cameras: vec!["a".into(), "a".into()],
            ..Default::default()
        }
        .clamped();
        assert_eq!(settings.interval_minutes, MIN_INTERVAL_MINUTES);
        assert_eq!(settings.disabled_cameras, vec!["a".to_owned()]);
        assert!(!settings.checks("a"));
        assert!(settings.checks("b"));
        settings.set_camera("a", true);
        settings.set_camera("b", false);
        assert!(settings.checks("a") && !settings.checks("b"));
        settings.enabled = false;
        assert!(!settings.checks("a"));
        let long = PictureHealthSettings {
            interval_minutes: 10_000,
            ..Default::default()
        }
        .clamped();
        assert_eq!(long.interval_minutes, MAX_INTERVAL_MINUTES);
    }

    #[test]
    fn slugs_name_each_kind_once() {
        for kind in FindingKind::ALL {
            assert_eq!(FindingKind::from_slug(kind.slug()), Some(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::json!(kind.slug())
            );
        }
        assert!(!FindingKind::StuckNightMode.moves_the_view());
        assert!(FindingKind::Moved.moves_the_view());
        assert_eq!(Sensitivity::parse("low"), Some(Sensitivity::Low));
        assert_eq!(Sensitivity::parse("x"), None);
    }
}
