//! The last firmware version seen for each camera, and its last change.
//!
//! Kept in a small JSON file in the recorder's state folder, so a change made
//! while the recorder was stopped is still noticed. The file is written (a
//! temporary file renamed over it) only when a version is first seen or
//! changes; a missing, oversized or unreadable file counts as empty.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

use nw_core::camera_security::FirmwareInfo;
use serde::{Deserialize, Serialize};

/// Larger files are not read (a corrupt or foreign file).
const LIMIT: u64 = 1024 * 1024;
/// Longer version strings are cut (cameras report at most 64 characters).
const MAX_VERSION: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Entry {
    current: String,
    previous: Option<String>,
    changed_at_ms: Option<i64>,
    seen_at_ms: i64,
}

/// What [`FirmwareLog::observe`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Observed {
    /// Nothing usable reported.
    Nothing,
    /// The first version seen for this camera.
    First,
    Same,
    Changed {
        previous: String,
    },
}

impl Observed {
    /// Whether the file needs writing.
    pub(crate) fn is_news(&self) -> bool {
        matches!(self, Self::First | Self::Changed { .. })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FirmwareLog {
    #[serde(default)]
    cameras: HashMap<String, Entry>,
}

impl FirmwareLog {
    /// The log saved at `path`; empty when there is none or it is unreadable.
    pub(crate) fn load(path: &Path) -> Self {
        let Ok(file) = std::fs::File::open(path) else {
            return Self::default();
        };
        let mut text = Vec::new();
        if file.take(LIMIT + 1).read_to_end(&mut text).is_err() || text.len() as u64 > LIMIT {
            return Self::default();
        }
        serde_json::from_slice(&text).unwrap_or_default()
    }

    /// Save to `path` through a temporary file beside it.
    pub(crate) fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut temporary_name = path
            .file_name()
            .ok_or_else(|| std::io::Error::other("the firmware log needs a file name"))?
            .to_owned();
        temporary_name.push(".tmp");
        let temporary = path.with_file_name(temporary_name);
        let written = std::fs::File::create(&temporary).and_then(|mut file| {
            file.write_all(&text)?;
            file.sync_all()
        });
        if let Err(error) = written.and_then(|()| std::fs::rename(&temporary, path)) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        Ok(())
    }

    /// Record that `camera_id` reports `version` now.
    pub(crate) fn observe(&mut self, camera_id: &str, version: &str, now_ms: i64) -> Observed {
        let version: String = version
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_VERSION)
            .collect();
        if version.is_empty() {
            return Observed::Nothing;
        }
        match self.cameras.get_mut(camera_id) {
            None => {
                self.cameras.insert(
                    camera_id.to_owned(),
                    Entry {
                        current: version,
                        previous: None,
                        changed_at_ms: None,
                        seen_at_ms: now_ms,
                    },
                );
                Observed::First
            }
            Some(entry) if entry.current == version => {
                entry.seen_at_ms = now_ms;
                Observed::Same
            }
            Some(entry) => {
                let previous = std::mem::replace(&mut entry.current, version);
                entry.previous = Some(previous.clone());
                entry.changed_at_ms = Some(now_ms);
                entry.seen_at_ms = now_ms;
                Observed::Changed { previous }
            }
        }
    }

    /// What is known about the camera's firmware.
    pub(crate) fn info(&self, camera_id: &str) -> FirmwareInfo {
        self.cameras
            .get(camera_id)
            .map(|entry| FirmwareInfo {
                current: Some(entry.current.clone()),
                previous: entry.previous.clone(),
                changed_at_ms: entry.changed_at_ms,
                seen_at_ms: Some(entry.seen_at_ms),
            })
            .unwrap_or_default()
    }

    /// Take in what `newer` saw since this log was written (a version seen
    /// before the saved log was loaded), as if each was observed again.
    pub(crate) fn absorb(&mut self, newer: &FirmwareLog) {
        for (id, entry) in &newer.cameras {
            if let Some(previous) = &entry.previous {
                self.observe(
                    id,
                    previous,
                    entry.changed_at_ms.unwrap_or(entry.seen_at_ms),
                );
            }
            self.observe(id, &entry.current, entry.seen_at_ms);
        }
    }

    /// Forget cameras `keep` does not accept; true if any was forgotten.
    pub(crate) fn retain(&mut self, keep: impl Fn(&str) -> bool) -> bool {
        let before = self.cameras.len();
        self.cameras.retain(|id, _| keep(id));
        self.cameras.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_recorded_then_its_change_with_the_previous_one() {
        let mut log = FirmwareLog::default();
        assert_eq!(log.info("cam"), FirmwareInfo::default());
        assert_eq!(log.observe("cam", "  ", 1), Observed::Nothing);
        assert_eq!(log.observe("cam", "V5.5", 10), Observed::First);
        assert_eq!(log.observe("cam", "V5.5", 20), Observed::Same);
        let info = log.info("cam");
        assert_eq!(info.current.as_deref(), Some("V5.5"));
        assert_eq!(info.previous, None);
        assert_eq!(info.seen_at_ms, Some(20));
        assert_eq!(
            log.observe("cam", "V5.7", 30),
            Observed::Changed {
                previous: "V5.5".into()
            }
        );
        let info = log.info("cam");
        assert_eq!(info.current.as_deref(), Some("V5.7"));
        assert_eq!(info.previous.as_deref(), Some("V5.5"));
        assert_eq!(info.changed_at_ms, Some(30));
        // The same new version again keeps the change on record.
        assert_eq!(log.observe("cam", "V5.7", 40), Observed::Same);
        assert_eq!(log.info("cam").changed_at_ms, Some(30));
        assert!(Observed::First.is_news() && !Observed::Same.is_news());
    }

    #[test]
    fn versions_seen_before_the_saved_log_loads_are_compared_with_it() {
        let mut saved = FirmwareLog::default();
        saved.observe("cam", "1.0", 1);
        saved.observe("kept", "3.0", 1);
        let mut seen = FirmwareLog::default();
        seen.observe("cam", "2.0", 5);
        seen.observe("new", "7", 5);
        saved.absorb(&seen);
        let info = saved.info("cam");
        assert_eq!(info.current.as_deref(), Some("2.0"));
        assert_eq!(info.previous.as_deref(), Some("1.0"));
        assert_eq!(info.changed_at_ms, Some(5));
        assert_eq!(saved.info("kept").current.as_deref(), Some("3.0"));
        assert_eq!(saved.info("new").current.as_deref(), Some("7"));
    }

    #[test]
    fn versions_are_bounded_and_control_characters_dropped() {
        let mut log = FirmwareLog::default();
        log.observe("cam", &format!("V1\u{7}{}", "x".repeat(200)), 1);
        let current = log.info("cam").current.unwrap();
        assert_eq!(current.chars().count(), MAX_VERSION);
        assert!(current.starts_with("V1x"));
    }

    #[test]
    fn the_log_survives_a_restart_and_forgets_removed_cameras() {
        let dir = std::env::temp_dir().join(format!("nw-fw-{}", uuid::Uuid::new_v4()));
        let path = dir.join("camera-firmware.json");
        let mut log = FirmwareLog::default();
        log.observe("a", "1.0", 1);
        log.observe("a", "2.0", 2);
        log.observe("b", "9", 3);
        log.save(&path).unwrap();
        assert!(!dir.join("camera-firmware.json.tmp").exists());
        let mut loaded = FirmwareLog::load(&path);
        assert_eq!(loaded, log);
        assert!(loaded.retain(|id| id == "a"));
        assert!(!loaded.retain(|id| id == "a"));
        assert_eq!(loaded.info("b"), FirmwareInfo::default());
        assert_eq!(loaded.info("a").previous.as_deref(), Some("1.0"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_corrupt_file_is_an_empty_log() {
        let dir = std::env::temp_dir().join(format!("nw-fw-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("camera-firmware.json");
        assert_eq!(FirmwareLog::load(&path), FirmwareLog::default());
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(FirmwareLog::load(&path), FirmwareLog::default());
        std::fs::write(&path, vec![b' '; (LIMIT + 10) as usize]).unwrap();
        assert_eq!(FirmwareLog::load(&path), FirmwareLog::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
