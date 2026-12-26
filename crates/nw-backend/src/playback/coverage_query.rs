//! What `playback.get_coverage` reads from the recording index: a camera's
//! segments over a range and the events that can explain gaps in them. Two
//! bounded, read-only, indexed queries; nothing is written.
//!
//! The events query has its own camera filter: events about the whole
//! recorder (a missing drive, a failing index, the recorder starting) have
//! no camera, and a gap on any camera may be theirs.

use nw_core::event::EventKind;
use rusqlite::Connection;

use crate::recording::coverage::{CauseEvent, Span, STARTUP_SLACK_MS};

/// Most segments read; more mark the coverage incomplete.
pub(crate) const MAX_SEGMENTS: usize = 200_000;
/// Most events read; more mark the coverage incomplete.
pub(crate) const MAX_EVENTS: usize = 5_000;

/// The same rows `playback.get_timeline` returns (`idx_segments_cam_ts`).
const SEGMENTS_SQL: &str = "\
SELECT start_ts, end_ts \
FROM segments \
WHERE camera_id = ?1 \
  AND (end_ts >= ?2 OR end_ts IS NULL) \
  AND start_ts <= ?3 \
  AND local_deleted = 0 \
ORDER BY start_ts ASC \
LIMIT ?4";

/// The start of the camera's oldest kept recording.
pub(crate) fn oldest_kept(conn: &Connection, camera_id: &str) -> Result<Option<i64>, String> {
    conn.query_row(
        "SELECT MIN(start_ts) FROM segments WHERE camera_id = ?1 AND local_deleted = 0",
        [camera_id],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

/// Events of the kinds that explain gaps, for this camera or the whole
/// recorder, overlapping the range (an open one runs to now). A start just
/// after the range still explains a gap at its end (`idx_events_ts`).
const EVENTS_SQL: &str = "\
SELECT event_type, camera_id, ts, end_ts, detail \
FROM events \
WHERE event_type IN ('camera_offline', 'storage_missing', 'recording_failed', \
                     'index_failed', 'backend_started') \
  AND (camera_id = ?1 OR camera_id IS NULL) \
  AND ts <= ?3 \
  AND COALESCE(end_ts, ?4) >= ?2 \
ORDER BY ts ASC \
LIMIT ?5";

/// A camera's segments and the events that may explain its gaps over
/// `[start_ms, end_ms]`, and whether everything was read (`false` when a
/// limit was reached).
pub(crate) fn load(
    conn: &Connection,
    camera_id: &str,
    start_ms: i64,
    end_ms: i64,
    now_ms: i64,
) -> Result<(Vec<Span>, Vec<CauseEvent>, bool), String> {
    let limit = |max: usize| i64::try_from(max.saturating_add(1)).unwrap_or(i64::MAX);

    let mut segments_stmt = conn.prepare(SEGMENTS_SQL).map_err(|e| e.to_string())?;
    let mut segments: Vec<Span> = segments_stmt
        .query_map(
            rusqlite::params![camera_id, start_ms, end_ms, limit(MAX_SEGMENTS)],
            |row| {
                Ok(Span {
                    start_ms: row.get(0)?,
                    end_ms: row.get(1)?,
                })
            },
        )
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    let mut complete = segments.len() <= MAX_SEGMENTS;
    segments.truncate(MAX_SEGMENTS);

    let mut events_stmt = conn.prepare(EVENTS_SQL).map_err(|e| e.to_string())?;
    let mut events: Vec<CauseEvent> = events_stmt
        .query_map(
            rusqlite::params![
                camera_id,
                start_ms,
                end_ms.saturating_add(STARTUP_SLACK_MS),
                now_ms,
                limit(MAX_EVENTS)
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .filter_map(|(kind, camera_id, start_ms, end_ms, detail)| {
            Some(CauseEvent {
                kind: EventKind::parse(&kind)?,
                camera_id,
                start_ms,
                end_ms,
                detail,
            })
        })
        .collect();
    complete &= events.len() <= MAX_EVENTS;
    events.truncate(MAX_EVENTS);

    Ok((segments, events, complete))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::schema::apply_migrations(&conn).unwrap();
        conn
    }

    fn segment(conn: &Connection, camera: &str, start: i64, end: Option<i64>, deleted: bool) {
        conn.execute(
            "INSERT INTO segments (camera_id, start_ts, end_ts, path, local_deleted) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                camera,
                start,
                end,
                format!("/rec/{camera}-{start}.mkv"),
                deleted
            ],
        )
        .unwrap();
    }

    fn event(conn: &Connection, kind: &str, camera: Option<&str>, ts: i64, end: Option<i64>) {
        conn.execute(
            "INSERT INTO events (ts, end_ts, camera_id, event_type, source, detail) \
             VALUES (?1, ?2, ?3, ?4, 'system', 'x')",
            rusqlite::params![ts, end, camera, kind],
        )
        .unwrap();
    }

    #[test]
    fn reads_the_cameras_segments_and_the_events_that_explain_gaps() {
        let conn = conn();
        segment(&conn, "cam-1", 1_000, Some(2_000), false);
        segment(&conn, "cam-1", 3_000, None, false);
        segment(&conn, "cam-1", 2_500, Some(2_600), true);
        segment(&conn, "cam-2", 1_000, Some(2_000), false);
        event(&conn, "camera_offline", Some("cam-1"), 2_000, Some(3_000));
        event(&conn, "camera_offline", Some("cam-2"), 2_000, Some(3_000));
        event(&conn, "storage_missing", None, 2_100, None);
        let late = 10_000 + STARTUP_SLACK_MS;
        event(&conn, "backend_started", None, late, Some(late));
        event(&conn, "backend_started", None, late + 1, Some(late + 1));
        event(&conn, "motion", Some("cam-1"), 2_000, Some(2_100));
        event(&conn, "index_failed", None, 0, Some(500));

        let (segments, events, complete) = load(&conn, "cam-1", 1_000, 10_000, 20_000).unwrap();
        assert!(complete);
        assert_eq!(
            segments,
            vec![
                Span {
                    start_ms: 1_000,
                    end_ms: Some(2_000)
                },
                Span {
                    start_ms: 3_000,
                    end_ms: None
                },
            ]
        );
        let kinds: Vec<_> = events
            .iter()
            .map(|e| (e.kind, e.camera_id.clone(), e.start_ms))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (EventKind::CameraOffline, Some("cam-1".to_owned()), 2_000),
                (EventKind::StorageMissing, None, 2_100),
                (EventKind::BackendStarted, None, 10_000 + STARTUP_SLACK_MS),
            ]
        );
    }

    #[test]
    fn an_unknown_camera_reads_nothing() {
        let conn = conn();
        segment(&conn, "cam-1", 1_000, Some(2_000), false);
        let (segments, events, complete) = load(&conn, "nope", 0, 10_000, 10_000).unwrap();
        assert!(segments.is_empty() && events.is_empty() && complete);
    }
}
