//! Day folders left empty once their recordings were deleted.
//!
//! Every camera gets a folder a day (`<location>/<camera>/<YYYY-MM-DD>`);
//! cleanup deletes the files in them. The folders stayed (2026-12-15: over 200
//! of 230 on a PC with five cameras), a year of 256 cameras leaves 93 000, and
//! the recording index looks into each of them every hour.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::app_state::{expand_user_path, AppState};

/// A folder of the last days is left alone: a recording run may be about to
/// write into it, whatever the time zone.
const LEFT_ALONE_DAYS: i64 = 2;

/// The recording locations that can be used now, the archive and the folder
/// recordings fall back to included.
fn locations(state: &AppState) -> Vec<PathBuf> {
    let recording = &state.config.recording;
    // Every recording drive (`recording::pool`).
    let mut roots = state.pool_roots();
    roots.extend(
        state
            .config
            .cameras
            .iter()
            .filter_map(|camera| camera.recording.local.storage_path.as_deref())
            .map(expand_user_path),
    );
    if !recording.archive.path.trim().is_empty() {
        roots.push(expand_user_path(&recording.archive.path));
    }
    roots.extend(state.failover_root());
    let mut seen = HashSet::new();
    roots.retain(|root| state.storage.is_ready(root) && seen.insert(root.clone()));
    roots
}

/// Remove them in every location, those of cameras removed since included.
pub async fn remove_empty(state: &std::sync::Arc<tokio::sync::RwLock<AppState>>) {
    let (roots, cameras) = {
        let state = state.read().await;
        let cameras: HashSet<String> = state
            .config
            .cameras
            .iter()
            .map(|camera| camera.id.clone())
            .collect();
        (locations(&state), cameras)
    };
    let before = (time::OffsetDateTime::now_utc() - time::Duration::days(LEFT_ALONE_DAYS))
        .date()
        .to_string();
    let removed = tokio::task::spawn_blocking(move || {
        roots
            .iter()
            .map(|root| remove_empty_in(root, &cameras, &before))
            .sum::<usize>()
    })
    .await
    .unwrap_or(0);
    if removed > 0 {
        tracing::info!(removed, "Empty recording day folders removed");
    }
}

/// Remove the empty day folders before `before` (`YYYY-MM-DD`) of the camera
/// folders in `root`: `cameras`, and folders named as NeuroWatch names a
/// camera. Nothing else in the location is NeuroWatch's to remove.
fn remove_empty_in(root: &Path, cameras: &HashSet<String>, before: &str) -> usize {
    let mut removed = 0;
    for camera in folders(root) {
        let ours = camera
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| cameras.contains(name) || is_generated_id(name));
        if !ours {
            continue;
        }
        for day in folders(&camera) {
            let old = day
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| crate::pipeline::builder::is_date_stamp(name) && name < before);
            // Only an empty folder can be removed like this: the system
            // refuses one that holds anything, also if it came just now.
            if old && std::fs::remove_dir(&day).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// The folders in `dir`; never a link to one.
fn folders(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default()
}

fn is_generated_id(name: &str) -> bool {
    name.len() == 36 && uuid::Uuid::parse_str(name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_old_empty_day_folders_of_cameras_are_removed() {
        let root = std::env::temp_dir().join(format!("nw-days-{}", uuid::Uuid::new_v4()));
        let gone_camera = uuid::Uuid::new_v4().to_string();
        let path = |parts: &str| root.join(parts);
        let removed = [
            "cam-1/2026-10-01".to_owned(),
            format!("{gone_camera}/2026-10-02"),
        ];
        let kept = [
            "cam-1/2026-10-03".to_owned(), // holds a recording
            "cam-1/2026-12-13".to_owned(), // recent
            "cam-1/2026-12-15".to_owned(),
            "cam-1/notes".to_owned(),
            "holidays/2026-10-01".to_owned(), // the user's own
        ];
        for folder in removed.iter().chain(&kept) {
            std::fs::create_dir_all(path(folder)).unwrap();
        }
        std::fs::write(path("cam-1/2026-10-03/cam-1_1_0_00000.mkv"), b"x").unwrap();
        let cameras = HashSet::from(["cam-1".to_owned()]);
        assert_eq!(remove_empty_in(&root, &cameras, "2026-12-13"), 2);
        for folder in &removed {
            assert!(!path(folder).exists(), "{folder}");
        }
        for folder in &kept {
            assert!(path(folder).is_dir(), "{folder}");
        }
        assert!(path(&gone_camera).is_dir(), "the camera's own folder stays");
        assert_eq!(remove_empty_in(&root, &cameras, "2026-12-13"), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
