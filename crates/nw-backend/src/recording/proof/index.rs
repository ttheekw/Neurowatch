//! What the proof reads from the recording index (`segments`, `events`):
//! reads only, one camera at a time.
//!
//! When the index is a file, the reads use their own read-only connection
//! to it ([`open_reader`]): SQLite's write-ahead log lets them run beside the
//! recorder's writes without waiting for them or holding them up. An index
//! in memory (tests) is read through the shared connection, locked for one
//! camera's few indexed queries at a time.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::coverage::Span;

/// How long a read waits for the database to be readable.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
/// The longest a segment runs; a recording that started this long before
/// the period cannot reach into it (keeps the range scan on the index).
const LONGEST_SEGMENT_MS: i64 = 24 * 60 * 60 * 1000;
/// A segment untouched this long is finished (`segment_tracker`).
const SETTLED_MS: i64 = 60_000;
/// How far back a camera's latest recording is looked for.
const LATEST_WITHIN_MS: i64 = 48 * 60 * 60 * 1000;

/// Problem events about storage, as stored (`EventKind::as_str`). Not
/// `recording_warning`: a trial's end or a camera's stream is no drive error.
pub const STORAGE_PROBLEM_KINDS: [&str; 5] = [
    "recording_failed",
    "storage_missing",
    "disk_low",
    "archive_failed",
    "index_failed",
];

/// A camera's latest finished recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestSegment {
    pub path: String,
    pub start_ts: i64,
    pub end_ts: i64,
    pub size_bytes: Option<u64>,
}

/// One camera's part of the index.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CameraRows {
    /// Start and end of each recording (not deleted) reaching into the period.
    pub recordings: Vec<Span>,
    /// The start of its oldest row, deleted files included: since when the
    /// index knows the camera.
    pub oldest_kept: Option<i64>,
    /// The start of its oldest recording whose file is kept.
    pub oldest_footage: Option<i64>,
    pub latest: Option<LatestSegment>,
}

/// A read-only connection to the same database file as `shared`, or `None`
/// (an in-memory database, or one that cannot be opened read-only).
pub fn open_reader(shared: &Mutex<Connection>) -> Option<Connection> {
    let path = {
        let conn = shared.lock().ok()?;
        conn.path().filter(|path| !path.is_empty())?.to_owned()
    };
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.busy_timeout(BUSY_TIMEOUT).ok()?;
    conn.execute_batch("PRAGMA query_only = ON;").ok()?;
    Some(conn)
}

/// Where the reads go: their own connection, or the shared one.
pub enum Reader {
    Own(Connection),
    Shared(Arc<Mutex<Connection>>),
}

impl Reader {
    pub fn of(shared: &Arc<Mutex<Connection>>) -> Self {
        match open_reader(shared) {
            Some(conn) => Self::Own(conn),
            None => Self::Shared(Arc::clone(shared)),
        }
    }

    /// Run `read` on the connection (the shared one locked only meanwhile).
    pub fn with<T>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        match self {
            Self::Own(conn) => read(conn).map_err(|e| e.to_string()),
            Self::Shared(shared) => {
                let conn = shared
                    .lock()
                    .map_err(|_| "the recording index is not available".to_owned())?;
                read(&conn).map_err(|e| e.to_string())
            }
        }
    }
}

/// One camera's rows for `period`; with `latest`, also its newest finished
/// recording as of `now_ms`.
pub fn camera_rows(
    conn: &Connection,
    camera_id: &str,
    period: Span,
    latest: bool,
    now_ms: i64,
) -> rusqlite::Result<CameraRows> {
    let mut statement = conn.prepare_cached(
        "SELECT start_ts, COALESCE(end_ts, start_ts) FROM segments \
         WHERE camera_id = ?1 AND local_deleted = 0 \
           AND start_ts > ?2 AND start_ts < ?3 AND COALESCE(end_ts, start_ts) > ?4",
    )?;
    let recordings = statement
        .query_map(
            rusqlite::params![
                camera_id,
                period.0.saturating_sub(LONGEST_SEGMENT_MS),
                period.1,
                period.0
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<Span>>>()?;
    let oldest_kept: Option<i64> = conn.query_row(
        "SELECT MIN(start_ts) FROM segments WHERE camera_id = ?1",
        [camera_id],
        |row| row.get(0),
    )?;
    let oldest_footage: Option<i64> = conn.query_row(
        "SELECT MIN(start_ts) FROM segments WHERE camera_id = ?1 AND local_deleted = 0",
        [camera_id],
        |row| row.get(0),
    )?;
    let latest = if latest {
        latest_segment(conn, camera_id, now_ms)?
    } else {
        None
    };
    Ok(CameraRows {
        recordings,
        oldest_kept,
        oldest_footage,
        latest,
    })
}

/// The camera's newest finished recording (its timing read from the file
/// first, else any settled one), within [`LATEST_WITHIN_MS`].
fn latest_segment(
    conn: &Connection,
    camera_id: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<LatestSegment>> {
    const COLUMNS: &str = "SELECT path, start_ts, COALESCE(end_ts, start_ts), size_bytes \
        FROM segments WHERE camera_id = ?1 AND local_deleted = 0 AND start_ts >= ?2";
    let since = now_ms.saturating_sub(LATEST_WITHIN_MS);
    let map = |row: &rusqlite::Row<'_>| {
        Ok(LatestSegment {
            path: row.get(0)?,
            start_ts: row.get(1)?,
            end_ts: row.get(2)?,
            size_bytes: row
                .get::<_, Option<i64>>(3)?
                .and_then(|size| u64::try_from(size).ok()),
        })
    };
    let finished = conn
        .prepare_cached(&format!(
            "{COLUMNS} AND timing_exact = 1 ORDER BY start_ts DESC LIMIT 1"
        ))?
        .query_row(rusqlite::params![camera_id, since], map)
        .optional()?;
    if finished.is_some() {
        return Ok(finished);
    }
    conn.prepare_cached(&format!(
        "{COLUMNS} AND end_ts IS NOT NULL AND end_ts <= ?3 ORDER BY start_ts DESC LIMIT 1"
    ))?
    .query_row(
        rusqlite::params![camera_id, since, now_ms.saturating_sub(SETTLED_MS)],
        map,
    )
    .optional()
}

/// Storage and recording problem events that started since `since_ms`.
pub fn storage_problems(conn: &Connection, since_ms: i64) -> rusqlite::Result<u64> {
    let kinds = STORAGE_PROBLEM_KINDS
        .iter()
        .map(|kind| format!("'{kind}'"))
        .collect::<Vec<_>>()
        .join(",");
    let count: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM events WHERE ts >= ?1 AND event_type IN ({kinds})"),
        [since_ms],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(count).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(conn: &Connection, camera: &str, start: i64, end: Option<i64>, deleted: bool) {
        conn.execute(
            "INSERT INTO segments (camera_id, start_ts, end_ts, path, size_bytes, local_deleted, \
             timing_exact) VALUES (?1, ?2, ?3, ?4, 100, ?5, ?6)",
            rusqlite::params![
                camera,
                start,
                end,
                format!("/rec/{camera}/{start}.mkv"),
                i64::from(deleted),
                i64::from(end.is_some())
            ],
        )
        .unwrap();
    }

    #[test]
    fn deleted_recordings_and_other_cameras_are_left_out() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        let period = (1_000_000, 2_000_000);
        insert(&conn, "cam", 900_000, Some(1_100_000), false); // reaches into it
        insert(&conn, "cam", 1_200_000, Some(1_300_000), true); // file deleted
        insert(&conn, "cam", 1_400_000, None, false); // still being written
        insert(&conn, "cam", 2_000_000, Some(2_100_000), false); // after it
        insert(&conn, "cam", 100_000, Some(200_000), true); // oldest row, deleted
        insert(&conn, "other", 1_500_000, Some(1_600_000), false);
        let mut rows = camera_rows(&conn, "cam", period, true, 2_500_000).unwrap();
        rows.recordings.sort_unstable();
        // The one still being written has no length yet.
        assert_eq!(
            rows.recordings,
            vec![(900_000, 1_100_000), (1_400_000, 1_400_000)]
        );
        assert_eq!(rows.oldest_kept, Some(100_000));
        assert_eq!(rows.oldest_footage, Some(900_000));
        let latest = rows.latest.unwrap();
        assert_eq!((latest.start_ts, latest.end_ts), (2_000_000, 2_100_000));
        assert_eq!(latest.path, "/rec/cam/2000000.mkv");
        assert_eq!(latest.size_bytes, Some(100));
        let none = camera_rows(&conn, "nobody", period, true, 2_500_000).unwrap();
        assert_eq!(none, CameraRows::default());
    }

    #[test]
    fn the_latest_recording_prefers_finished_files() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        let now = 10_000_000;
        // Newest row is settled but its timing was not read from the file.
        conn.execute(
            "INSERT INTO segments (camera_id, start_ts, end_ts, path, timing_exact) \
             VALUES ('cam', 9000000, 9060000, '/a.mkv', 2)",
            [],
        )
        .unwrap();
        assert_eq!(
            latest_segment(&conn, "cam", now).unwrap().unwrap().path,
            "/a.mkv"
        );
        insert(&conn, "cam", 8_000_000, Some(8_060_000), false);
        assert_eq!(
            latest_segment(&conn, "cam", now).unwrap().unwrap().start_ts,
            8_000_000,
            "a file whose timing was read wins"
        );
        // Too old.
        assert!(latest_segment(&conn, "cam", now + 3 * LATEST_WITHIN_MS)
            .unwrap()
            .is_none());
    }

    #[test]
    fn storage_problems_of_the_last_day_are_counted() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        for (ts, kind) in [
            (5_000, "disk_low"),
            (6_000, "recording_failed"),
            (7_000, "motion"),
            (1_000, "storage_missing"),
        ] {
            conn.execute(
                "INSERT INTO events (ts, camera_id, event_type) VALUES (?1, NULL, ?2)",
                rusqlite::params![ts, kind],
            )
            .unwrap();
        }
        assert_eq!(storage_problems(&conn, 2_000).unwrap(), 2);
        assert_eq!(storage_problems(&conn, 0).unwrap(), 3);
    }

    #[test]
    fn a_database_file_is_read_on_its_own_read_only_connection() {
        let dir = std::env::temp_dir().join(format!("nw-proof-index-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        crate::db::schema::apply_migrations(&conn).unwrap();
        insert(&conn, "cam", 10, Some(20), false);
        let shared = Arc::new(Mutex::new(conn));
        let reader = Reader::of(&shared);
        assert!(matches!(reader, Reader::Own(_)));
        // The shared connection stays free while the reader reads.
        let held = shared.lock().unwrap();
        let rows = reader
            .with(|conn| camera_rows(conn, "cam", (0, 100), false, 1_000))
            .unwrap();
        drop(held);
        assert_eq!(rows.recordings, vec![(10, 20)]);
        // It cannot write.
        assert!(reader
            .with(|conn| conn.execute("DELETE FROM segments", []))
            .is_err());
        drop(reader);
        drop(shared);
        let _ = std::fs::remove_dir_all(&dir);
        // In memory: the shared connection.
        let memory = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
        assert!(matches!(Reader::of(&memory), Reader::Shared(_)));
    }
}
