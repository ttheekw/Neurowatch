//! Segment tracker — scans a camera's recording directory and inserts/updates
//! rows in the `segments` SQLite table.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};

use nw_core::camera::CameraId;
use rusqlite::Connection;

const MATROSKA_EBML_HEADER: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];

fn is_matroska_segment(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0_u8; 4];
    file.read_exact(&mut header).is_ok() && header == MATROSKA_EBML_HEADER
}

/// `(run_epoch_ms, run_sequence, fragment)` of a splitmux filename,
/// `{camera_id}_{run_epoch_ms}_{run_sequence}_{fragment}.mkv`; None for older
/// names.
fn splitmux_parts(filename: &str, camera_id: &str) -> Option<(i64, u64, i64)> {
    let encoded = filename
        .strip_prefix(&format!("{camera_id}_"))
        .and_then(|name| name.strip_suffix(".mkv"))?;
    let mut parts = encoded.rsplitn(3, '_');
    let fragment = parts.next()?.parse::<i64>().ok()?;
    // The middle component is a process-local sequence used to avoid filename
    // collisions. Validate it so legacy names are not mistaken for this format.
    let sequence = parts.next()?.parse::<u64>().ok()?;
    let run_epoch_ms = parts.next()?.parse::<i64>().ok()?;
    (run_epoch_ms > 0 && fragment >= 0).then_some((run_epoch_ms, sequence, fragment))
}

/// Derive the start time from the splitmux filename when possible.
///
/// New recordings use `{camera_id}_{run_epoch_ms}_{run_sequence}_{fragment}.mkv`.
/// Using the run epoch keeps short fragments (for example, a pipeline that was
/// restarted after three seconds) from being presented as a full 60-second
/// recording on the playback timeline. Older filenames retain the duration
/// based fallback.
fn segment_start_ts(filename: &str, camera_id: &str, end_ts: i64, segment_duration_ms: i64) -> i64 {
    let fallback = if segment_duration_ms > 0 {
        end_ts.saturating_sub(segment_duration_ms)
    } else {
        end_ts
    };
    if segment_duration_ms <= 0 {
        return fallback;
    }
    let Some((run_epoch_ms, _sequence, fragment)) = splitmux_parts(filename, camera_id) else {
        return fallback;
    };
    let nominal_start = run_epoch_ms.saturating_add(fragment.saturating_mul(segment_duration_ms));
    if nominal_start >= end_ts {
        return fallback;
    }
    nominal_start
}

/// The end of a finished fragment: where the next fragment of the same run
/// starts. splitmuxsink switches files without dropping anything, so a run's
/// fragments are back to back; the file's modification time is not a
/// reliable end (Windows recorded it seconds early, which showed a gap at
/// every minute on the playback timeline). None for the run's last fragment
/// (still being written, or the run stopped), which keeps its own end.
fn run_continues_at(
    filename: &str,
    camera_id: &str,
    segment_duration_ms: i64,
    present: &HashSet<(i64, u64, i64)>,
) -> Option<i64> {
    if segment_duration_ms <= 0 {
        return None;
    }
    let (run_epoch_ms, sequence, fragment) = splitmux_parts(filename, camera_id)?;
    let next = fragment.checked_add(1)?;
    present
        .contains(&(run_epoch_ms, sequence, next))
        .then(|| run_epoch_ms.saturating_add(next.saturating_mul(segment_duration_ms)))
}

/// How much of a hole between a finished fragment's indexed end and the next
/// fragment of its run is joined ([`join_run_fragments`]), in frame
/// intervals of the fragment's last pictures: the hole a camera without
/// frame timing leaves is one interval, and two (one picture lost) or more
/// is a dropout that stays on the timeline. 3/2 keeps the timestamps'
/// millisecond rounding and small jitter within it.
const RUN_JOIN_FRAMES_NUM: i64 = 3;
const RUN_JOIN_FRAMES_DEN: i64 = 2;

/// The join for a fragment whose frame interval cannot be read
/// (`mkv_timing::frame_interval_at_end` found no pictures: an unreadable
/// or unusual file). 1.5 intervals of 15 fps: one frame at 15 fps and above
/// is joined; at lower rates such a file may keep a one-frame line, as
/// before the join existed, rather than hide a dropout.
const UNKNOWN_RATE_JOIN_MS: i64 = 100;

/// The most any hole is joined, whatever the frame interval: a camera whose
/// last pictures are more than about 3.3 s apart (a still scene on a
/// variable frame rate) is bridged up to this, and a longer hole shows.
const MAX_RUN_JOIN_MS: i64 = 5_000;

/// The longest hole after a fragment of `interval_ms` frames still joined.
fn run_join_ms(interval_ms: Option<i64>) -> i64 {
    interval_ms
        .filter(|interval| *interval > 0)
        .map_or(UNKNOWN_RATE_JOIN_MS, |interval| {
            interval.saturating_mul(RUN_JOIN_FRAMES_NUM) / RUN_JOIN_FRAMES_DEN
        })
        .min(MAX_RUN_JOIN_MS)
}

/// Frame intervals already read, by path: a finished file does not change,
/// and a fragment left with a real gap is looked at on every scan.
static FRAME_INTERVALS: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);
/// Past this many remembered files the memory starts over.
const FRAME_INTERVALS_KEPT: usize = 4_096;
/// The most files one folder scan reads a frame interval from (a few small
/// reads each), so the first scan after an update, which finds every
/// boundary of older recordings one frame short, holds the index for a short time;
/// the scans that follow do the rest.
const FRAME_INTERVAL_READS_PER_SCAN: usize = 120;

/// The frame interval at the end of the finished file at `path` (ms):
/// `Some(None)` when it cannot be read, `None` when `reads_left` is spent.
fn frame_interval_of(path: &str, reads_left: &mut usize) -> Option<Option<i64>> {
    let known = FRAME_INTERVALS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(|cache| cache.get(path).copied());
    if known.is_some() {
        return Some(known);
    }
    *reads_left = reads_left.checked_sub(1)?;
    let interval = super::mkv_timing::frame_interval_at_end(Path::new(path));
    // A file that could not be read is tried again on a later scan.
    if let Some(interval) = interval {
        let mut cache = FRAME_INTERVALS.lock().unwrap_or_else(|p| p.into_inner());
        let cache = cache.get_or_insert_with(HashMap::new);
        if cache.len() >= FRAME_INTERVALS_KEPT {
            cache.clear();
        }
        cache.insert(path.to_owned(), interval);
    }
    Some(interval)
}

/// `timing_exact` values (see the v6 migration).
const TIMING_PENDING: i64 = 0;
const TIMING_FROM_FILE: i64 = 1;
const TIMING_SETTLED: i64 = 2;
/// A segment untouched this long is no longer being written.
const SETTLE_MS: i64 = 60_000;

/// `(start_ts, end_ts, timing_exact)` of a segment file.
///
/// A recording run's segments carry one timeline (`mkv_timing`): the run's
/// start (in the filename) plus the segment's first timestamp is exactly
/// where it starts, and plus its length where it ends, so a run's segments
/// meet without gaps or overlaps and the timeline does not drift. A segment
/// still being written ends at its modification time until it is finished.
/// Files without that timing (older names, unreadable files) keep the
/// estimate from the name and modification time.
fn segment_times(
    path: &Path,
    fname: &str,
    cam_id: &str,
    modified_ms: i64,
    segment_duration_ms: i64,
    present: &HashSet<(i64, u64, i64)>,
) -> (i64, i64, i64) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(modified_ms);
    let settled = now_ms.saturating_sub(modified_ms) >= SETTLE_MS;
    if let (Some((run_epoch_ms, _, _)), Some(timing)) =
        (splitmux_parts(fname, cam_id), super::mkv_timing::read(path))
    {
        let start = run_epoch_ms.saturating_add(timing.start_ms);
        return match timing.duration_ms {
            Some(duration) => (start, start.saturating_add(duration), TIMING_FROM_FILE),
            None => (start, modified_ms.max(start), TIMING_PENDING),
        };
    }
    let start = segment_start_ts(fname, cam_id, modified_ms, segment_duration_ms);
    let end = match run_continues_at(fname, cam_id, segment_duration_ms, present) {
        Some(next_start) if next_start > start => next_start,
        _ => modified_ms,
    };
    (
        start,
        end,
        if settled {
            TIMING_SETTLED
        } else {
            TIMING_PENDING
        },
    )
}

/// Why the recording index could not be written at the last scan that
/// tried, or `None` once a scan wrote it again.
pub fn index_failure() -> Option<String> {
    INDEX_FAILURE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

static INDEX_FAILURE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn note_index_write(written: bool, error: Option<&str>) {
    let mut failure = INDEX_FAILURE.lock().unwrap_or_else(|p| p.into_inner());
    *failure = (!written).then(|| error.unwrap_or("the index could not be written").to_owned());
}

/// A run fragment's row as this scan left it.
struct Indexed {
    path: String,
    start_ts: i64,
    end_ts: Option<i64>,
    exact: i64,
}

/// End each finished fragment where the next fragment of its run starts,
/// when its indexed end falls short of that by about one frame at most
/// ([`run_join_ms`] of the frame interval of its last pictures).
///
/// `splitmuxsink` loses nothing between a run's files, but the `Duration`
/// the muxer writes ends at the last picture's start when pictures carry no
/// duration (a camera whose video has no frame timing): read as the end, it
/// left one frame interval between every two files (40 ms at 25 fps), drawn
/// as a gap at each segment boundary on the playback timeline. Rows indexed
/// that way earlier are corrected on their folder's next scan. A larger hole
/// stays: pictures were lost there. The frame interval is read from the file
/// only when there is a hole to judge, once per file and process, and for at
/// most [`FRAME_INTERVAL_READS_PER_SCAN`] files a scan. The next
/// fragment is looked for in this folder, then in the index (a run that
/// crosses midnight writes the next day's files into the next folder).
fn join_run_fragments(
    conn: &Connection,
    cam_id: &str,
    fragments: &HashMap<(i64, u64, i64), Indexed>,
) {
    let mut reads_left = FRAME_INTERVAL_READS_PER_SCAN;
    for (&(run, sequence, fragment), indexed) in fragments {
        let Some(end_ts) = indexed.end_ts else {
            continue;
        };
        if indexed.exact == TIMING_PENDING {
            continue;
        }
        let Some(next) = fragment.checked_add(1).map(|next| (run, sequence, next)) else {
            continue;
        };
        let next_start = match fragments.get(&next) {
            Some(next) => Some(next.start_ts),
            None => indexed_start_of(conn, cam_id, next, end_ts),
        };
        let Some(next_start) = next_start else {
            continue;
        };
        let hole = next_start - end_ts;
        if hole <= 0 || hole > MAX_RUN_JOIN_MS {
            continue;
        }
        // Over the budget: left for a later scan.
        let Some(interval) = frame_interval_of(&indexed.path, &mut reads_left) else {
            continue;
        };
        if hole <= run_join_ms(interval) {
            let _ = conn.execute(
                "UPDATE segments SET end_ts = ?1 WHERE path = ?2 AND end_ts < ?1",
                rusqlite::params![next_start, &indexed.path],
            );
        }
    }
}

/// Where the indexed fragment `wanted` of `cam_id` starts, if it starts
/// within [`MAX_RUN_JOIN_MS`] after `after_ts`.
fn indexed_start_of(
    conn: &Connection,
    cam_id: &str,
    wanted: (i64, u64, i64),
    after_ts: i64,
) -> Option<i64> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT path, start_ts FROM segments WHERE camera_id = ?1 \
             AND start_ts > ?2 AND start_ts <= ?3 AND local_deleted = 0",
        )
        .ok()?;
    let rows = stmt
        .query_map(
            rusqlite::params![cam_id, after_ts, after_ts.saturating_add(MAX_RUN_JOIN_MS)],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .ok()?;
    let start = rows.flatten().find_map(|(path, start_ts)| {
        let name = Path::new(&path).file_name()?.to_str()?;
        (splitmux_parts(name, cam_id)? == wanted).then_some(start_ts)
    });
    start
}

/// Scan `storage_dir` for `.mkv` files belonging to `cam_id` (named
/// `{cam_id}_*.mkv`) and ensure each has a row in the `segments` table.
///
/// Idempotent — re-running after files have already been inserted only updates
/// the `size_bytes` / `end_ts` of existing rows.
pub fn scan_and_record(
    db: &Arc<Mutex<Connection>>,
    cam_id: &CameraId,
    storage_dir: &Path,
    segment_duration_ms: i64,
) {
    let entries = match std::fs::read_dir(storage_dir) {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!(
                cam_id = %cam_id,
                dir = %storage_dir.display(),
                error = %e,
                "Cannot read recording directory"
            );
            return;
        }
    };

    let prefix = format!("{}_", cam_id);
    let files: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".mkv"))
        })
        .collect();
    // Which fragments of which runs exist, to join each to the next.
    let present: HashSet<(i64, u64, i64)> = files
        .iter()
        .filter_map(|path| path.file_name().and_then(|n| n.to_str()))
        .filter_map(|name| splitmux_parts(name, cam_id))
        .collect();
    let mut guard = match db.lock() {
        Ok(c) => c,
        Err(_) => return,
    };
    // One transaction per folder: a commit per file made a periodic rescan of
    // thousands of unchanged segments cost thousands of fsyncs.
    let conn = match guard.transaction() {
        Ok(tx) => tx,
        Err(e) => {
            tracing::warn!(cam_id = %cam_id, error = %e, "Cannot start segment index transaction");
            return;
        }
    };

    let mut not_registered = 0usize;
    let mut last_error: Option<String> = None;
    // This folder's run fragments as indexed, to join each to the next.
    let mut fragments: HashMap<(i64, u64, i64), Indexed> = HashMap::new();
    for path in files {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let path_str = path.to_string_lossy().to_string();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let size_bytes = meta.len() as i64;

        // A finished segment whose timing was read from the file is not
        // read again while it is unchanged: a pass covers days of files.
        let known: Option<(i64, i64, i64, Option<i64>)> = conn
            .query_row(
                "SELECT COALESCE(size_bytes, -1), timing_exact, start_ts, end_ts \
                 FROM segments WHERE path = ?1",
                [&path_str],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();
        if let Some((size, exact, start_ts, end_ts)) = known {
            if size == size_bytes && exact != TIMING_PENDING {
                if let Some(parts) = splitmux_parts(fname, cam_id) {
                    fragments.insert(
                        parts,
                        Indexed {
                            path: path_str,
                            start_ts,
                            end_ts,
                            exact,
                        },
                    );
                }
                continue;
            }
        }

        // An empty segment long untouched holds nothing: a run that failed
        // before writing (a full disk) leaves one per attempt. Removed, so
        // retries can't litter the folder (2026-11-26: 2 381 on a Pi).
        if size_bytes == 0
            && meta
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= EMPTY_SEGMENT_AGE)
        {
            let _ = conn.execute("DELETE FROM segments WHERE path = ?1", [&path_str]);
            if std::fs::remove_file(&path).is_ok() {
                tracing::debug!(cam_id = %cam_id, path = %path_str, "Removed an empty recording segment");
            }
            continue;
        }
        if !is_matroska_segment(&path) {
            let removed = conn
                .execute("DELETE FROM segments WHERE path = ?1", [&path_str])
                .unwrap_or(0);
            if removed > 0 {
                tracing::warn!(
                    cam_id = %cam_id,
                    path = %path_str,
                    "Removed invalid recording segment from the playback index"
                );
            } else {
                tracing::debug!(
                    cam_id = %cam_id,
                    path = %path_str,
                    "Ignoring file with .mkv extension but no Matroska header"
                );
            }
            continue;
        }
        let modified_ms: i64 = meta
            .modified()
            .map(|t| {
                t.duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64
            })
            .unwrap_or(0);
        let (start_ts, end_ts, timing_exact) = segment_times(
            &path,
            fname,
            cam_id,
            modified_ms,
            segment_duration_ms,
            &present,
        );

        if let Some(parts) = splitmux_parts(fname, cam_id) {
            fragments.insert(
                parts,
                Indexed {
                    path: path_str.clone(),
                    start_ts,
                    end_ts: Some(end_ts),
                    exact: timing_exact,
                },
            );
        }
        if known.is_some() {
            let _ = conn.execute(
                "UPDATE segments SET size_bytes = ?1, start_ts = ?2, end_ts = ?3, \
                 timing_exact = ?4 WHERE path = ?5",
                rusqlite::params![size_bytes, start_ts, end_ts, timing_exact, &path_str],
            );
        } else {
            // "Registered" was logged whatever the insert answered: with the
            // index on a full drive every file read as registered, each pass
            // again, while cleanup and playback saw none of them.
            match conn.execute(
                "INSERT INTO segments \
                 (camera_id, start_ts, end_ts, path, size_bytes, timing_exact) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    cam_id.as_str(),
                    start_ts,
                    end_ts,
                    &path_str,
                    size_bytes,
                    timing_exact
                ],
            ) {
                Ok(_) => {
                    tracing::info!(cam_id = %cam_id, path = %path_str, size_bytes, "Segment registered");
                }
                Err(error) => {
                    not_registered += 1;
                    last_error = Some(error.to_string());
                }
            }
        }
    }
    join_run_fragments(&conn, cam_id, &fragments);
    let committed = conn.commit();
    if let Err(e) = &committed {
        last_error = Some(e.to_string());
    }
    note_index_write(
        not_registered == 0 && committed.is_ok(),
        last_error.as_deref(),
    );
    if not_registered > 0 || committed.is_err() {
        tracing::error!(
            cam_id = %cam_id,
            not_registered,
            error = %last_error.unwrap_or_default(),
            "Cannot write the recording index: these recordings do not show in playback \
             and cleanup does not see them (is the drive holding NeuroWatch's data full?)"
        );
    }
}

/// Scan all known local recording folders for a camera.
///
/// Expected layout:
///   <base>/<camera_id>/<YYYY-MM-DD>/*.mkv
/// but this also scans `<base>/<camera_id>` directly for compatibility.
pub fn scan_camera_tree(
    db: &Arc<Mutex<Connection>>,
    cam_id: &CameraId,
    camera_root: &Path,
    segment_duration_ms: i64,
) {
    // Backward-compatible: scan camera root for any directly stored files.
    scan_and_record(db, cam_id, camera_root, segment_duration_ms);

    let entries = match std::fs::read_dir(camera_root) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            scan_and_record(db, cam_id, &path, segment_duration_ms);
        }
    }
}

/// A date folder changed within this long is rescanned whatever its name:
/// a recording run writes into the folder of the day it **started**, so a run
/// that lasts days keeps adding files to an "old" folder (2026-11-26: a
/// Raspberry Pi recorded three days into `2026-11-23`; skipping that folder
/// by its name hid every new segment from the index, cleanup deleted all the
/// indexed footage and then the disk filled). A folder's modification time
/// changes whenever a file is created or removed in it.
/// An empty `.mkv` untouched this long is removed (nothing is writing it).
pub const EMPTY_SEGMENT_AGE: std::time::Duration = std::time::Duration::from_secs(600);

pub const RECENTLY_CHANGED: std::time::Duration = std::time::Duration::from_secs(2 * 24 * 3600);

/// Like [`scan_camera_tree`], but only date folders named `since_day`
/// (`YYYY-MM-DD`) or later, or changed within [`RECENTLY_CHANGED`], plus
/// files directly under the camera root. Lets a frequent caller pick up new
/// segments without re-reading the whole archive.
pub fn scan_camera_tree_since(
    db: &Arc<Mutex<Connection>>,
    cam_id: &CameraId,
    camera_root: &Path,
    segment_duration_ms: i64,
    since_day: &str,
) {
    scan_and_record(db, cam_id, camera_root, segment_duration_ms);
    let Ok(entries) = std::fs::read_dir(camera_root) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if !is_dir {
            continue;
        }
        let named_recent = entry.file_name().to_string_lossy().as_ref() >= since_day;
        // Unknown modification time: scanned, never skipped.
        let changed_recently = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .map(|modified| {
                now.duration_since(modified)
                    .map_or(true, |age| age <= RECENTLY_CHANGED)
            })
            .unwrap_or(true);
        if named_recent || changed_recently {
            scan_and_record(db, cam_id, &entry.path(), segment_duration_ms);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use rusqlite::Connection;

    use super::{
        scan_and_record, scan_camera_tree, scan_camera_tree_since, segment_start_ts,
        FRAME_INTERVAL_READS_PER_SCAN,
    };

    #[test]
    fn splitmux_filename_preserves_the_duration_of_short_fragments() {
        let cam_id = "camera_with_underscores";
        let start = segment_start_ts(
            "camera_with_underscores_1789659035708_17_00000.mkv",
            cam_id,
            1_789_659_039_223,
            60_000,
        );

        assert_eq!(start, 1_789_659_035_708);
    }

    #[test]
    fn a_runs_fragments_are_indexed_back_to_back_whatever_their_mtimes() {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nw-segjoin-{now_ns}"));
        fs::create_dir_all(&dir).expect("create dir");
        let cam = "cam-join";
        let run: i64 = 1_789_659_000_000;
        let minute: i64 = 60_000;
        // As seen on Windows: each file's modification time is 3 s before the
        // next file of its run starts.
        let segment = |name: &str, mtime_ms: i64| {
            let path = dir.join(name);
            let mut f = File::create(&path).expect("create segment");
            f.write_all(&[0x1a, 0x45, 0xdf, 0xa3]).expect("write");
            let when = UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms as u64);
            f.set_modified(when).expect("set mtime");
        };
        segment(&format!("{cam}_{run}_1_00000.mkv"), run + minute - 3_000);
        segment(
            &format!("{cam}_{run}_1_00001.mkv"),
            run + 2 * minute - 3_000,
        );
        segment(
            &format!("{cam}_{run}_1_00002.mkv"),
            run + 2 * minute + 20_000,
        ); // still open
           // Another run (the recording restarted): never joined to the first.
        let later = run + 5 * minute;
        segment(&format!("{cam}_{later}_2_00000.mkv"), later + 30_000);

        let conn = Connection::open_in_memory().expect("open sqlite");
        conn.execute_batch(
            "CREATE TABLE segments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                camera_id TEXT NOT NULL,
                start_ts INTEGER NOT NULL,
                end_ts INTEGER,
                path TEXT NOT NULL,
                size_bytes INTEGER DEFAULT 0,
                local_deleted INTEGER NOT NULL DEFAULT 0,
                timing_exact INTEGER NOT NULL DEFAULT 0
            );",
        )
        .expect("schema");
        let db = Arc::new(Mutex::new(conn));
        scan_and_record(&db, &cam.to_owned(), &dir, minute);

        let rows: Vec<(i64, i64)> = {
            let conn = db.lock().expect("db lock");
            let mut stmt = conn
                .prepare("SELECT start_ts, end_ts FROM segments ORDER BY start_ts")
                .expect("prepare");
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };
        assert_eq!(
            rows,
            vec![
                (run, run + minute),                           // joined to fragment 1
                (run + minute, run + 2 * minute),              // joined to fragment 2
                (run + 2 * minute, run + 2 * minute + 20_000), // last: its own end
                (later, later + 30_000),                       // another run
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A real recording run, as the recorder writes it: `splitmuxsink`
    /// cutting at keyframes, so segments are not exactly the configured
    /// length (here 3 s asked, keyframes every 0.8 s).
    fn record_run(dir: &std::path::Path, cam: &str, run_epoch_ms: i64) {
        use gstreamer::prelude::*;
        gstreamer::init().expect("gstreamer");
        let location = dir.join(format!("{cam}_{run_epoch_ms}_1_%05d.mkv"));
        let pipeline = gstreamer::parse::launch(&format!(
            "videotestsrc num-buffers=100 ! video/x-raw,width=64,height=36,framerate=10/1 \
             ! videoconvert ! x264enc speed-preset=ultrafast tune=zerolatency key-int-max=8 \
             ! h264parse ! splitmuxsink location=\"{}\" max-size-time=3000000000 \
               muxer-factory=matroskamux",
            location.display()
        ))
        .expect("build recording pipeline")
        .downcast::<gstreamer::Pipeline>()
        .expect("pipeline");
        pipeline
            .set_state(gstreamer::State::Playing)
            .expect("record");
        let done = pipeline.bus().expect("bus").timed_pop_filtered(
            gstreamer::ClockTime::from_seconds(20),
            &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
        );
        assert!(done.is_some_and(|m| m.type_() == gstreamer::MessageType::Eos));
        let _ = pipeline.set_state(gstreamer::State::Null);
    }

    #[test]
    fn a_run_is_indexed_from_its_own_timestamps_without_gaps_or_drift() {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nw-segtiming-{now_ns}"));
        fs::create_dir_all(&dir).expect("create dir");
        let cam = "cam-timing";
        let run: i64 = 1_789_659_000_000;
        record_run(&dir, cam, run);
        // Finished and settled, as recordings older than a minute are.
        for entry in fs::read_dir(&dir).expect("read dir").flatten() {
            let old = SystemTime::now() - std::time::Duration::from_secs(600);
            File::options()
                .write(true)
                .open(entry.path())
                .and_then(|f| f.set_modified(old))
                .expect("age segment");
        }

        let db = Arc::new(Mutex::new(
            crate::db::connection::open_in_memory().expect("db"),
        ));
        scan_and_record(&db, &cam.to_owned(), &dir, 3_000);
        let rows: Vec<(i64, i64, i64)> = {
            let conn = db.lock().expect("db lock");
            let mut stmt = conn
                .prepare("SELECT start_ts, end_ts, timing_exact FROM segments ORDER BY start_ts")
                .expect("prepare");
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };
        assert!(rows.len() >= 3, "{rows:?}");
        assert_eq!(rows[0].0, run, "the run starts at its epoch");
        for pair in rows.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "back to back: {rows:?}");
        }
        assert!(rows.iter().all(|r| r.2 == 1), "timing read from the files");
        // Cut at keyframes: no segment is exactly the 3 s asked for, and
        // the run ends where the 10 s of video end (not 3 s × segments).
        assert!(rows.iter().any(|r| r.1 - r.0 != 3_000), "{rows:?}");
        let end = rows.last().expect("last").1;
        assert!(
            (end - run - 10_000).abs() <= 150,
            "run length {}",
            end - run
        );

        // A second pass reads nothing again and changes nothing.
        scan_and_record(&db, &cam.to_owned(), &dir, 3_000);
        let count: i64 = db
            .lock()
            .expect("db lock")
            .query_row("SELECT COUNT(*) FROM segments", [], |r| r.get(0))
            .expect("count");
        assert_eq!(count as usize, rows.len());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_filename_uses_configured_duration() {
        assert_eq!(
            segment_start_ts("cam-test_00000.mkv", "cam-test", 120_000, 60_000),
            60_000
        );
    }

    #[test]
    fn scan_camera_tree_indexes_dated_subdirs() {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let tmp_root = std::env::temp_dir().join(format!("nw-segscan-{now_ns}"));
        let cam_id = "cam-test-1".to_owned();
        let cam_root = tmp_root.join(&cam_id);
        let dated = cam_root.join("2026-03-07");
        fs::create_dir_all(&dated).expect("create dirs");

        let file_path = dated.join(format!("{cam_id}_00000.mkv"));
        let mut f = File::create(&file_path).expect("create segment");
        let _ = f.write_all(&[0x1a, 0x45, 0xdf, 0xa3]);
        let _ = f.write_all(b"dummy");

        let conn = Connection::open_in_memory().expect("open sqlite");
        conn.execute_batch(
            "\
            CREATE TABLE segments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                camera_id TEXT NOT NULL,
                start_ts INTEGER NOT NULL,
                end_ts INTEGER,
                path TEXT NOT NULL,
                size_bytes INTEGER DEFAULT 0,
                local_deleted INTEGER NOT NULL DEFAULT 0,
                timing_exact INTEGER NOT NULL DEFAULT 0
            );",
        )
        .expect("create schema");
        let db = Arc::new(Mutex::new(conn));

        scan_camera_tree(&db, &cam_id, &cam_root, 60_000);

        let count: i64 = db
            .lock()
            .expect("db lock")
            .query_row(
                "SELECT COUNT(*) FROM segments WHERE camera_id = ?1",
                [&cam_id],
                |r| r.get(0),
            )
            .expect("count rows");
        assert_eq!(count, 1);

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn scan_camera_tree_rejects_mislabeled_mp4_and_removes_stale_row() {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let tmp_root = std::env::temp_dir().join(format!("nw-segscan-invalid-{now_ns}"));
        let cam_id = "cam-invalid".to_owned();
        let cam_root = tmp_root.join(&cam_id);
        fs::create_dir_all(&cam_root).expect("create dirs");

        let file_path = cam_root.join(format!("{cam_id}_00000.mkv"));
        fs::write(&file_path, b"\0\0\0\x18ftypmp42").expect("write invalid segment");

        let conn = Connection::open_in_memory().expect("open sqlite");
        conn.execute_batch(
            "\
            CREATE TABLE segments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                camera_id TEXT NOT NULL,
                start_ts INTEGER NOT NULL,
                end_ts INTEGER,
                path TEXT NOT NULL,
                size_bytes INTEGER DEFAULT 0,
                local_deleted INTEGER NOT NULL DEFAULT 0,
                timing_exact INTEGER NOT NULL DEFAULT 0
            );",
        )
        .expect("create schema");
        conn.execute(
            "INSERT INTO segments (camera_id, start_ts, end_ts, path, size_bytes) \
             VALUES (?1, 0, 1, ?2, 12)",
            rusqlite::params![&cam_id, file_path.to_string_lossy().as_ref()],
        )
        .expect("insert stale row");
        let db = Arc::new(Mutex::new(conn));

        scan_camera_tree(&db, &cam_id, &cam_root, 60_000);

        let count: i64 = db
            .lock()
            .expect("db lock")
            .query_row("SELECT COUNT(*) FROM segments", [], |row| row.get(0))
            .expect("count rows");
        assert_eq!(count, 0);
        assert!(
            file_path.exists(),
            "scanner must not delete user recordings"
        );

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn a_recent_scan_skips_older_date_folders() {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let cam_root = std::env::temp_dir()
            .join(format!("nw-segscan-recent-{now_ns}"))
            .join("cam-r");
        for day in ["2026-03-06", "2026-03-07"] {
            let dated = cam_root.join(day);
            fs::create_dir_all(&dated).expect("create dirs");
            let mut file =
                File::create(dated.join(format!("cam-r_{day}_00000.mkv"))).expect("segment");
            file.write_all(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0])
                .expect("matroska magic");
        }
        let conn = Connection::open_in_memory().expect("db");
        conn.execute_batch(
            "CREATE TABLE segments (id INTEGER PRIMARY KEY, camera_id TEXT NOT NULL,
             start_ts INTEGER NOT NULL, end_ts INTEGER, path TEXT NOT NULL UNIQUE,
             size_bytes INTEGER DEFAULT 0, local_deleted INTEGER NOT NULL DEFAULT 0,
             timing_exact INTEGER NOT NULL DEFAULT 0);",
        )
        .expect("schema");
        let db = Arc::new(Mutex::new(conn));

        // The older folder is old by its time too (nothing written there lately).
        set_modified(
            &cam_root.join("2026-03-06"),
            Duration::from_secs(3 * 24 * 3600),
        );
        scan_camera_tree_since(&db, &"cam-r".to_owned(), &cam_root, 60_000, "2026-03-07");

        let paths: Vec<String> = db
            .lock()
            .unwrap()
            .prepare("SELECT path FROM segments")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].contains("2026-03-07"));
        let _ = fs::remove_dir_all(cam_root.parent().unwrap());
    }

    /// Make `dir` (or a file) look last changed `ago` in the past.
    pub(crate) fn set_modified(dir: &std::path::Path, ago: Duration) {
        let when = SystemTime::now() - ago;
        // Windows opens a folder only with backup semantics, and setting its
        // times needs write-attributes access.
        #[cfg(windows)]
        let handle = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            fs::OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(dir)
                .expect("open folder")
        };
        #[cfg(not(windows))]
        let handle = File::open(dir).expect("open folder");
        handle
            .set_times(fs::FileTimes::new().set_modified(when).set_accessed(when))
            .expect("set folder time");
    }

    fn segment_db() -> Arc<Mutex<Connection>> {
        let conn = Connection::open_in_memory().expect("db");
        conn.execute_batch(
            "CREATE TABLE segments (id INTEGER PRIMARY KEY, camera_id TEXT NOT NULL,
             start_ts INTEGER NOT NULL, end_ts INTEGER, path TEXT NOT NULL UNIQUE,
             size_bytes INTEGER DEFAULT 0, local_deleted INTEGER NOT NULL DEFAULT 0,
             timing_exact INTEGER NOT NULL DEFAULT 0);",
        )
        .expect("schema");
        Arc::new(Mutex::new(conn))
    }

    /// Regression (2026-11-26, a Raspberry Pi): a recording run writes into
    /// the folder of the day it started. After two days the incremental scan
    /// skipped that folder by its name, so nothing new was indexed; cleanup
    /// then deleted every indexed recording and the disk filled.
    #[test]
    fn empty_segments_long_untouched_are_removed_and_fresh_ones_kept() {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nw-segscan-empty-{now_ns}"));
        fs::create_dir_all(&dir).expect("create dir");
        let old = dir.join("cam-e_1_3727_00000.mkv");
        let fresh = dir.join("cam-e_2_3728_00000.mkv");
        File::create(&old).expect("old empty");
        File::create(&fresh).expect("fresh empty");
        let when = SystemTime::now() - Duration::from_secs(3600);
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(when)
            .unwrap();
        let db = segment_db();

        scan_and_record(&db, &"cam-e".to_owned(), &dir, 60_000);

        assert!(
            !old.exists(),
            "an empty segment untouched for an hour is removed"
        );
        assert!(fresh.exists(), "one just made may still be written: kept");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_run_still_writing_into_an_old_date_folder_is_indexed() {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let cam_root = std::env::temp_dir()
            .join(format!("nw-segscan-longrun-{now_ns}"))
            .join("cam-l");
        let started = cam_root.join("2026-11-23");
        fs::create_dir_all(&started).expect("create dirs");
        // The run started three days ago and is still writing there now.
        let mut file =
            File::create(started.join("cam-l_1795489705136_0_02689.mkv")).expect("segment");
        file.write_all(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0])
            .expect("matroska magic");
        let db = segment_db();

        scan_camera_tree_since(&db, &"cam-l".to_owned(), &cam_root, 60_000, "2026-11-24");

        let count: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM segments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            count, 1,
            "a folder named before the window but written to now is scanned"
        );
        let _ = fs::remove_dir_all(cam_root.parent().unwrap());
    }

    /// The head of a finished Matroska segment as `matroskamux` writes it:
    /// millisecond timestamps, its `Duration` and its first cluster's time.
    fn finished_segment(path: &std::path::Path, first_ms: u64, duration_ms: f64) {
        fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
            let mut out = id.to_vec();
            out.push(0x80 | u8::try_from(body.len()).expect("short element"));
            out.extend_from_slice(body);
            out
        }
        let mut info = el(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]);
        info.extend(el(&[0x44, 0x89], &duration_ms.to_be_bytes()));
        let mut segment = el(&[0x15, 0x49, 0xA9, 0x66], &info);
        segment.extend(el(
            &[0x1F, 0x43, 0xB6, 0x75],
            &el(&[0xE7], &first_ms.to_be_bytes()),
        ));
        let mut file = el(&[0x1A, 0x45, 0xDF, 0xA3], &el(&[0x42, 0x86], &[1]));
        file.extend(el(&[0x18, 0x53, 0x80, 0x67], &segment));
        fs::write(path, file).expect("write segment");
    }

    fn indexed_times(db: &Arc<Mutex<Connection>>) -> Vec<(i64, i64)> {
        let conn = db.lock().expect("db lock");
        let mut stmt = conn
            .prepare("SELECT start_ts, end_ts FROM segments ORDER BY start_ts")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nw-{name}-{now_ns}"));
        fs::create_dir_all(&dir).expect("create dir");
        dir
    }

    /// A camera whose video has no frame timing: its pictures carry no
    /// duration, so each file's `Duration` stops at its last picture's start,
    /// one frame (40 ms at 25 fps) before the next file of the run starts.
    /// Measured on a real recorder; the playback timeline drew a gap at every
    /// segment boundary of a continuous recording.
    #[test]
    fn a_continuous_run_without_frame_timing_is_indexed_without_gaps() {
        let dir = scratch_dir("segjoin-timing");
        let cam = "cam-nt";
        let run: i64 = 1_796_918_439_853;
        for (fragment, first_ms, duration_ms) in [
            (0, 0, 59_960.0),
            (1, 60_000, 59_960.0),
            (2, 120_000, 20_240.0),
        ] {
            finished_segment(
                &dir.join(format!("{cam}_{run}_0_{fragment:05}.mkv")),
                first_ms,
                duration_ms,
            );
        }
        // A real hole inside a run (5 s) and another run: never joined.
        let other: i64 = run + 600_000;
        finished_segment(&dir.join(format!("{cam}_{other}_1_00000.mkv")), 0, 55_000.0);
        finished_segment(
            &dir.join(format!("{cam}_{other}_1_00001.mkv")),
            60_000,
            1_000.0,
        );
        let next_run = other + 61_040;
        finished_segment(
            &dir.join(format!("{cam}_{next_run}_2_00000.mkv")),
            0,
            1_000.0,
        );
        let db = segment_db();

        scan_and_record(&db, &cam.to_owned(), &dir, 60_000);

        assert_eq!(
            indexed_times(&db),
            vec![
                (run, run + 60_000),
                (run + 60_000, run + 120_000),
                (run + 120_000, run + 140_240), // the run's last file: its own end
                (other, other + 55_000),        // 5 s missing: a gap
                (other + 60_000, other + 61_000),
                (next_run, next_run + 1_000), // another run: not joined
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Recordings indexed before the fix keep their rows, and their files are
    /// not read again once finished: the next scan corrects their ends.
    #[test]
    fn rows_indexed_with_a_short_end_are_corrected_on_the_next_scan() {
        let dir = scratch_dir("segjoin-existing");
        let cam = "cam-old";
        let run: i64 = 1_796_000_000_000;
        let db = segment_db();
        for (fragment, first_ms) in [(0u64, 0u64), (1, 60_000), (2, 120_000)] {
            let path = dir.join(format!("{cam}_{run}_0_{fragment:05}.mkv"));
            finished_segment(&path, first_ms, 59_933.0);
            let start = run + first_ms as i64;
            db.lock()
                .expect("db lock")
                .execute(
                    "INSERT INTO segments (camera_id, start_ts, end_ts, path, size_bytes, \
                     timing_exact) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
                    rusqlite::params![
                        cam,
                        start,
                        start + 59_933,
                        path.to_string_lossy(),
                        fs::metadata(&path).expect("size").len() as i64
                    ],
                )
                .expect("index as before");
        }

        scan_and_record(&db, &cam.to_owned(), &dir, 60_000);

        assert_eq!(
            indexed_times(&db),
            vec![
                (run, run + 60_000),
                (run + 60_000, run + 120_000),
                (run + 120_000, run + 179_933),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A run that crosses midnight writes its next file into the next day's
    /// folder: the last file of the day is joined to it all the same.
    #[test]
    fn a_run_is_joined_across_its_day_folders() {
        let root = scratch_dir("segjoin-midnight");
        let cam = "cam-mid";
        let cam_root = root.join(cam);
        let (day1, day2) = (cam_root.join("2026-12-10"), cam_root.join("2026-12-11"));
        fs::create_dir_all(&day1).expect("day 1");
        fs::create_dir_all(&day2).expect("day 2");
        let run: i64 = 1_796_900_000_000;
        finished_segment(&day1.join(format!("{cam}_{run}_0_00000.mkv")), 0, 59_960.0);
        finished_segment(
            &day2.join(format!("{cam}_{run}_0_00001.mkv")),
            60_000,
            9_960.0,
        );
        let db = segment_db();

        // Whichever folder is read first, the next pass joins them.
        scan_camera_tree(&db, &cam.to_owned(), &cam_root, 60_000);
        scan_camera_tree(&db, &cam.to_owned(), &cam_root, 60_000);

        assert_eq!(
            indexed_times(&db),
            vec![(run, run + 60_000), (run + 60_000, run + 69_960)]
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The pictures a camera at `fps` sends in `[from_ms, to_ms)` of its run.
    fn pictures(from_ms: u64, to_ms: u64, fps: f64) -> Vec<u64> {
        let interval = 1_000.0 / fps;
        let first = (from_ms as f64 / interval).ceil() as u64;
        (first..)
            .map(|k| (k as f64 * interval).round() as u64)
            .take_while(|ms| *ms < to_ms)
            .collect()
    }

    /// Write a run's files (`pictures` each; `frame_ms` None: video without
    /// frame timing) and return the run's start.
    fn write_run(
        dir: &std::path::Path,
        cam: &str,
        run: i64,
        files: &[(Vec<u64>, Option<u64>)],
    ) -> i64 {
        for (fragment, (pictures, frame_ms)) in files.iter().enumerate() {
            fs::write(
                dir.join(format!("{cam}_{run}_0_{fragment:05}.mkv")),
                super::super::mkv_timing::testing::recorded_segment(pictures, *frame_ms),
            )
            .expect("write segment");
        }
        run
    }

    /// The indexed `(start, end)` of each file of the run starting at `run`,
    /// relative to it.
    fn run_times(db: &Arc<Mutex<Connection>>, run: i64) -> Vec<(i64, i64)> {
        indexed_times(db)
            .into_iter()
            .filter(|(start, _)| (run..run + 100_000).contains(start))
            .map(|(start, end)| (start - run, end - run))
            .collect()
    }

    /// The join bridges about one frame only: pictures lost at a segment
    /// boundary leave a gap on the timeline. The former 2 s join hid these.
    #[test]
    fn a_dropout_longer_than_about_one_frame_stays_a_gap() {
        let dir = scratch_dir("segjoin-dropout");
        let cam = "cam-drop";
        // (fps, where the next file's first picture is, frame timing); the
        // hole is from the file's indexed end to that picture.
        let cases: [(f64, u64, Option<u64>); 6] = [
            (25.0, 10_080, None),     // 2 pictures lost: a 120 ms hole
            (25.0, 10_520, None),     // 520 ms lost: a 560 ms hole
            (25.0, 10_080, Some(40)), // 2 pictures lost, frame timing: 80 ms
            (30.0, 10_033, None),     // 1 picture lost at 30 fps: 66 ms
            (1.0, 11_000, None),      // 1 picture lost at 1 fps: 2 s
            (5.0, 11_400, None),      // 7 pictures lost at 5 fps: 1.6 s
        ];
        let runs: Vec<(i64, i64)> = cases
            .iter()
            .enumerate()
            .map(|(i, &(fps, resume, frame_ms))| {
                let first = pictures(0, 10_000, fps);
                let last = *first.last().expect("pictures");
                let own_end = (last + frame_ms.unwrap_or(0)) as i64;
                let run = 1_797_000_000_000 + i as i64 * 1_000_000;
                write_run(
                    &dir,
                    cam,
                    run,
                    &[
                        (first, frame_ms),
                        (pictures(resume, resume + 3_000, fps), frame_ms),
                    ],
                );
                (run, own_end)
            })
            .collect();
        let db = segment_db();

        scan_and_record(&db, &cam.to_owned(), &dir, 60_000);

        for ((run, own_end), (fps, resume, _)) in runs.into_iter().zip(cases) {
            let times = run_times(&db, run);
            assert_eq!(
                times[0],
                (0, own_end),
                "{fps} fps resuming at {resume} ms: the gap must stay"
            );
            assert_eq!(times[1].0, resume as i64);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Back-to-back files of a run stay one recording at any frame rate,
    /// including a camera that sends fewer pictures while the scene is still.
    #[test]
    fn back_to_back_files_stay_continuous_at_any_frame_rate() {
        let dir = scratch_dir("segjoin-rates");
        let cam = "cam-rates";
        let mut runs: Vec<(String, i64, Vec<(Vec<u64>, Option<u64>)>)> = Vec::new();
        for fps in [30.0, 25.0, 15.0, 5.0, 1.0] {
            let files = (0..3)
                .map(|i| (pictures(i * 10_000, (i + 1) * 10_000, fps), None))
                .collect();
            runs.push((format!("{fps} fps"), 0, files));
        }
        // With frame timing the files already meet: nothing to join.
        let timed = (0..3)
            .map(|i| (pictures(i * 10_000, (i + 1) * 10_000, 25.0), Some(40)))
            .collect();
        runs.push(("25 fps, frame timing".into(), 0, timed));
        // Variable frame rate: 25 fps, then a still scene with a picture
        // every 3 s across the boundary, then 25 fps again.
        let mut still = pictures(0, 5_000, 25.0);
        still.extend([8_000, 11_000]);
        let mut resumed = vec![14_000, 17_000];
        resumed.extend(pictures(17_040, 25_000, 25.0));
        runs.push((
            "still scene".into(),
            0,
            vec![(still, None), (resumed, None)],
        ));
        // Irregular spacing (a smart codec): the last spacings vary.
        let irregular = vec![0, 40, 80, 160, 200, 400, 440, 560, 600, 800];
        let next = vec![1_000, 1_040, 1_120, 1_160];
        runs.push(("irregular".into(), 0, vec![(irregular, None), (next, None)]));

        for (i, run) in runs.iter_mut().enumerate() {
            run.1 = write_run(&dir, cam, 1_797_000_000_000 + i as i64 * 1_000_000, &run.2);
        }
        let db = segment_db();

        scan_and_record(&db, &cam.to_owned(), &dir, 60_000);

        for (name, run, files) in &runs {
            let times = run_times(&db, *run);
            assert_eq!(times.len(), files.len(), "{name}");
            for pair in times.windows(2) {
                assert_eq!(pair[0].1, pair[1].0, "{name}: {times:?}");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A hole is never joined past 5 s, however slow the camera: one
    /// sending a picture every 10 s shows a gap at its boundaries.
    #[test]
    fn a_hole_over_five_seconds_is_never_joined() {
        let dir = scratch_dir("segjoin-slow");
        let cam = "cam-slow";
        let run = write_run(
            &dir,
            cam,
            1_797_100_000_000,
            &[
                (vec![0, 10_000, 20_000, 30_000, 40_000, 50_000], None),
                (vec![60_000, 70_000], None),
            ],
        );
        let db = segment_db();

        scan_and_record(&db, &cam.to_owned(), &dir, 60_000);

        assert_eq!(run_times(&db, run), vec![(0, 50_000), (60_000, 70_000)]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// After an update every boundary of older recordings needs its file
    /// read once: a scan reads a bounded number and the next ones go on.
    #[test]
    fn many_boundaries_are_joined_over_several_scans() {
        let dir = scratch_dir("segjoin-budget");
        let cam = "cam-many";
        let count = FRAME_INTERVAL_READS_PER_SCAN as u64 + 10;
        let files: Vec<(Vec<u64>, Option<u64>)> = (0..=count)
            .map(|i| (pictures(i * 200, (i + 1) * 200, 25.0), None))
            .collect();
        let run = write_run(&dir, cam, 1_797_300_000_000, &files);
        let db = segment_db();
        let joined = |db: &Arc<Mutex<Connection>>| {
            run_times(db, run)
                .windows(2)
                .filter(|pair| pair[0].1 == pair[1].0)
                .count()
        };

        scan_and_record(&db, &cam.to_owned(), &dir, 60_000);
        assert_eq!(joined(&db), FRAME_INTERVAL_READS_PER_SCAN);
        scan_and_record(&db, &cam.to_owned(), &dir, 60_000);
        assert_eq!(joined(&db), count as usize);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A file whose pictures cannot be read joins a hole of up to 100 ms
    /// (one frame at 15 fps and above), and no more.
    #[test]
    fn a_file_without_a_readable_frame_rate_uses_the_fallback() {
        let dir = scratch_dir("segjoin-unknown");
        let cam = "cam-unknown";
        let run: i64 = 1_797_200_000_000;
        // `finished_segment` writes no track and no pictures.
        for (fragment, first_ms, duration_ms) in [
            (0, 0, 9_900.0),      // 100 ms short of the next file: joined
            (1, 10_000, 9_899.0), // 101 ms short: a gap
            (2, 20_000, 1_000.0),
        ] {
            finished_segment(
                &dir.join(format!("{cam}_{run}_0_{fragment:05}.mkv")),
                first_ms,
                duration_ms,
            );
        }
        let db = segment_db();

        scan_and_record(&db, &cam.to_owned(), &dir, 60_000);

        assert_eq!(
            run_times(&db, run),
            vec![(0, 10_000), (10_000, 19_899), (20_000, 21_000)]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescanning_keeps_one_row_per_segment_and_tracks_growth() {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nw-segscan-rescan-{now_ns}"));
        fs::create_dir_all(&dir).expect("create dir");
        let segment = dir.join("cam-g_00000.mkv");
        let mut file = File::create(&segment).expect("segment");
        file.write_all(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0])
            .expect("matroska magic");
        let conn = Connection::open_in_memory().expect("db");
        crate::db::schema::apply_migrations(&conn).expect("schema");
        let db = Arc::new(Mutex::new(conn));
        let cam_id = "cam-g".to_owned();
        let rows = |db: &Arc<Mutex<Connection>>| -> Vec<i64> {
            db.lock()
                .unwrap()
                .prepare("SELECT size_bytes FROM segments")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };

        scan_and_record(&db, &cam_id, &dir, 60_000);
        scan_and_record(&db, &cam_id, &dir, 60_000);
        assert_eq!(rows(&db), vec![8]);

        file.write_all(&[0; 8]).expect("grow segment");
        drop(file);
        scan_and_record(&db, &cam_id, &dir, 60_000);
        assert_eq!(rows(&db), vec![16]);
        let _ = fs::remove_dir_all(&dir);
    }
}
