//! Since when each camera's recording settings are what they are now.
//!
//! Yesterday is checked against today's settings: a camera whose recording
//! was turned on this morning would otherwise "have no footage" for a day it
//! was not meant to record. The daily task notes the settings every minute
//! ([`SettingsLog::note`]); a check then starts at the change. Kept in a
//! small file beside the settings, so a restart does not forget it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::runner::CameraInput;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Noted {
    /// What decides when the camera records, as text.
    settings: String,
    /// Since when (ms); 0: since before they were first noted.
    since_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsLog {
    cameras: BTreeMap<String, Noted>,
}

/// `config.json` → `config.recording-settings.json`.
pub fn path(config_path: &Path) -> PathBuf {
    config_path.with_extension("recording-settings.json")
}

fn settings_of(camera: &CameraInput) -> String {
    if !camera.recording_on {
        return "off".into();
    }
    serde_json::to_string(&(camera.mode, &camera.rules)).unwrap_or_default()
}

impl SettingsLog {
    /// What was kept; empty when there is nothing readable.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_string(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("tmp");
        crate::config::write_private(&tmp, text.as_bytes())?;
        std::fs::rename(&tmp, path)
    }

    /// Compare with the settings now; true when something is new to keep.
    pub fn note(&mut self, cameras: &[CameraInput], now_ms: i64) -> bool {
        let before = self.cameras.len();
        self.cameras
            .retain(|id, _| cameras.iter().any(|camera| &camera.id == id));
        let mut changed = self.cameras.len() != before;
        for camera in cameras {
            let settings = settings_of(camera);
            let since_ms = match self.cameras.get(&camera.id) {
                Some(noted) if noted.settings == settings => continue,
                Some(_) => now_ms,
                None => 0,
            };
            self.cameras
                .insert(camera.id.clone(), Noted { settings, since_ms });
            changed = true;
        }
        changed
    }

    /// Since when `camera`'s settings are what they are; a change not noted
    /// yet is as recent as `now_ms`.
    pub fn since(&self, camera: &CameraInput, now_ms: i64) -> i64 {
        match self.cameras.get(&camera.id) {
            Some(noted) if noted.settings == settings_of(camera) => noted.since_ms,
            Some(_) => now_ms,
            None => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use nw_core::camera::RecordingMode;

    use super::*;

    fn camera(recording_on: bool) -> CameraInput {
        CameraInput {
            id: "cam".into(),
            name: "Gate".into(),
            recording_on,
            mode: RecordingMode::Continuous,
            rules: Vec::new(),
            onvif: None,
        }
    }

    #[test]
    fn a_change_is_dated_and_survives_a_restart() {
        let mut log = SettingsLog::default();
        assert!(log.note(&[camera(false)], 1_000));
        assert_eq!(
            log.since(&camera(false), 9_000),
            0,
            "always so, as far as known"
        );
        assert_eq!(log.since(&camera(true), 9_000), 9_000, "changed just now");
        assert!(log.note(&[camera(true)], 5_000));
        assert!(!log.note(&[camera(true)], 6_000), "nothing new to write");
        let dir = std::env::temp_dir().join(format!("nw-settings-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = path(&dir.join("config.json"));
        log.save(&path).unwrap();
        let kept = SettingsLog::load(&path);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(kept, log);
        assert_eq!(kept.since(&camera(true), 9_000), 5_000);
        assert!(log.note(&[], 7_000), "a removed camera is forgotten");
    }
}
