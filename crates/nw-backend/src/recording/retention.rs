//! Periodic retention: camera quotas and the recording-drive threshold.
//!
//! Runs after each segment-index pass, so the oldest recordings are known.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use nw_core::camera::CameraId;
use tokio::sync::RwLock;

use crate::app_state::{expand_user_path, AppState};
use crate::recording::quota;
use crate::storage_drives;

#[cfg(test)]
mod tests;

/// A segment file modified this recently may still be being written and is
/// never deleted by a periodic pass.
const ACTIVE_SEGMENT_GRACE: Duration = Duration::from_secs(60);

/// Deletes old recordings; remembers which drives could not be brought under
/// the threshold so that is logged once, not every pass.
#[derive(Default)]
pub struct Retention {
    stuck: HashSet<PathBuf>,
    detector_silent: HashSet<CameraId>,
}

/// A camera that keeps only footage with events, whose detector reported
/// nothing for this long, is told to the user (`recording_warning`).
const DETECTOR_SILENT_MS: i64 = 24 * 3_600_000;

/// Whether anything that detects (the camera's own events, a plugin)
/// reported an event for `camera` since `since_ms`.
fn detector_reported(conn: &rusqlite::Connection, camera: &str, since_ms: i64) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE camera_id = ?1 AND ts >= ?2 \
         AND event_type IN ('motion','intrusion','line_crossing','tamper','digital_input',\
         'camera_event','object','person','vehicle','animal'))",
        rusqlite::params![camera, since_ms],
        |row| row.get::<_, bool>(0),
    )
    // An index that cannot be read is not a silent detector.
    .unwrap_or(true)
}

impl Retention {
    /// Locations over the threshold with nothing more to delete, after the
    /// last pass.
    /// Cameras that keep only footage with events and whose detector has
    /// reported nothing for a day.
    pub fn detector_silent(&self) -> &HashSet<CameraId> {
        &self.detector_silent
    }

    pub fn stuck(&self) -> &HashSet<PathBuf> {
        &self.stuck
    }

    pub async fn run_once(&mut self, state: &Arc<RwLock<AppState>>) {
        let event_days = state.read().await.config.events.retention_days;
        let (db, hub, threshold, roots, quotas, event_policies, offline, archive_quota) = {
            let st = state.read().await;
            // Nothing is cleaned up on a missing location: its files are not
            // gone, only out of reach (an unmounted share), and cleanup would
            // drop them from the index or measure the wrong disk.
            let ready = |root: &std::path::Path| st.storage.is_ready(root);
            // Every recording drive (`recording::pool`) is kept under the
            // threshold on its own.
            let pool = st.pool_roots();
            let mut roots = pool.clone();
            let mut quotas = Vec::new();
            let mut event_policies = Vec::new();
            // Recordings made while their location could not be used
            // (`recording::failover`) are cleaned up like the others.
            let failover = st.failover_root().filter(|root| ready(root));
            for cam in &st.config.cameras {
                let root = expand_user_path(
                    cam.recording
                        .local
                        .storage_path
                        .as_deref()
                        .unwrap_or(&st.config.recording.storage_path),
                );
                // A camera recording to the recording folder records on any
                // drive of the pool.
                let on_pool = crate::app_state::own_folder(cam).is_none();
                let own: Vec<PathBuf> = if on_pool {
                    pool.clone()
                } else {
                    vec![root.clone()]
                };
                let mut cleaned: Vec<PathBuf> = own
                    .iter()
                    .filter(|root| ready(root))
                    .cloned()
                    .chain(failover.clone())
                    .collect();
                cleaned.dedup();
                if cleaned.is_empty() {
                    continue;
                }
                event_policies.push((
                    cam.id.clone(),
                    cam.recording.clone(),
                    cleaned,
                    st.event_retention_since(&cam.id),
                ));
                if !own.iter().any(|root| ready(root)) {
                    continue;
                }
                if let Some(path) = cam.recording.local.storage_path.as_deref() {
                    let root = expand_user_path(path);
                    if !roots.contains(&root) {
                        roots.push(root);
                    }
                }
                if let Some(gb) = cam.recording.local.quota_gb.filter(|gb| *gb > 0) {
                    quotas.push((cam.id.clone(), i64::from(gb) * 1024 * 1024 * 1024));
                }
            }
            // The archive: its own size limit, and its drive's threshold.
            let archive = &st.config.recording.archive;
            let archive_quota = (archive.enabled && !archive.path.trim().is_empty())
                .then(|| {
                    let root = expand_user_path(&archive.path);
                    if !roots.contains(&root) {
                        roots.push(root);
                    }
                    archive
                        .quota_gb
                        .map(|gb| i64::from(gb) * 1024 * 1024 * 1024)
                })
                .flatten();
            if let Some(root) = failover {
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
            roots.retain(|root| ready(root));
            (
                Arc::clone(&st.db),
                Arc::clone(&st.events),
                st.config.recording.disk_threshold_percent,
                roots,
                quotas,
                event_policies,
                st.storage.missing_roots(),
                archive_quota,
            )
        };

        let passes = tokio::task::spawn_blocking(move || {
            let active_after = SystemTime::now() - ACTIVE_SEGMENT_GRACE;
            let now_ms = (time::OffsetDateTime::now_utc().unix_timestamp_nanos()/1_000_000) as i64;
            hub.flush();
            // Footage with an event outlives the rest only while the event is kept.
            let marks_since = quota::event_marks_since(event_days, now_ms);
            let mut silent = HashSet::new();
            for (camera, settings, cleaned, since) in event_policies {
                // Only footage with events is kept, and the detector has said
                // nothing for a day: everything this camera records is being
                // deleted, which nobody was told.
                if since.is_some_and(|since| now_ms.saturating_sub(since) >= DETECTOR_SILENT_MS)
                    && db.lock().ok().is_some_and(|conn| {
                        !detector_reported(&conn, &camera, now_ms - DETECTOR_SILENT_MS)
                    })
                {
                    silent.insert(camera.clone());
                }
                let marked = crate::recording::event_retention::refresh(
                    &db,&camera,since,settings.event_pre_sec,settings.event_post_sec,now_ms,
                );
                if !marked || since.is_none() { continue; }
                // Five-minute delivery/index grace plus pre-roll. This mode
                // saves space, not writes; retained files stay whole segments.
                let keep_ms = i64::from(settings.non_event_keep_hours)*3_600_000
                    + i64::from(settings.event_pre_sec)*1000 + 300_000;
                for root in &cleaned {
                    match crate::recording::event_retention::prune_unmarked(&db,&camera,root,now_ms.saturating_sub(keep_ms),active_after) {
                        Ok(deleted) if deleted>0 => tracing::info!(camera_id=%camera,deleted,"Unmarked event-policy recordings trimmed"),
                        Err(error) => tracing::warn!(camera_id=%camera,%error,"Event retention skipped"),
                        _ => {}
                    }
                }
            }
            for (cam_id, quota_bytes) in &quotas {
                quota::enforce(
                    &db,
                    cam_id,
                    *quota_bytes,
                    Some(active_after),
                    &offline,
                    marks_since,
                );
            }
            if let Some(quota_bytes) = archive_quota {
                quota::enforce_archive(&db, quota_bytes, &offline, marks_since);
            }
            let passes = roots
                .into_iter()
                .map(|root| {
                    let pass = quota::enforce_disk_threshold(
                        &db,
                        &root,
                        threshold,
                        active_after,
                        &offline,
                        marks_since,
                        |path| storage_drives::space(&path.to_string_lossy()),
                    );
                    (root, pass)
                })
                .collect::<Vec<_>>();
            (passes, silent)
        })
        .await;
        let Ok((passes, silent)) = passes else { return };
        self.detector_silent = silent;

        for (root, pass) in passes {
            let Some(pass) = pass else {
                self.stuck.remove(&root);
                continue;
            };
            let used_percent = pass.used_bytes.saturating_mul(100) / pass.total_bytes.max(1);
            if pass.cleanup.deleted > 0 {
                tracing::info!(
                    storage = %root.display(),
                    used_percent,
                    threshold_percent = threshold,
                    deleted = pass.cleanup.deleted,
                    freed_bytes = pass.cleanup.freed_bytes,
                    "Oldest recordings deleted (disk threshold)"
                );
            }
            if pass.cleanup.satisfied {
                self.stuck.remove(&root);
            } else if self.stuck.insert(root.clone()) {
                tracing::warn!(
                    storage = %root.display(),
                    used_percent,
                    threshold_percent = threshold,
                    "Recording drive is over the disk threshold and no more old recordings can be deleted"
                );
            }
        }
    }
}
