//! Alert clips use the same indexed recordings and export service as playback.

use std::{sync::Arc, time::Duration};

use nw_core::event::{EventRecord, EventSource};
use tokio::{sync::RwLock, time::Instant};

use super::Alert;
use crate::{app_state::AppState, export, playback::handler::PlaybackHandler};

/// Wait for up to a minute for the event to finish. Long events still alert.
const EVENT_WAIT: Duration = Duration::from_secs(60);
/// Keep automatic exports short even with very large recording padding settings.
const MAX_CLIP_MS: i64 = 120_000;
const POLL: Duration = Duration::from_secs(1);
const MAX_RECORDING_WAIT: Duration = Duration::from_secs(300);
const EXPORT_WAIT: Duration = Duration::from_secs(60);

pub(super) fn eligible(event: &EventRecord) -> bool {
    event.camera_id.is_some() && event.source != EventSource::System
}

fn padded_range(event: &EventRecord, pre: u32, post: u32) -> Option<(i64, i64)> {
    let start = event.start_ms.saturating_sub(i64::from(pre) * 1000).max(0);
    let end = event
        .end_ms?
        .max(event.start_ms.saturating_add(1000))
        .saturating_add(i64::from(post) * 1000);
    (end > start && end.saturating_sub(start) <= MAX_CLIP_MS).then_some((start, end))
}

async fn stored_event(state: &Arc<RwLock<AppState>>, id: i64) -> Option<EventRecord> {
    let (hub, db) = {
        let st = state.read().await;
        (Arc::clone(&st.events), Arc::clone(&st.db))
    };
    if let Some(event) = hub.open_event(id) {
        return Some(event);
    }
    hub.flush_async().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let conn = db.lock().ok()?;
        crate::events::store::get(&conn, id).ok()?
    })
    .await
    .ok()?
}

async fn wait_for_end(state: &Arc<RwLock<AppState>>, event: &EventRecord) -> Option<EventRecord> {
    tokio::time::timeout(EVENT_WAIT, async {
        let mut current = event.clone();
        loop {
            if current.end_ms.is_some() {
                return Some(current);
            }
            tokio::time::sleep(POLL).await;
            current = stored_event(state, event.id).await?;
        }
    })
    .await
    .ok()?
}

/// Wait on the wall clock as well as the recording index. An open segment's
/// estimated end can be in the future even when no video has arrived yet.
async fn wait_for_padding(end_ms: i64) {
    while super::now_ms() < end_ms {
        tokio::time::sleep(POLL).await;
    }
}

pub(super) async fn make(state: &Arc<RwLock<AppState>>, alert: &Alert) -> Option<String> {
    let camera_id = alert.event.camera_id.as_ref()?;
    let (pre, post, recording_wait) = {
        let st = state.read().await;
        let camera = st.config.cameras.iter().find(|c| &c.id == camera_id)?;
        (
            camera.recording.event_pre_sec,
            camera.recording.event_post_sec,
            (Duration::from_secs(u64::from(st.config.recording.segment_minutes) * 60 + 30))
                .min(MAX_RECORDING_WAIT),
        )
    };
    let event = wait_for_end(state, &alert.event).await?;
    let (start_ms, end_ms) = padded_range(&event, pre, post)?;
    // Bound the wait even if the system clock changes.
    tokio::time::timeout(
        Duration::from_millis(MAX_CLIP_MS as u64),
        wait_for_padding(end_ms),
    )
    .await
    .ok()?;
    let playback = PlaybackHandler::new(Arc::clone(state));
    let deadline = Instant::now() + recording_wait;
    let segments = loop {
        let segments = tokio::time::timeout_at(
            deadline,
            playback.completed_segments_between(camera_id, start_ms, end_ms),
        )
        .await
        .ok()?
        .ok()?;
        // Wait for the segment covering the requested end to finish writing.
        if segments
            .iter()
            .any(|s| s.start_ts < end_ms && s.end_ts >= end_ms)
        {
            break segments;
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    let (exports, request) = {
        let st = state.read().await;
        let camera = st.config.cameras.iter().find(|c| &c.id == camera_id)?;
        (
            Arc::clone(&st.exports),
            export::ExportRequest {
                camera_id: camera_id.clone(),
                camera_name: camera.name.clone(),
                start_ms,
                end_ms,
                output: None,
                overwrite: false,
                sign_as: None,
                watermark: export::watermark::for_camera(
                    &st.config,
                    camera_id,
                    "Alert",
                    super::now_ms(),
                    export::watermark::Made::Export,
                ),
            },
        )
    };
    let service = Arc::clone(&exports);
    let started = tokio::task::spawn_blocking(move || service.start(&request, segments))
        .await
        .ok()?
        .ok()?;
    let deadline = Instant::now() + EXPORT_WAIT;
    loop {
        let status = exports.status(&started.job_id)?;
        match status.state {
            // Frames end just before the requested timestamp. Allow a second
            // for the last frame's timestamp, but reject a truncated export.
            "done" if status.last_ms.is_some_and(|last| last >= end_ms - 1000) => {
                return Some(status.path)
            }
            "done" => {
                let _ = tokio::fs::remove_file(&status.path).await;
                if let Some(path) = status.analytics_path {
                    let _ = tokio::fs::remove_file(path).await;
                }
                return None;
            }
            "running" => {}
            _ => return None,
        }
        if Instant::now() >= deadline {
            exports.cancel(&started.job_id);
            return None;
        }
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_core::event::EventKind;

    #[test]
    fn padding_uses_the_event_end_and_refuses_ongoing_or_long_events() {
        let mut event = super::super::tests::event(EventKind::Motion, Some("cam"));
        event.start_ms = 20_000;
        assert_eq!(padded_range(&event, 10, 15), None);
        event.end_ms = Some(25_000);
        assert_eq!(padded_range(&event, 10, 15), Some((10_000, 40_000)));
        assert_eq!(padded_range(&event, 10, 150), None);
        event.end_ms = Some(event.start_ms);
        assert_eq!(padded_range(&event, 0, 0), Some((20_000, 21_000)));
    }

    #[tokio::test]
    async fn an_open_event_is_followed_until_its_actual_end() {
        let state = Arc::new(RwLock::new(AppState::with_database(
            crate::config::AppConfig::default(),
            std::env::temp_dir().join(format!("alert-{}.json", uuid::Uuid::new_v4())),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let hub = Arc::clone(&state.read().await.events);
        let event = hub.start(crate::events::NewEvent::new(
            Some("camera".into()),
            EventKind::Motion,
            EventSource::Builtin,
        ));
        let waiting = wait_for_end(&state, &event);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut waiting)
                .await
                .is_err()
        );
        let ended = hub.end(event.id).unwrap();
        let current = waiting.await.unwrap();
        assert_eq!(current.end_ms, ended.end_ms);
        assert_eq!(
            padded_range(&current, 10, 15).unwrap().1,
            ended.end_ms.unwrap().max(ended.start_ms + 1000) + 15_000
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_ongoing_event_stops_waiting_at_the_deadline() {
        let state = Arc::new(RwLock::new(AppState::with_database(
            crate::config::AppConfig::default(),
            std::env::temp_dir().join(format!("alert-{}.json", uuid::Uuid::new_v4())),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let hub = Arc::clone(&state.read().await.events);
        let event = hub.start(crate::events::NewEvent::new(
            Some("camera".into()),
            EventKind::Motion,
            EventSource::Builtin,
        ));
        let start = Instant::now();
        assert!(wait_for_end(&state, &event).await.is_none());
        assert!((EVENT_WAIT..=EVENT_WAIT + POLL).contains(&start.elapsed()));
    }

    #[tokio::test]
    async fn unfinished_recordings_are_excluded_from_clip_export() {
        let state = Arc::new(RwLock::new(AppState::with_database(
            crate::config::AppConfig::default(),
            std::env::temp_dir().join(format!("alert-{}.json", uuid::Uuid::new_v4())),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let db = Arc::clone(&state.read().await.db);
        {
            let conn = db.lock().unwrap();
            conn.execute_batch(
                "INSERT INTO segments (camera_id, start_ts, end_ts, path, timing_exact)
                 VALUES ('camera', 1000, 2000, 'finished.mkv', 1),
                        ('camera', 2000, 3000, 'pending.mkv', 0),
                        ('camera', 3000, NULL, 'open.mkv', 0);",
            )
            .unwrap();
        }
        let playback = PlaybackHandler::new(state);
        let segments = playback
            .completed_segments_between("camera", 1000, 4000)
            .await
            .unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].path, "finished.mkv");
        assert_eq!(segments[0].end_ts, 2000);
    }

    #[tokio::test]
    async fn padding_waits_until_after_the_event() {
        let end = super::super::now_ms() + 500;
        let waiting = wait_for_padding(end);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut waiting)
                .await
                .is_err()
        );
        waiting.await;
        assert!(super::super::now_ms() >= end);
    }
}
