//! Application configuration — JSON persistence with atomic writes.

use anyhow::Context as _;
use nw_core::camera::{CameraConfig, RuntimeMode};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub version: u32,
    #[serde(default, skip_serializing_if = "RuntimeMode::is_local_standalone")]
    pub runtime_mode: RuntimeMode,
    pub site_name: String,
    /// The recorder's time zone, an IANA name ("Asia/Tokyo"); `None` (or
    /// left out) follows the system zone or `TZ`. Recording day folders,
    /// schedules, alert rule hours and texts, the archive window, export
    /// file names and watermarks follow it (`crate::local_time`). A stored
    /// name that is not valid is logged and treated as not set.
    #[serde(
        default,
        deserialize_with = "deserialize_timezone",
        skip_serializing_if = "Option::is_none"
    )]
    pub timezone: Option<String>,
    pub wall: WallConfig,
    pub cameras: Vec<CameraConfig>,
    /// Cameras an older free version held back over its camera limit, kept
    /// as they were and run again while the license leaves room
    /// (`crate::edition::promote_held`). Loading never adds to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cameras_over_limit: Vec<CameraConfig>,
    pub ui: UiConfig,
    #[serde(default)]
    pub debug: DebugConfig,
    /// How video is decoded (`crate::pipeline::hwaccel`).
    #[serde(default)]
    pub video: VideoConfig,
    #[serde(default)]
    pub recording: RecordingGlobalConfig,
    #[serde(default)]
    pub motion: MotionGlobalConfig,
    #[serde(default)]
    pub events: EventsConfig,
    /// Exported clips (`crate::export`).
    #[serde(default, skip_serializing_if = "is_default_exports")]
    pub exports: ExportsConfig,
    /// What the web portal may do beyond its usual requests.
    #[serde(default, skip_serializing_if = "is_default_web_portal")]
    pub web_portal: WebPortalConfig,
    /// The audit log's retention (`crate::audit`). Always written, so
    /// clients can tell a recorder that has the audit log.
    #[serde(default)]
    pub audit: crate::audit::AuditConfig,
    /// Alert notifications: channels and rules (`crate::alerts`).
    #[serde(default, skip_serializing_if = "is_default_alerts")]
    pub alerts: crate::alerts::AlertsConfig,
    /// MQTT and Home Assistant (`crate::mqtt`).
    #[serde(default, skip_serializing_if = "crate::mqtt::MqttConfig::is_default")]
    pub mqtt: crate::mqtt::MqttConfig,
    /// The RTSP restreaming server and its combined streams (`crate::restream`).
    /// Reading it never fails: recording comes first.
    #[serde(
        default,
        skip_serializing_if = "crate::restream::RestreamConfig::is_default"
    )]
    pub restream: crate::restream::RestreamConfig,
    /// Local accounts and the sign-in requirement (`crate::accounts`).
    #[serde(default, skip_serializing_if = "is_default_accounts")]
    pub accounts: crate::accounts::AccountsConfig,
    #[serde(default)]
    pub monitors: MonitorsConfig,
    /// The desktop UI's extra windows, reopened when the app starts again.
    #[serde(default)]
    pub desktop: DesktopConfig,
    /// Analytics plugin daemons and the cameras bound to them (`crate::plugin_host`).
    #[serde(
        default,
        skip_serializing_if = "crate::plugin_host::PluginsConfig::is_empty"
    )]
    pub plugins: crate::plugin_host::PluginsConfig,
    /// The daily recording proof digest (`crate::recording::proof`); off
    /// until turned on, and left out of the file while at its defaults.
    #[serde(
        default,
        skip_serializing_if = "crate::recording::proof::DailyProofConfig::is_default"
    )]
    pub daily_proof: crate::recording::proof::DailyProofConfig,
}

#[cfg(test)]
mod recording_policy_tests {
    use super::*;

    #[test]
    fn v4_migration_keeps_continuous_defaults_fullscreen_choice_and_legacy_string() {
        let path =
            std::env::temp_dir().join(format!("nw-policy-config-{}.json", uuid::Uuid::new_v4()));
        let mut config = AppConfig {
            version: 3,
            ..AppConfig::default()
        };
        config.ui.fullscreen = false;
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://example.invalid/1");
        camera.recording.schedule = Some("0 8 * * 1-5".into());
        config.cameras.push(camera);
        config.save(&path).unwrap();
        let loaded = AppConfig::load_or_default(&path).unwrap();
        assert_eq!(loaded.version, 4);
        assert!(!loaded.ui.fullscreen);
        assert_eq!(
            loaded.cameras[0].recording.mode,
            nw_core::camera::RecordingMode::Continuous
        );
        assert_eq!(
            loaded.cameras[0].recording.schedule.as_deref(),
            Some("0 8 * * 1-5")
        );
        assert!(loaded.cameras[0].recording.weekly_rules.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    /// A Windows USB camera's device path (backslashes, `?`, `#`, `&`, `{}`)
    /// is saved and read back byte for byte.
    #[test]
    fn a_windows_usb_camera_address_is_saved_and_read_back_unchanged() {
        let path =
            std::env::temp_dir().join(format!("nw-usb-config-{}.json", uuid::Uuid::new_v4()));
        let address = crate::pipeline::capture::tests::mf_address();
        let mut config = AppConfig::default();
        config
            .cameras
            .push(nw_core::camera::CameraConfig::new("Desk", &address));
        config.save(&path).unwrap();
        let loaded = AppConfig::load_or_default(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(loaded.cameras[0].url, address);
        assert_eq!(loaded.cameras[0].username, None);
        assert_eq!(loaded.cameras[0].protocol, "auto");
    }
}

#[cfg(test)]
mod two_step_config_tests {
    use super::*;

    #[test]
    fn configs_without_two_step_load_and_save_unchanged() {
        // A user as written before two-step sign-in existed.
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        old["accounts"] = serde_json::json!({"enabled": true, "users": [{"username": "ann",
            "role": "admin", "password": {"salt": "c2FsdA", "hash": "aGFzaA",
            "iterations": 600000}}]});
        let config: AppConfig = serde_json::from_value(old).unwrap();
        let user = &config.accounts.users[0];
        assert!(user.two_step.is_none());
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(
            saved["accounts"]["users"][0],
            serde_json::json!({"username": "ann", "role": "admin", "cameras": [],
                "password": {"salt": "c2FsdA", "hash": "aGFzaA", "iterations": 600000}}),
            "no two_step key is written for a user without it"
        );
        let path =
            std::env::temp_dir().join(format!("nw-two-step-config-{}.json", uuid::Uuid::new_v4()));
        config.save(&path).unwrap();
        let loaded = AppConfig::load_or_default(&path).unwrap();
        assert_eq!(loaded.accounts, config.accounts);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("two_step"));
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(all(test, unix))]
mod private_file_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_saved_config_is_readable_only_by_its_owner_whatever_the_umask() {
        let dir = std::env::temp_dir().join(format!("nw-private-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        // A loose leftover temp file and a link planted at the temp name.
        let elsewhere = dir.join("elsewhere");
        std::fs::write(&elsewhere, b"untouched").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("config.json.tmp")).unwrap();
        AppConfig::default().save(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod audit_config_tests {
    use super::*;

    #[test]
    fn a_config_without_an_audit_section_keeps_90_days_and_a_saved_one_has_it() {
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("audit");
        let config: AppConfig = serde_json::from_value(old).unwrap();
        assert_eq!(config.audit.retention_days, 90);
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(saved["audit"]["retention_days"], 90);
        let mut changed = config;
        changed.audit.retention_days = 30;
        let text = serde_json::to_string(&changed).unwrap();
        let back: AppConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back.audit.retention_days, 30);
    }
}

#[cfg(test)]
mod retention_target_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retention_targets_are_unset_by_default_and_not_written_until_set() {
        // A config written before the setting existed loads unchanged.
        let old = serde_json::to_value(AppConfig::default()).unwrap();
        assert!(old["recording"].get("retention_target").is_none());
        let config: AppConfig = serde_json::from_value(old).unwrap();
        assert_eq!(
            config.recording.retention_target,
            RetentionTargetConfig::default()
        );
        // Set: written, and read back.
        let set = RetentionTargetConfig::changed(
            &config.recording.retention_target,
            &json!({"days": 30, "cameras": {"cam-1": 14, "cam-2": null}}),
        )
        .unwrap();
        assert_eq!(set.days, Some(30));
        assert_eq!(
            set.cameras.len(),
            1,
            "null leaves a camera without a target"
        );
        let mut changed = config.clone();
        changed.recording.retention_target = set.clone();
        let saved = serde_json::to_value(&changed).unwrap();
        assert_eq!(
            saved["recording"]["retention_target"],
            json!({"days": 30, "cameras": {"cam-1": 14}})
        );
        let back: AppConfig = serde_json::from_value(saved).unwrap();
        assert_eq!(back.recording.retention_target, set);
        // Cleared again: not written at all.
        let cleared =
            RetentionTargetConfig::changed(&set, &json!({"days": null, "cameras": {}})).unwrap();
        changed.recording.retention_target = cleared;
        let saved = serde_json::to_value(&changed).unwrap();
        assert!(saved["recording"].get("retention_target").is_none());
        // Leaving a field out keeps it.
        let kept = RetentionTargetConfig::changed(&set, &json!({"days": 60})).unwrap();
        assert_eq!(kept.cameras, set.cameras);
        assert_eq!(kept.targets().days, Some(60));
    }

    #[test]
    fn retention_targets_out_of_range_are_refused_and_change_nothing() {
        let current = RetentionTargetConfig {
            days: Some(30),
            cameras: [("cam-1".to_owned(), 14)].into_iter().collect(),
        };
        for bad in [
            json!({"days": 0}),
            json!({"days": 3651}),
            json!({"days": "30"}),
            json!({"days": -1}),
            json!({"days": 7.5}),
            json!({"cameras": {"cam-1": 0}}),
            json!({"cameras": {"": 10}}),
            json!({"cameras": [14]}),
        ] {
            let error = RetentionTargetConfig::changed(&current, &bad);
            assert!(error.is_err(), "{bad}");
        }
        for good in [1, 3650] {
            let next = RetentionTargetConfig::changed(&current, &json!({"days": good})).unwrap();
            assert_eq!(next.days, Some(good));
        }
    }
}

#[cfg(test)]
mod events_config_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn event_pictures_stay_whole_and_unmarked_unless_chosen() {
        // A config written before the settings existed: as before.
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        old["events"] = json!({"retention_days": 7, "push_port": 0});
        let config: AppConfig = serde_json::from_value(old).unwrap();
        assert!(!config.events.draw_box && !config.events.crop_to_object);
        assert_eq!(config.events.retention_days, 7);
        assert!(!EventsConfig::default().draw_box && !EventsConfig::default().crop_to_object);
        // Written out, so the apps know this recorder has them.
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(saved["events"]["draw_box"], false);
        assert_eq!(saved["events"]["crop_to_object"], false);

        let next = EventsConfig::changed(
            &config.events,
            &json!({"draw_box": true, "crop_to_object": true}),
        )
        .unwrap();
        assert!(next.draw_box && next.crop_to_object);
        assert_eq!(next.retention_days, 7, "the others stay");
        let back: EventsConfig =
            serde_json::from_value(serde_json::to_value(&next).unwrap()).unwrap();
        assert!(back.draw_box && back.crop_to_object);
        let off = EventsConfig::changed(&next, &json!({"crop_to_object": false})).unwrap();
        assert!(off.draw_box && !off.crop_to_object);
        for bad in [json!({"draw_box": 1}), json!({"crop_to_object": "yes"})] {
            let error = EventsConfig::changed(&next, &bad).unwrap_err().to_string();
            assert!(error.contains("true or false"), "{error}");
        }
    }
}

#[cfg(test)]
mod video_config_tests {
    use super::*;

    #[test]
    fn decoder_choice_defaults_to_auto_round_trips_and_is_validated() {
        // A config written before the setting existed reads as automatic.
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("video");
        let config: AppConfig = serde_json::from_value(old).unwrap();
        assert_eq!(config.video.decoder, VideoDecoder::Auto);

        for decoder in VideoDecoder::ALL {
            let mut config = AppConfig::default();
            config.video.decoder = decoder;
            let text = serde_json::to_string(&config).unwrap();
            assert!(text.contains(&format!("\"decoder\":\"{}\"", decoder.id())));
            let back: AppConfig = serde_json::from_str(&text).unwrap();
            assert_eq!(back.video.decoder, decoder);
            assert_eq!(VideoDecoder::from_id(decoder.id()), Some(decoder));
        }

        let current = VideoConfig::default();
        let next =
            VideoConfig::changed(&current, &serde_json::json!({"decoder": "nvdec"})).unwrap();
        assert_eq!(next.decoder, VideoDecoder::Nvdec);
        assert_eq!(
            VideoConfig::changed(&next, &serde_json::json!({})).unwrap(),
            next,
            "nothing asked, nothing changed"
        );
        for bad in [
            serde_json::json!("cuda"),
            serde_json::json!(3),
            serde_json::json!("NVDEC"),
        ] {
            let error = VideoConfig::changed(&current, &serde_json::json!({"decoder": bad}))
                .unwrap_err()
                .to_string();
            assert!(error.contains("software"), "{error}");
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WallConfig {
    pub rows: u32,
    pub cols: u32,
    pub auto_fit: bool,
    pub page_interval_sec: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiConfig {
    pub theme: String,
    pub fullscreen: bool,
    /// In fullscreen with the panels hidden, show the status readings over
    /// the video (half opaque) while the title strip is hidden.
    #[serde(default = "default_true")]
    pub fullscreen_status: bool,
    /// Opacity of that overlay's background, in percent (0–100).
    #[serde(default = "default_status_opacity")]
    pub fullscreen_status_opacity: u8,
    /// Desktop live-preview frame-rate limits.
    #[serde(default)]
    pub preview_fps: PreviewFpsConfig,
    /// Analytics plugins' drawings on the desktop video wall.
    #[serde(default)]
    pub wall_drawings: WallDrawings,
    /// While a tile shows a plugin's drawings, show only the pictures the
    /// plugin analysed, each with its own drawing (the video then runs at
    /// the plugin's frame rate, a little behind live).
    #[serde(default = "default_true")]
    pub drawings_on_analysed: bool,
    /// Plugins' counts over a tile whose camera has no choice of its own in
    /// `tile_plugins`; off until asked for.
    #[serde(default)]
    pub show_counts: bool,
    /// The time, codec and frame rate strip on each live wall tile.
    #[serde(default = "default_true")]
    pub show_tile_info: bool,
    /// What the desktop's video wall shows of a SMARTV opened large.
    #[serde(default, deserialize_with = "known_or_default")]
    pub smartv_large: SmartvLarge,
    /// What each camera's tile shows of its plugins (the tile's own buttons).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub tile_plugins: std::collections::BTreeMap<String, TilePluginView>,
}

/// One camera's choice on the desktop's video wall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TilePluginView {
    #[serde(default = "default_true")]
    pub drawings: bool,
    #[serde(default)]
    pub counts: bool,
}

/// Which analytics plugin drawings the desktop video wall shows (the
/// Plugins tab always shows every layer of the camera it shows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WallDrawings {
    /// None.
    Off,
    /// Each camera's chosen layers (`plugins.bindings[].wall_layers`, else
    /// the plugin's defaults: motion boxes).
    #[default]
    Chosen,
    /// Every layer, debug drawings included.
    All,
}

impl WallDrawings {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "off" => Some(Self::Off),
            "chosen" => Some(Self::Chosen),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// What the desktop's video wall shows of a SMARTV opened large.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SmartvLarge {
    /// The cameras' own tiles, which the app moves.
    #[default]
    Tiles,
    /// The one picture the recorder makes of them.
    Video,
}

/// A value this version does not know is the default, never a config that
/// cannot be read.
fn known_or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// Frames per second the desktop wall paints, by what is on screen. Only the
/// desktop preview: the camera, recording and browser viewing are never
/// limited by these. Missing fields take the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviewFpsConfig {
    /// One camera fills the wall (single view).
    pub single: u32,
    /// Each tile of a page showing up to 16 cameras.
    pub wall: u32,
    /// Each tile of a page showing more than 16 cameras.
    pub dense: u32,
    /// Cameras on pages not shown, kept warm for an instant page change.
    pub hidden: u32,
}

/// Upper bounds of [`PreviewFpsConfig`] (the lower bound is 1).
pub const MAX_PREVIEW_FPS: u32 = 60;
pub const MAX_HIDDEN_PREVIEW_FPS: u32 = 30;

impl Default for PreviewFpsConfig {
    fn default() -> Self {
        Self {
            single: 25,
            wall: 15,
            dense: 4,
            hidden: 2,
        }
    }
}

impl PreviewFpsConfig {
    /// `self` with the fields `value` sets, each clamped to its range.
    pub fn updated(mut self, value: &serde_json::Value) -> Self {
        let field = |name: &str, current: u32, top: u32| {
            value[name]
                .as_u64()
                .map_or(current, |v| v.clamp(1, u64::from(top)) as u32)
        };
        self.single = field("single", self.single, MAX_PREVIEW_FPS);
        self.wall = field("wall", self.wall, MAX_PREVIEW_FPS);
        self.dense = field("dense", self.dense, MAX_PREVIEW_FPS);
        self.hidden = field("hidden", self.hidden, MAX_HIDDEN_PREVIEW_FPS);
        self
    }
}

pub const DEFAULT_STATUS_OPACITY: u8 = 50;

fn default_status_opacity() -> u8 {
    DEFAULT_STATUS_OPACITY
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugConfig {
    /// How much GStreamer's own log adds to the debug log, while
    /// `extended` is on (`logging`).
    pub gst_log: String,
    /// Extended debug logging: a detailed, size-capped debug log next to the
    /// service log, with GStreamer's messages, resource heartbeats and stall
    /// reports (`logging`, `debug_monitor`). Applied at once, no restart.
    #[serde(default)]
    pub extended: bool,
}

impl Default for DebugConfig {
    fn default() -> Self {
        Self {
            gst_log: "warn".into(),
            extended: false,
        }
    }
}

/// Video decoding settings. Applied when the backend starts: the decoder
/// choice changes GStreamer's process-wide registry, so a change restarts the
/// backend (`config.set`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    #[serde(default)]
    pub decoder: VideoDecoder,
}

impl VideoConfig {
    /// `current` with the fields of `changes` applied (a `config.set`
    /// `video` object), or why they cannot be. Nothing changes on error.
    pub fn changed(current: &Self, changes: &serde_json::Value) -> anyhow::Result<Self> {
        let mut next = *current;
        if let Some(value) = changes.get("decoder") {
            next.decoder = value
                .as_str()
                .and_then(VideoDecoder::from_id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "video decoder must be one of: {}",
                        VideoDecoder::ALL.map(VideoDecoder::id).join(", ")
                    )
                })?;
        }
        Ok(next)
    }
}

/// Which decoder family decodes video: `Auto` picks the best one found,
/// a hardware family is used whenever this computer has it (the others are
/// left out), `Software` decodes on the CPU only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoDecoder {
    #[default]
    Auto,
    Nvdec,
    D3d11,
    D3d12,
    Qsv,
    Vaapi,
    V4l2,
    Software,
}

impl VideoDecoder {
    pub const ALL: [Self; 8] = [
        Self::Auto,
        Self::Nvdec,
        Self::D3d11,
        Self::D3d12,
        Self::Qsv,
        Self::Vaapi,
        Self::V4l2,
        Self::Software,
    ];

    /// The value in the config file and over IPC.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nvdec => "nvdec",
            Self::D3d11 => "d3d11",
            Self::D3d12 => "d3d12",
            Self::Qsv => "qsv",
            Self::Vaapi => "vaapi",
            Self::V4l2 => "v4l2",
            Self::Software => "software",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|decoder| decoder.id() == id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingGlobalConfig {
    pub storage_path: String,
    pub segment_minutes: u32,
    pub pre_buffer_sec: u32,
    #[serde(default)]
    pub local_all_cameras: bool,
    /// Delete the oldest recordings once the recording drive is fuller than
    /// this percentage of its size. `0` turns it off.
    #[serde(default = "default_disk_threshold_percent")]
    pub disk_threshold_percent: u8,
    /// Each recording location's identity (expanded path → the id in its
    /// `.neurowatch-storage` marker, `crate::storage_guard`): recordings go
    /// there only while that marker is present, so an unmounted drive or
    /// share never fills the empty mount point on the local disk.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub storage_ids: std::collections::BTreeMap<String, String>,
    /// Move older recordings to a second location (`crate::recording::archive`).
    #[serde(default, skip_serializing_if = "ArchiveConfig::is_default")]
    pub archive: ArchiveConfig,
    /// Record here while a recording location cannot be used
    /// (`crate::recording::failover`); `None` (or empty): off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_path: Option<String>,
    /// More recording drives beside `storage_path`: cameras recording there
    /// are spread over all of them (`crate::recording::pool`). Empty: one
    /// drive, as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_storage_paths: Vec<String>,
    /// How many days of footage the user wants kept (whole recorder and per
    /// camera): only compared with the retention forecast
    /// (`crate::recording::retention_forecast`), never used by cleanup.
    /// Not written while unset.
    #[serde(default, skip_serializing_if = "RetentionTargetConfig::is_default")]
    pub retention_target: RetentionTargetConfig,
}

/// Retention targets in days: `days` for the whole recorder, `cameras` by
/// camera id. Unset (`None`, no entry): no target, no warning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionTargetConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<u32>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cameras: std::collections::BTreeMap<String, u32>,
}

/// Longest retention target, in days (ten years).
pub const MAX_RETENTION_TARGET_DAYS: u32 = 3650;
/// Most cameras with a target of their own.
const MAX_RETENTION_TARGET_CAMERAS: usize = 4096;

impl RetentionTargetConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The targets the forecast compares with.
    pub fn targets(&self) -> crate::recording::retention_forecast::model::Targets {
        crate::recording::retention_forecast::model::Targets {
            days: self.days,
            cameras: self.cameras.clone(),
        }
    }

    fn days_of(value: &serde_json::Value) -> anyhow::Result<Option<u32>> {
        match value {
            serde_json::Value::Null => Ok(None),
            value => value
                .as_u64()
                .filter(|days| (1..=u64::from(MAX_RETENTION_TARGET_DAYS)).contains(days))
                .map(|days| Some(days as u32))
                .ok_or_else(|| anyhow::anyhow!("a retention target is 1 to 3650 days, or none")),
        }
    }

    /// `current` with the fields of `changes` applied (a `config.set`
    /// `recording.retention_target` object), or why they cannot be. `days`:
    /// a number of days or `null` (none). `cameras`: the whole map of camera
    /// id to days; a `null` value leaves that camera without a target.
    /// Nothing changes on error.
    pub fn changed(current: &Self, changes: &serde_json::Value) -> anyhow::Result<Self> {
        let mut next = current.clone();
        if let Some(value) = changes.get("days") {
            next.days = Self::days_of(value)?;
        }
        if let Some(value) = changes.get("cameras") {
            let map = match value {
                serde_json::Value::Null => serde_json::Map::new(),
                serde_json::Value::Object(map) => map.clone(),
                _ => anyhow::bail!("camera retention targets are camera ids with days"),
            };
            if map.len() > MAX_RETENTION_TARGET_CAMERAS {
                anyhow::bail!("too many camera retention targets");
            }
            let mut cameras = std::collections::BTreeMap::new();
            for (id, days) in map {
                let id = id.trim().to_owned();
                if id.is_empty() || id.len() > 128 {
                    anyhow::bail!("a camera retention target needs a camera id");
                }
                if let Some(days) = Self::days_of(&days)? {
                    cameras.insert(id, days);
                }
            }
            next.cameras = cameras;
        }
        Ok(next)
    }
}

/// The archive tier: finished recordings older than `after_days` move from
/// the recording location to `path` (typically a NAS), where playback and
/// export still find them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub path: String,
    /// Recordings older than this many days are moved.
    #[serde(default = "default_archive_after_days")]
    pub after_days: u32,
    /// Most the archive keeps, in GB; the oldest archived recordings (those
    /// without events first) are deleted beyond it. `None`: no limit.
    #[serde(default)]
    pub quota_gb: Option<u32>,
    /// Local hours ("HH:MM") archiving may run in; `None`: any time. An end
    /// before the start runs overnight.
    #[serde(default)]
    pub hours: Option<ArchiveHours>,
    /// Copy speed limit in megabits per second; `None`: no limit.
    #[serde(default)]
    pub max_mbps: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveHours {
    pub start: String,
    pub end: String,
}

pub const DEFAULT_ARCHIVE_AFTER_DAYS: u32 = 7;
pub const MAX_ARCHIVE_AFTER_DAYS: u32 = 3650;

fn default_archive_after_days() -> u32 {
    DEFAULT_ARCHIVE_AFTER_DAYS
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: String::new(),
            after_days: DEFAULT_ARCHIVE_AFTER_DAYS,
            quota_gb: None,
            hours: None,
            max_mbps: None,
        }
    }
}

impl ArchiveConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Minutes after midnight of an "HH:MM" time.
    pub fn minute_of(time: &str) -> Option<u32> {
        let (hours, minutes) = time.split_once(':')?;
        let (hours, minutes) = (hours.parse::<u32>().ok()?, minutes.parse::<u32>().ok()?);
        (hours < 24 && minutes < 60 && time.len() == 5).then_some(hours * 60 + minutes)
    }

    /// `current` with the fields of `changes` applied (a `config.set`
    /// `recording.archive` object), or why they cannot be. Nothing changes on
    /// error.
    pub fn changed(current: &Self, changes: &serde_json::Value) -> anyhow::Result<Self> {
        let mut next = current.clone();
        if let Some(value) = changes.get("enabled") {
            next.enabled = value
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("archive 'enabled' is true or false"))?;
        }
        if let Some(value) = changes.get("path") {
            next.path = value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("archive 'path' is a folder"))?
                .trim()
                .to_owned();
        }
        if let Some(value) = changes.get("after_days") {
            next.after_days = value
                .as_u64()
                .filter(|days| (1..=u64::from(MAX_ARCHIVE_AFTER_DAYS)).contains(days))
                .ok_or_else(|| {
                    anyhow::anyhow!("recordings move to the archive after 1 to 3650 days")
                })? as u32;
        }
        if let Some(value) = changes.get("quota_gb") {
            next.quota_gb = match value {
                serde_json::Value::Null => None,
                value => Some(
                    value
                        .as_u64()
                        .filter(|gb| (1..=1_000_000).contains(gb))
                        .ok_or_else(|| {
                            anyhow::anyhow!("archive size limit is 1 to 1000000 GB, or none")
                        })? as u32,
                ),
            };
        }
        if let Some(value) = changes.get("max_mbps") {
            next.max_mbps = match value {
                serde_json::Value::Null => None,
                value => Some(
                    value
                        .as_u64()
                        .filter(|mbps| (1..=100_000).contains(mbps))
                        .ok_or_else(|| {
                            anyhow::anyhow!("archive speed limit is 1 to 100000 Mbit/s, or none")
                        })? as u32,
                ),
            };
        }
        if let Some(value) = changes.get("hours") {
            next.hours = match value {
                serde_json::Value::Null => None,
                value => {
                    let time = |field: &str| {
                        value[field]
                            .as_str()
                            .filter(|time| Self::minute_of(time).is_some())
                            .map(str::to_owned)
                            .ok_or_else(|| anyhow::anyhow!("archive hours are \"HH:MM\" times"))
                    };
                    Some(ArchiveHours {
                        start: time("start")?,
                        end: time("end")?,
                    })
                }
            };
        }
        if next.enabled && next.path.is_empty() {
            anyhow::bail!("choose a folder for the archive");
        }
        Ok(next)
    }

    /// Whether archiving may run at `minute` (local minutes after midnight).
    pub fn allows(&self, minute: u32) -> bool {
        let Some(hours) = &self.hours else {
            return true;
        };
        let (Some(start), Some(end)) = (Self::minute_of(&hours.start), Self::minute_of(&hours.end))
        else {
            return true;
        };
        match start.cmp(&end) {
            std::cmp::Ordering::Less => (start..end).contains(&minute),
            std::cmp::Ordering::Greater => minute >= start || minute < end,
            std::cmp::Ordering::Equal => true,
        }
    }
}

/// Recording drives are kept at most this full unless configured otherwise.
pub const DEFAULT_DISK_THRESHOLD_PERCENT: u8 = 90;
/// Highest disk threshold; `0` turns the threshold off.
pub const MAX_DISK_THRESHOLD_PERCENT: u8 = 99;

fn default_disk_threshold_percent() -> u8 {
    DEFAULT_DISK_THRESHOLD_PERCENT
}

/// `~/Videos/neurowatch`. Unit tests record (and mark recording locations)
/// under a temporary folder instead, never in the developer's home.
fn default_storage_root() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join("nw-test-recordings");
    }
    dirs::home_dir()
        .unwrap_or_default()
        .join("Videos")
        .join("neurowatch")
}

impl Default for RecordingGlobalConfig {
    fn default() -> Self {
        let path = default_storage_root().to_string_lossy().into_owned();
        Self {
            storage_path: path,
            segment_minutes: 1,
            pre_buffer_sec: 10,
            local_all_cameras: false,
            disk_threshold_percent: DEFAULT_DISK_THRESHOLD_PERCENT,
            storage_ids: std::collections::BTreeMap::new(),
            archive: ArchiveConfig::default(),
            failover_path: None,
            extra_storage_paths: Vec::new(),
            retention_target: RetentionTargetConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MotionGlobalConfig {
    pub default_sensitivity: u8,
    pub default_cooldown_sec: f32,
    pub default_min_duration_sec: f32,
}

impl Default for MotionGlobalConfig {
    fn default() -> Self {
        Self {
            default_sensitivity: 5,
            default_cooldown_sec: 10.0,
            default_min_duration_sec: 0.5,
        }
    }
}

/// Stored events (`crate::events`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsConfig {
    /// Finished events are deleted after this many days; `0` keeps them.
    #[serde(default = "default_event_retention_days")]
    pub retention_days: u32,
    /// TCP port cameras send their events to (push); `0`: never listen, ask
    /// the cameras for their events instead (pull).
    #[serde(default = "default_push_port")]
    pub push_port: u16,
    /// Event pictures have the event's box drawn on them (where the box is
    /// known for that very picture: plugin events). Off: the picture as the
    /// camera shows it, as before (`crate::events::picture`).
    #[serde(default)]
    pub draw_box: bool,
    /// Event pictures are cropped to the event's object, with a margin
    /// around it (where its box is known). Off: the whole picture.
    #[serde(default)]
    pub crop_to_object: bool,
}

pub const DEFAULT_PUSH_PORT: u16 = 7681;
/// Longest event history that can be kept (ten years); `0` keeps it all.
pub const MAX_EVENT_RETENTION_DAYS: u32 = 3650;

impl EventsConfig {
    /// `current` with the fields of `changes` applied (a `config.set`
    /// `events` object), or why they cannot be. Nothing changes on error.
    pub fn changed(current: &Self, changes: &serde_json::Value) -> anyhow::Result<Self> {
        let mut next = current.clone();
        if let Some(value) = changes.get("retention_days") {
            next.retention_days = value
                .as_u64()
                .filter(|days| *days <= u64::from(MAX_EVENT_RETENTION_DAYS))
                .ok_or_else(|| {
                    anyhow::anyhow!("event history must be kept 0 (forever) to 3650 days")
                })? as u32;
        }
        if let Some(value) = changes.get("push_port") {
            next.push_port = value
                .as_u64()
                .filter(|port| *port == 0 || (1024..=65535).contains(port))
                .ok_or_else(|| {
                    anyhow::anyhow!("camera event port must be 0 (off) or 1024 to 65535")
                })? as u16;
        }
        for (key, field) in [
            ("draw_box", &mut next.draw_box),
            ("crop_to_object", &mut next.crop_to_object),
        ] {
            if let Some(value) = changes.get(key) {
                *field = value
                    .as_bool()
                    .ok_or_else(|| anyhow::anyhow!("{key} must be true or false"))?;
            }
        }
        Ok(next)
    }
}

/// Exported clips in NeuroWatch's own exports folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportsConfig {
    /// Clips older than this many days are deleted; `0` (the default) keeps
    /// them. The folder was never cleaned, and they are the user's files: so
    /// only when asked, and only in that folder.
    #[serde(default)]
    pub keep_days: u32,
    /// The visible watermark on exports and snapshots, for every camera
    /// that does not choose for itself (`crate::export::watermark`). Off by
    /// default, and not written while it is as by default.
    #[serde(
        default,
        skip_serializing_if = "crate::export::watermark::WatermarkConfig::is_default"
    )]
    pub watermark: crate::export::watermark::WatermarkConfig,
}

impl ExportsConfig {
    /// `current` with the fields of `changes` applied (a `config.set`
    /// `exports` object), or why they cannot be.
    pub fn changed(current: &Self, changes: &serde_json::Value) -> anyhow::Result<Self> {
        let mut next = current.clone();
        if let Some(value) = changes.get("keep_days") {
            next.keep_days = value
                .as_u64()
                .filter(|days| *days <= u64::from(MAX_EVENT_RETENTION_DAYS))
                .ok_or_else(|| {
                    anyhow::anyhow!("exported clips must be kept 0 (forever) to 3650 days")
                })? as u32;
        }
        if let Some(value) = changes.get("watermark") {
            next.watermark =
                crate::export::watermark::WatermarkConfig::changed(&current.watermark, value)?;
        }
        Ok(next)
    }
}

/// Choices made on the recorder about the web portal. The portal reads them
/// and can never change them (`crate::cloud::remote_config`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPortalConfig {
    /// Owners and admins may add this computer's USB cameras from the web
    /// portal. Off by default: a USB camera may be a laptop's own webcam,
    /// and whoever got into a portal account could otherwise turn it on.
    #[serde(default)]
    pub add_usb_cameras: bool,
}

impl WebPortalConfig {
    /// `current` with the fields of `changes` applied (a `config.set`
    /// `web_portal` object), or why they cannot be.
    pub fn changed(current: &Self, changes: &serde_json::Value) -> anyhow::Result<Self> {
        let mut next = current.clone();
        if let Some(value) = changes.get("add_usb_cameras") {
            next.add_usb_cameras = value
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("add_usb_cameras must be true or false"))?;
        }
        Ok(next)
    }
}

fn is_default_web_portal(settings: &WebPortalConfig) -> bool {
    *settings == WebPortalConfig::default()
}

fn is_default_exports(exports: &ExportsConfig) -> bool {
    *exports == ExportsConfig::default()
}

fn is_default_accounts(accounts: &crate::accounts::AccountsConfig) -> bool {
    *accounts == crate::accounts::AccountsConfig::default()
}

/// Nothing worth writing: no channels or rules, and no snoozes or ignore
/// spots (which are kept even without rules).
fn is_default_alerts(alerts: &crate::alerts::AlertsConfig) -> bool {
    alerts.channels.is_empty()
        && alerts.rules.is_empty()
        && alerts.snoozes.is_empty()
        && alerts.ignore_spots.is_empty()
}

fn default_push_port() -> u16 {
    DEFAULT_PUSH_PORT
}

pub const DEFAULT_EVENT_RETENTION_DAYS: u32 = 30;

fn default_event_retention_days() -> u32 {
    DEFAULT_EVENT_RETENTION_DAYS
}

impl Default for EventsConfig {
    fn default() -> Self {
        Self {
            retention_days: DEFAULT_EVENT_RETENTION_DAYS,
            push_port: DEFAULT_PUSH_PORT,
            draw_box: false,
            crop_to_object: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MonitorsConfig {
    pub detached: Vec<DetachedMonitor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedMonitor {
    pub camera_id: String,
    pub monitor_index: u32,
}

/// Most extra windows and tiles a saved desktop layout may hold.
pub const MAX_DESKTOP_WINDOWS: usize = 16;
pub const MAX_WINDOW_TILES: usize = 1024;

/// The desktop UI's session: extra windows and what they show. Only the
/// desktop reads it; the main wall's layout lives in each camera's
/// `wall_position`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct DesktopConfig {
    #[serde(default)]
    pub windows: Vec<DesktopWindow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DesktopWindow {
    /// The number in its title ("Window 2").
    pub number: u32,
    pub rows: u32,
    pub cols: u32,
    /// Its cameras and where each sits in this window (page, cell, size).
    pub tiles: Vec<WindowTile>,
    /// Page shown (0-based).
    #[serde(default)]
    pub page: u32,
    #[serde(default = "default_true")]
    pub cycling: bool,
    #[serde(default)]
    pub geometry: Option<WindowGeometry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WindowTile {
    pub camera_id: String,
    pub page: u32,
    pub row: u32,
    pub col: u32,
    #[serde(default = "default_span")]
    pub row_span: u32,
    #[serde(default = "default_span")]
    pub col_span: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WindowGeometry {
    /// The screen's name (e.g. "DP-1"); empty when unknown.
    #[serde(default)]
    pub screen: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// "normal", "maximized" or "fullscreen".
    #[serde(default = "default_window_state")]
    pub state: String,
}

fn default_true() -> bool {
    true
}

fn default_span() -> u32 {
    1
}

fn default_window_state() -> String {
    "normal".into()
}

impl DesktopConfig {
    /// Parse a `desktop` value from `config.set`, refusing what no desktop
    /// would send: too many windows or tiles, empty grids, unknown states.
    pub fn from_value(value: &serde_json::Value) -> anyhow::Result<Self> {
        let desktop: Self =
            serde_json::from_value(value.clone()).context("invalid desktop layout")?;
        anyhow::ensure!(
            desktop.windows.len() <= MAX_DESKTOP_WINDOWS,
            "at most {MAX_DESKTOP_WINDOWS} windows can be saved"
        );
        for window in &desktop.windows {
            anyhow::ensure!(
                (1..=16).contains(&window.rows) && (1..=16).contains(&window.cols),
                "a window grid must be 1 to 16 rows and columns"
            );
            anyhow::ensure!(
                window.tiles.len() <= MAX_WINDOW_TILES,
                "a window can hold at most {MAX_WINDOW_TILES} tiles"
            );
            if let Some(geometry) = &window.geometry {
                anyhow::ensure!(
                    matches!(
                        geometry.state.as_str(),
                        "normal" | "maximized" | "fullscreen"
                    ),
                    "unknown window state"
                );
                anyhow::ensure!(geometry.screen.len() <= 128, "screen name too long");
            }
            for tile in &window.tiles {
                anyhow::ensure!(
                    !tile.camera_id.is_empty() && tile.camera_id.len() <= 128,
                    "invalid camera id in a saved window"
                );
            }
        }
        Ok(desktop)
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 4,
            runtime_mode: RuntimeMode::LocalStandalone,
            site_name: "My Site".into(),
            timezone: None,
            wall: WallConfig {
                rows: 3,
                cols: 3,
                auto_fit: true,
                page_interval_sec: 0,
            },
            cameras: Vec::new(),
            cameras_over_limit: Vec::new(),
            ui: UiConfig {
                theme: "dark".into(),
                fullscreen: true,
                fullscreen_status: true,
                fullscreen_status_opacity: DEFAULT_STATUS_OPACITY,
                preview_fps: PreviewFpsConfig::default(),
                wall_drawings: WallDrawings::default(),
                drawings_on_analysed: true,
                show_counts: false,
                show_tile_info: true,
                smartv_large: SmartvLarge::default(),
                tile_plugins: std::collections::BTreeMap::new(),
            },
            debug: DebugConfig::default(),
            video: VideoConfig::default(),
            recording: RecordingGlobalConfig::default(),
            motion: MotionGlobalConfig::default(),
            events: EventsConfig::default(),
            exports: ExportsConfig::default(),
            web_portal: WebPortalConfig::default(),
            audit: crate::audit::AuditConfig::default(),
            alerts: crate::alerts::AlertsConfig::default(),
            mqtt: crate::mqtt::MqttConfig::default(),
            restream: crate::restream::RestreamConfig::default(),
            accounts: crate::accounts::AccountsConfig::default(),
            monitors: MonitorsConfig::default(),
            desktop: DesktopConfig::default(),
            plugins: crate::plugin_host::PluginsConfig::default(),
            daily_proof: crate::recording::proof::DailyProofConfig::default(),
        }
    }
}

/// Why the last config read refused its stored time zone, kept for
/// [`take_refused_timezone`]: the config is read before logging starts.
static REFUSED_TIMEZONE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Why the stored time zone was refused, once (`None`: it was not).
pub fn take_refused_timezone() -> Option<String> {
    REFUSED_TIMEZONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn refuse_timezone(problem: String) {
    tracing::warn!(%problem, "The time zone in the config file is not valid; using the system time zone");
    *REFUSED_TIMEZONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(problem);
}

/// The stored time zone, kept only when it is a valid setting: anything else
/// (a hand-edited "+09:00", a POSIX rule, a number) is logged and read as no
/// setting, so the recorder still starts, on the system zone.
fn deserialize_timezone<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(name) => match crate::local_time::validate(&name) {
            Ok(name) => name,
            Err(error) => {
                refuse_timezone(error.to_string());
                None
            }
        },
        other => {
            refuse_timezone(format!("{other} is not a time zone name"));
            None
        }
    })
}

/// Write `bytes` to a new file only its owner can read (the config holds
/// camera addresses and obfuscated passwords). A leftover file or link at
/// `path` is removed first, never written through, and the mode does not
/// depend on the umask.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

impl AppConfig {
    /// The ids of every camera of this recorder, those held over an older
    /// free version's limit included: what a plugin binding may name (a binding on
    /// a held camera stays, inactive, until the camera runs).
    pub fn all_camera_ids(&self) -> Vec<&str> {
        self.cameras
            .iter()
            .chain(&self.cameras_over_limit)
            .map(|camera| camera.id.as_str())
            .collect()
    }

    /// Load from disk, or return default config if the file does not exist yet.
    pub fn load_or_default(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            tracing::info!(path = %path.display(), "Config not found — using defaults");
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("Cannot read config: {}", path.display()))?;
        let mut document: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("Invalid JSON in config: {}", path.display()))?;
        let motion_migrated = crate::plugin_host::legacy_motion::migrate_document(&mut document)
            .map_err(anyhow::Error::msg)?;
        let alerts_migrated = crate::alerts::config::migrate_document(&mut document);
        let mut config: Self = serde_json::from_value(document)
            .with_context(|| format!("Invalid JSON in config: {}", path.display()))?;
        // Fullscreen was previously persisted but ignored by the UI. Since it
        // could not represent a real user choice, enable the new working
        // fullscreen startup once during the v3 migration.
        let old_version = config.version;
        if old_version < 3 {
            config.ui.fullscreen = true;
        }
        for camera in config.cameras.iter().chain(&config.cameras_over_limit) {
            crate::recording::policy::validate_settings(&camera.recording).map_err(|message| {
                anyhow::anyhow!(
                    "Invalid recording policy for camera {}: {message}",
                    camera.id
                )
            })?;
            // Kept as they are (dropping one would show what it hides): the
            // masks are drawn clamped into the picture.
            if let Err(problem) = nw_core::privacy::validate_privacy_masks(&camera.privacy_masks) {
                tracing::warn!(camera_id = %camera.id, %problem, "Privacy masks in the config file are not valid; applied as far as they reach into the picture");
            }
            if old_version < 4
                && camera
                    .recording
                    .schedule
                    .as_deref()
                    .is_some_and(|schedule| !schedule.is_empty() && schedule != "always")
            {
                tracing::warn!(camera_id=%camera.id,"Legacy cron schedule was never enforced; preserved for reference, use weekly_rules");
            }
        }
        // Every configured camera keeps running, whatever the license says
        // (missing, damaged, for another machine, or a smaller tier): the
        // camera limit is checked only when a camera is added
        // (`crate::edition`). Cameras an older free version held back stay
        // held here; startup lets them run again while the limit leaves room.
        let plugins_changed = crate::plugin_host::legacy_motion::migrate(&mut config, path);
        if old_version < 4 || plugins_changed || motion_migrated || alerts_migrated {
            config.version = 4;
            if let Err(e) = config.save(path) {
                tracing::warn!(error = %e, "Failed to write migrated v4 config");
            } else {
                tracing::info!("Config migrated to v4");
            }
        }
        Ok(config)
    }

    /// Atomic write: write to .tmp then rename (crash-safe).
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Cannot create config directory: {}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(self).context("Failed to serialize config")?;
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        write_private(&tmp, text.as_bytes())
            .with_context(|| format!("Cannot write temp config: {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| {
            format!(
                "Cannot rename config: {} → {}",
                tmp.display(),
                path.display()
            )
        })?;
        tracing::debug!(path = %path.display(), "Config saved");
        Ok(())
    }
}

#[cfg(test)]
mod restream_config_tests {
    use super::*;

    #[test]
    fn a_config_without_restreaming_loads_the_defaults_and_does_not_write_them() {
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        assert!(
            old.get("restream").is_none(),
            "the default section is not written"
        );
        old.as_object_mut().unwrap().remove("restream");
        let config: AppConfig = serde_json::from_value(old).unwrap();
        assert!(config.restream.is_default());
        assert!(!config.restream.enabled);
        assert_eq!(config.restream.port, 8554);
        assert!(config.restream.streams.is_empty());
        assert_eq!(config.version, 4);
    }

    #[test]
    fn a_changed_restreaming_section_is_saved_and_read_back() {
        let mut config = AppConfig::default();
        config.restream.enabled = true;
        config.restream.port = 9554;
        config.restream.advertise_host = Some("nvr.local".into());
        config.restream.streams = vec![serde_json::json!({"id": "a", "future": [1]})];
        let path =
            std::env::temp_dir().join(format!("nw-restream-config-{}.json", uuid::Uuid::new_v4()));
        config.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let loaded = AppConfig::load_or_default(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(text.contains("\"restream\""), "{text}");
        assert_eq!(loaded.restream, config.restream);
        assert_eq!(loaded.version, 4, "no config version change");
    }

    /// Recording comes first: whatever is wrong with restreaming, the
    /// recorder starts with every camera.
    #[test]
    fn damaged_restreaming_settings_never_keep_the_cameras_from_loading() {
        use serde_json::json;
        let mut config = AppConfig::default();
        config.cameras = vec![
            nw_core::camera::CameraConfig::new("Front", "rtsp://192.0.2.1/main"),
            nw_core::camera::CameraConfig::new("Yard", "rtsp://192.0.2.2/main"),
        ];
        let good = serde_json::to_value(&config).unwrap();
        for damaged in [
            json!("nonsense"),
            json!(null),
            json!({"enabled": true, "port": "abc"}),
            json!({"enabled": true, "access": 7}),
            json!({"enabled": true, "streams": {"not": "a list"}}),
            json!({"enabled": true, "streams": [null, 5, {"kind": "smrt", "width": "abc"}]}),
        ] {
            let mut document = good.clone();
            document["restream"] = damaged.clone();
            let path = std::env::temp_dir()
                .join(format!("nw-restream-damaged-{}.json", uuid::Uuid::new_v4()));
            std::fs::write(&path, document.to_string()).unwrap();
            let loaded = AppConfig::load_or_default(&path);
            let _ = std::fs::remove_file(&path);
            let loaded = loaded.unwrap_or_else(|error| panic!("{damaged}: {error:#}"));
            assert_eq!(loaded.cameras, config.cameras, "{damaged}");
        }
    }
}

#[cfg(test)]
mod timezone_tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("nw-timezone-{name}-{}.json", uuid::Uuid::new_v4()))
    }

    #[test]
    fn the_time_zone_is_written_only_when_set_and_read_back() {
        let unset = serde_json::to_value(AppConfig::default()).unwrap();
        assert!(
            unset.get("timezone").is_none(),
            "an unset zone is not written"
        );
        let config = AppConfig {
            timezone: Some("Asia/Tokyo".into()),
            ..AppConfig::default()
        };
        let path = temp_path("round-trip");
        config.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let loaded = AppConfig::load_or_default(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(text.contains("\"timezone\": \"Asia/Tokyo\""), "{text}");
        assert_eq!(loaded.timezone.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(loaded.version, 4, "no config version change");
    }

    #[test]
    fn a_config_without_the_field_follows_the_system_zone() {
        let mut document = serde_json::to_value(AppConfig::default()).unwrap();
        document.as_object_mut().unwrap().remove("timezone");
        let config: AppConfig = serde_json::from_value(document.clone()).unwrap();
        assert_eq!(config.timezone, None);
        for empty in [serde_json::json!(null), serde_json::json!("")] {
            document["timezone"] = empty.clone();
            let config: AppConfig = serde_json::from_value(document.clone()).unwrap();
            assert_eq!(config.timezone, None, "{empty}");
        }
        document["timezone"] = serde_json::json!(" asia/tokyo ");
        let config: AppConfig = serde_json::from_value(document).unwrap();
        assert_eq!(config.timezone.as_deref(), Some("Asia/Tokyo"), "canonical");
    }

    /// A hand-edited value that is not a valid zone must not stop the
    /// recorder from starting: it is read as no setting, and said once the
    /// log is open.
    #[test]
    fn an_invalid_stored_time_zone_is_read_as_unset() {
        let _zone = crate::local_time::testing::change_blocking();
        let _ = take_refused_timezone();
        for bad in [
            serde_json::json!("+09:00"),
            serde_json::json!("EST5EDT"),
            serde_json::json!("Mars/Base"),
            serde_json::json!("   "),
            serde_json::json!("A".repeat(80)),
            serde_json::json!(540),
            serde_json::json!(["Asia/Tokyo"]),
        ] {
            let mut document = serde_json::to_value(AppConfig::default()).unwrap();
            document["site_name"] = serde_json::json!("Kept");
            document["timezone"] = bad.clone();
            let path = temp_path("invalid");
            std::fs::write(&path, document.to_string()).unwrap();
            let loaded = AppConfig::load_or_default(&path);
            let _ = std::fs::remove_file(&path);
            let loaded = loaded.unwrap_or_else(|error| panic!("{bad}: {error:#}"));
            assert_eq!(loaded.timezone, None, "{bad}");
            assert_eq!(loaded.site_name, "Kept", "{bad}: the rest is read");
            let problem = take_refused_timezone();
            assert!(problem.is_some(), "{bad}: the refusal is kept for the log");
            assert_eq!(take_refused_timezone(), None, "said once");
        }
    }
}

#[cfg(test)]
mod license_grandfathering_tests {
    use super::*;
    use crate::license::{testing, token, Status, LICENSE_FILE};

    fn cameras(count: usize) -> AppConfig {
        let mut config = AppConfig::default();
        for n in 0..count {
            let id = format!("cam-{n:02}");
            let mut camera = CameraConfig::new(&id, format!("rtsp://example.invalid/{n}"));
            camera.id = id;
            config.cameras.push(camera);
        }
        config
    }

    /// 20 cameras, over the Free tier's 16: loading the config and starting
    /// with a license file that is missing, damaged, signed by an unknown key
    /// or made for another machine keeps all 20 running and holds none back.
    #[test]
    fn twenty_cameras_keep_running_whatever_the_license_file_says() {
        let unsigned =
            token::testing::token(&token::testing::signing_key(9), &testing::machine(), 32);
        let other = crate::license::machine_id::from_os_identifier("other-machine").unwrap();
        let foreign = token::testing::token(&token::testing::signing_key(1), &other, 256);
        let cases = [
            ("missing", None),
            ("empty", Some(String::new())),
            ("corrupt", Some("\u{0}not a license at all".to_owned())),
            ("invalid-signature", Some(unsigned)),
            ("other-machine", Some(foreign)),
        ];
        for (case, file) in cases {
            let dir = testing::temp_dir(case);
            let path = dir.join("config.json");
            cameras(20).save(&path).unwrap();
            if let Some(text) = &file {
                std::fs::write(dir.join(LICENSE_FILE), text).unwrap();
            }

            let loaded = AppConfig::load_or_default(&path).unwrap();
            assert_eq!(loaded.cameras.len(), 20, "{case}: loading holds none back");
            assert!(loaded.cameras_over_limit.is_empty(), "{case}");

            let license = testing::state(&dir);
            let expected = if file.is_some() {
                Status::Invalid
            } else {
                Status::Free
            };
            assert_eq!(license.status(), expected, "{case}");
            assert_eq!(license.camera_limit(), crate::license::FREE_CAMERA_LIMIT);

            // What startup does once the license is read.
            let mut state = crate::app_state::AppState::new(
                loaded,
                path.clone(),
                crate::pipeline::hwaccel::HwAccelKind::Software,
            );
            assert_eq!(state.set_license(license), 0, "{case}");
            assert_eq!(state.config.cameras.len(), 20, "{case}: all keep running");
            assert!(state.config.cameras_over_limit.is_empty(), "{case}");
            let status = state.license.status_json(state.config.cameras.len());
            assert_eq!(status["grandfathered"], true, "{case}");

            state.save_config().unwrap();
            let again = AppConfig::load_or_default(&path).unwrap();
            assert_eq!(again.cameras.len(), 20, "{case}: saved as running");
            assert!(again.cameras_over_limit.is_empty(), "{case}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A valid license lets cameras an older free version held back run
    /// again, up to its tier; it never holds back a running one.
    #[test]
    fn a_license_lets_held_cameras_run_up_to_its_tier() {
        let dir = testing::temp_dir("held");
        let path = dir.join("config.json");
        let mut config = cameras(16);
        config.cameras_over_limit = cameras(20).cameras.split_off(16);
        for camera in &mut config.cameras_over_limit {
            camera.id = format!("held-{}", camera.id);
        }
        config.save(&path).unwrap();
        let mut license = testing::state(&dir);
        license.install(&testing::token(32)).unwrap();

        let loaded = AppConfig::load_or_default(&path).unwrap();
        assert_eq!(loaded.cameras.len(), 16);
        assert_eq!(loaded.cameras_over_limit.len(), 4);
        let mut state = crate::app_state::AppState::new(
            loaded,
            path.clone(),
            crate::pipeline::hwaccel::HwAccelKind::Software,
        );
        let promoted = crate::edition::promote_held(&mut state.config, license.camera_limit());
        state.license = license;
        assert_eq!(promoted.len(), 4);
        assert_eq!(state.config.cameras.len(), 20);
        assert!(state.config.cameras_over_limit.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
