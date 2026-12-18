//! Segment tracker — scans a camera's recording directory and inserts/updates
//! rows in the `segments` SQLite table.
//!
//! The index shares one database connection with everything else (events,
//! bookmarks, playback), and a recorder may hold millions of files on a slow
//! disk. So a scan never touches a file while it holds the connection, holds
//! it only for one folder's rows or [`WRITES_AT_ONCE`] changes, and does not
//! open or inspect a finished file again once the index has its timing.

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

impl Indexed {
    fn from_row(path: String, row: &Known) -> Self {
        Self {
            path,
            start_ts: row.start_ts,
            end_ts: row.end_ts,
            exact: row.exact,
        }
    }
}

/// A change to one file's row.
enum Change {
    Insert {
        path: String,
        size_bytes: i64,
        start_ts: i64,
        end_ts: i64,
        timing_exact: i64,
    },
    Update {
        path: String,
        size_bytes: i64,
        start_ts: i64,
        end_ts: i64,
        timing_exact: i64,
    },
    /// The file holds no recording: its row goes (said only if it had one).
    Forget { path: String, invalid: bool },
    /// A finished fragment ends where the next one of its run starts.
    Join { path: String, end_ts: i64 },
}

/// The most changes written in one go: the index is free for everything else
/// between two of them.
const WRITES_AT_ONCE: usize = 200;
/// Left to whoever waits for the index between two of them (the lock is not
/// fair: without a pause the scan would take it straight back).
const BETWEEN_WRITES: std::time::Duration = std::time::Duration::from_millis(2);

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
    db: &Arc<Mutex<Connection>>,
    cam_id: &str,
    fragments: &HashMap<(i64, u64, i64), Indexed>,
) -> Vec<Change> {
    let mut holes: Vec<(&Indexed, i64)> = Vec::new();
    let mut elsewhere: Vec<(&Indexed, (i64, u64, i64), i64)> = Vec::new();
    let mut judge = |indexed, end_ts: i64, next_start: i64| {
        let hole = next_start - end_ts;
        if hole > 0 && hole <= MAX_RUN_JOIN_MS {
            holes.push((indexed, next_start));
        }
    };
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
        match fragments.get(&next) {
            Some(next) => judge(indexed, end_ts, next.start_ts),
            None => elsewhere.push((indexed, next, end_ts)),
        }
    }
    // The last fragment of each run in this folder: few.
    for part in elsewhere.chunks(WRITES_AT_ONCE) {
        let Ok(conn) = db.lock() else {
            return Vec::new();
        };
        for &(indexed, next, end_ts) in part {
            if let Some(next_start) = indexed_start_of(&conn, cam_id, next, end_ts) {
                judge(indexed, end_ts, next_start);
            }
        }
    }
    let mut reads_left = FRAME_INTERVAL_READS_PER_SCAN;
    let mut joins = Vec::new();
    for (indexed, next_start) in holes {
        // Over the budget: left for a later scan.
        let Some(interval) = frame_interval_of(&indexed.path, &mut reads_left) else {
            continue;
        };
        let hole = indexed
            .end_ts
            .map_or(i64::MAX, |end_ts| next_start - end_ts);
        if hole <= run_join_ms(interval) {
            joins.push(Change::Join {
                path: indexed.path.clone(),
                end_ts: next_start,
            });
        }
    }
    joins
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

/// What the index holds about a file.
struct Known {
    size_bytes: i64,
    exact: i64,
    start_ts: i64,
    end_ts: Option<i64>,
}

impl Known {
    /// Nothing about the file can change any more: its own timing was read,
    /// which the muxer writes last, or it was left alone for a day. Such a
    /// file is not looked at again.
    fn is_final(&self, now_ms: i64) -> bool {
        match self.exact {
            TIMING_FROM_FILE => true,
            TIMING_SETTLED => self
                .end_ts
                .is_some_and(|end_ts| now_ms.saturating_sub(end_ts) >= LEFT_ALONE_MS),
            _ => false,
        }
    }
}

/// A file without a readable timing, untouched this long, is never written
/// again.
const LEFT_ALONE_MS: i64 = 24 * 3600 * 1000;

/// The rows of `cam_id`'s files directly in `folder`, by path. One range of
/// the path index: about 5 ms for a day of one-minute files among two
/// million rows.
fn known_files(conn: &Connection, folder: &Path, cam_id: &str) -> HashMap<String, Known> {
    let first = folder
        .join(format!("{cam_id}_"))
        .to_string_lossy()
        .to_string();
    // The character after `_`: every path that starts with `first` is below.
    let last = folder
        .join(format!("{cam_id}`"))
        .to_string_lossy()
        .to_string();
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT path, COALESCE(size_bytes, -1), timing_exact, start_ts, end_ts \
         FROM segments WHERE path >= ?1 AND path < ?2",
    ) else {
        return HashMap::new();
    };
    let Ok(rows) = stmt.query_map([&first, &last], |r| {
        Ok((
            r.get::<_, String>(0)?,
            Known {
                size_bytes: r.get(1)?,
                exact: r.get(2)?,
                start_ts: r.get(3)?,
                end_ts: r.get(4)?,
            },
        ))
    }) else {
        return HashMap::new();
    };
    rows.flatten().collect()
}

/// Files a crash or power cut left without their end (size, modification
/// time), by path: reading one again says nothing new until it changes.
static UNFINISHED: Mutex<Option<HashMap<String, (i64, i64)>>> = Mutex::new(None);
/// Past this many remembered files the memory starts over.
const UNFINISHED_KEPT: usize = 16_384;

fn read_unfinished(path: &str, size_bytes: i64, modified_ms: i64) -> bool {
    UNFINISHED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(|files| files.get(path))
        == Some(&(size_bytes, modified_ms))
}

fn note_unfinished(path: &str, size_bytes: i64, modified_ms: i64) {
    let mut files = UNFINISHED.lock().unwrap_or_else(|p| p.into_inner());
    let files = files.get_or_insert_with(HashMap::new);
    if files.len() >= UNFINISHED_KEPT {
        files.clear();
    }
    files.insert(path.to_owned(), (size_bytes, modified_ms));
}

fn modified_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .map(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64
        })
        .unwrap_or(0)
}

/// One scan of a folder at a time (a periodic pass and an opened timeline may
/// meet there), without stopping scans of other folders.
static FOLDER_SCANS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

fn folder_scan(folder: &Path) -> Option<std::sync::MutexGuard<'static, ()>> {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    folder.hash(&mut hasher);
    let at = (hasher.finish() % FOLDER_SCANS.len() as u64) as usize;
    // Always there: `at` is below the length.
    FOLDER_SCANS
        .get(at)
        .map(|scan| scan.lock().unwrap_or_else(|p| p.into_inner()))
}

/// Scan `storage_dir` for `.mkv` files belonging to `cam_id` (named
/// `{cam_id}_*.mkv`) and ensure each has a row in the `segments` table.
///
/// Idempotent — re-running after files have already been inserted only updates
/// the `size_bytes` / `end_ts` of existing rows. Files are read without the
/// index locked (see the module docs).
pub fn scan_and_record(
    db: &Arc<Mutex<Connection>>,
    cam_id: &CameraId,
    storage_dir: &Path,
    segment_duration_ms: i64,
) {
    let _one_at_a_time = folder_scan(storage_dir);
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
    let names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(&prefix) && name.ends_with(".mkv"))
        .collect();
    // Which fragments of which runs exist, to join each to the next.
    let present: HashSet<(i64, u64, i64)> = names
        .iter()
        .filter_map(|name| splitmux_parts(name, cam_id))
        .collect();
    let known = if names.is_empty() {
        HashMap::new()
    } else {
        match db.lock() {
            Ok(conn) => known_files(&conn, storage_dir, cam_id),
            Err(_) => return,
        }
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as i64);

    let mut written = Written::default();
    let mut changes: Vec<Change> = Vec::new();
    // This folder's run fragments as indexed, to join each to the next.
    let mut fragments: HashMap<(i64, u64, i64), Indexed> = HashMap::new();
    for fname in &names {
        let path = storage_dir.join(fname);
        let path_str = path.to_string_lossy().to_string();
        let parts = splitmux_parts(fname, cam_id);
        let known = known.get(&path_str);
        // A finished file whose timing was read is not read again: a
        // recorder's folders hold days of them, on a slow disk.
        if let Some(row) = known.filter(|row| row.is_final(now_ms)) {
            if let Some(parts) = parts {
                fragments.insert(parts, Indexed::from_row(path_str, row));
            }
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let size_bytes = meta.len() as i64;
        if let Some(row) = known {
            if row.size_bytes == size_bytes && row.exact != TIMING_PENDING {
                if let Some(parts) = parts {
                    fragments.insert(parts, Indexed::from_row(path_str, row));
                }
                continue;
            }
            if row.exact == TIMING_PENDING
                && row.size_bytes == size_bytes
                && read_unfinished(&path_str, size_bytes, modified_ms(&meta))
            {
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
            if std::fs::remove_file(&path).is_ok() {
                tracing::debug!(cam_id = %cam_id, path = %path_str, "Removed an empty recording segment");
            }
            if known.is_some() {
                changes.push(Change::Forget {
                    path: path_str,
                    invalid: false,
                });
            }
            continue;
        }
        if !is_matroska_segment(&path) {
            if known.is_some() {
                changes.push(Change::Forget {
                    path: path_str,
                    invalid: true,
                });
            } else {
                tracing::debug!(
                    cam_id = %cam_id,
                    path = %path_str,
                    "Ignoring file with .mkv extension but no Matroska header"
                );
            }
            continue;
        }
        let modified_ms = modified_ms(&meta);
        let (start_ts, end_ts, mut timing_exact) = segment_times(
            &path,
            fname,
            cam_id,
            modified_ms,
            segment_duration_ms,
            &present,
        );
        // Finished while it was being read: its size is from before. Looked
        // at again on the next scan, as an unfinished one is.
        if timing_exact == TIMING_FROM_FILE
            && std::fs::metadata(&path).map_or(true, |after| after.len() as i64 != size_bytes)
        {
            timing_exact = TIMING_PENDING;
        }

        if timing_exact == TIMING_PENDING && now_ms.saturating_sub(modified_ms) >= SETTLE_MS {
            note_unfinished(&path_str, size_bytes, modified_ms);
        }

        if let Some(parts) = parts {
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
        changes.push(if known.is_some() {
            Change::Update {
                path: path_str,
                size_bytes,
                start_ts,
                end_ts,
                timing_exact,
            }
        } else {
            Change::Insert {
                path: path_str,
                size_bytes,
                start_ts,
                end_ts,
                timing_exact,
            }
        });
        // Thousands of new files (a lost index): they show as they are read.
        if changes.len() >= WRITES_AT_ONCE {
            write_changes(db, cam_id, &mut changes, &mut written);
        }
    }
    write_changes(db, cam_id, &mut changes, &mut written);
    changes = join_run_fragments(db, cam_id, &fragments);
    write_changes(db, cam_id, &mut changes, &mut written);

    note_index_write(written.error.is_none(), written.error.as_deref());
    if let Some(error) = written.error {
        tracing::error!(
            cam_id = %cam_id,
            not_registered = written.not_registered,
            error = %error,
            "Cannot write the recording index: these recordings do not show in playback \
             and cleanup does not see them (is the drive holding NeuroWatch's data full?)"
        );
    }
}

/// What a scan could not write.
#[derive(Default)]
struct Written {
    not_registered: usize,
    error: Option<String>,
}

/// Write `changes` (and empty it), [`WRITES_AT_ONCE`] to a transaction: a
/// commit per file made a periodic rescan cost thousands of fsyncs, one per
/// folder kept the index from everything else meanwhile.
fn write_changes(
    db: &Arc<Mutex<Connection>>,
    cam_id: &str,
    changes: &mut Vec<Change>,
    written: &mut Written,
) {
    for part in changes.chunks(WRITES_AT_ONCE) {
        let inserts = part
            .iter()
            .filter(|change| matches!(change, Change::Insert { .. }))
            .count();
        let Ok(mut guard) = db.lock() else { return };
        if let Err(error) = write_part(&mut guard, cam_id, part, written) {
            written.not_registered += inserts;
            written.error = Some(error.to_string());
        }
        drop(guard);
        std::thread::sleep(BETWEEN_WRITES);
    }
    changes.clear();
}

fn write_part(
    conn: &mut Connection,
    cam_id: &str,
    part: &[Change],
    written: &mut Written,
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    for change in part {
        match change {
            Change::Insert {
                path,
                size_bytes,
                start_ts,
                end_ts,
                timing_exact,
            } => {
                // Cleanup or the archive may have taken the file since it was
                // read: a row for it would show footage that is not there.
                if !Path::new(path).exists() {
                    continue;
                }
                // "Registered" was logged whatever the insert answered: with the
                // index on a full drive every file read as registered, each pass
                // again, while cleanup and playback saw none of them.
                match tx.execute(
                    "INSERT INTO segments \
                     (camera_id, start_ts, end_ts, path, size_bytes, timing_exact) \
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6 \
                     WHERE NOT EXISTS (SELECT 1 FROM segments WHERE path = ?4)",
                    rusqlite::params![cam_id, start_ts, end_ts, path, size_bytes, timing_exact],
                ) {
                    Ok(0) => {}
                    Ok(_) => {
                        tracing::info!(cam_id = %cam_id, path = %path, size_bytes, "Segment registered");
                    }
                    Err(error) => {
                        written.not_registered += 1;
                        written.error = Some(error.to_string());
                    }
                }
            }
            Change::Update {
                path,
                size_bytes,
                start_ts,
                end_ts,
                timing_exact,
            } => {
                let _ = tx.execute(
                    "UPDATE segments SET size_bytes = ?1, start_ts = ?2, end_ts = ?3, \
                     timing_exact = ?4 WHERE path = ?5",
                    rusqlite::params![size_bytes, start_ts, end_ts, timing_exact, path],
                );
            }
            Change::Forget { path, invalid } => {
                let removed = tx
                    .execute("DELETE FROM segments WHERE path = ?1", [path])
                    .unwrap_or(0);
                if *invalid && removed > 0 {
                    tracing::warn!(
                        cam_id = %cam_id,
                        path = %path,
                        "Removed invalid recording segment from the playback index"
                    );
                }
            }
            Change::Join { path, end_ts } => {
                let _ = tx.execute(
                    "UPDATE segments SET end_ts = ?1 WHERE path = ?2 AND end_ts < ?1",
                    rusqlite::params![end_ts, path],
                );
            }
        }
    }
    tx.commit()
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

    /// A slow disk must not keep the index from events, bookmarks and playback
    /// (2026-12-14: a recorder with 32 000 files on a busy hard disk answered
    /// one events list in four). The file here is one whose first read does
    /// not return until the test lets it.
    #[cfg(unix)]
    #[test]
    fn the_index_is_free_while_a_slow_file_is_read() {
        let dir = scratch_dir("nw-slow-file");
        let db = segment_db();
        let slow = dir.join("cam-slow_1789659000000_1_00000.mkv");
        assert!(std::process::Command::new("mkfifo")
            .arg(&slow)
            .status()
            .expect("mkfifo")
            .success());
        let scan = {
            let (db, dir) = (Arc::clone(&db), dir.clone());
            std::thread::spawn(move || scan_and_record(&db, &"cam-slow".to_owned(), &dir, 60_000))
        };
        // Returns once the scan has opened the file and waits for its bytes.
        let release = fs::OpenOptions::new()
            .write(true)
            .open(&slow)
            .expect("open the slow file");
        let free = db.try_lock().is_ok();
        let scanning = !scan.is_finished();
        drop(release);
        // The scan may open it again: never left waiting.
        while !scan.is_finished() {
            use std::os::unix::fs::OpenOptionsExt as _;
            let _ = fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&slow);
            std::thread::sleep(Duration::from_millis(5));
        }
        scan.join().expect("scan");
        let _ = fs::remove_dir_all(&dir);
        assert!(scanning, "the scan was still reading");
        assert!(free, "the index was locked while a file was read");
    }

    #[test]
    fn a_finished_file_is_not_looked_at_again() {
        let dir = scratch_dir("nw-finished-once");
        let db = segment_db();
        let path = dir.join("cam-once_1789659000000_1_00000.mkv");
        finished_segment(&path, 0, 60_000.0);
        scan_and_record(&db, &"cam-once".to_owned(), &dir, 60_000);
        let first = indexed_times(&db);
        assert_eq!(first, [(1_789_659_000_000, 1_789_659_060_000)]);
        // Were it opened again, this would drop its row.
        fs::write(&path, b"no longer a recording").expect("overwrite");
        scan_and_record(&db, &"cam-once".to_owned(), &dir, 60_000);
        assert_eq!(indexed_times(&db), first);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A recorder the size of 256 cameras on a 10 TB drive: two million
    /// one-minute files (links to a few, so they take no space) and their
    /// index. How long a pass takes, and how long anything else waits for the
    /// index meanwhile.
    /// `NW_SCALE_DIR=<dir on a disk> cargo test -p nw-backend --lib -- --ignored --nocapture two_million`
    #[test]
    #[ignore = "makes two million files (NW_SCALE_DIR, optionally NW_SCALE_CAMERAS, NW_SCALE_MINUTES)"]
    fn two_million_files_leave_the_index_free() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let number = |name: &str, default: i64| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        let (cameras, minutes) = (
            number("NW_SCALE_CAMERAS", 256),
            number("NW_SCALE_MINUTES", 7_812),
        );
        let base = std::path::PathBuf::from(std::env::var("NW_SCALE_DIR").expect("NW_SCALE_DIR"));
        let dir = base.join(format!("nw-scale-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_millis() as i64;
        let run = now - minutes * 60_000;
        let conn = Connection::open(dir.join("index.db")).expect("open");
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .expect("pragmas");
        crate::db::schema::apply_migrations(&conn).expect("migrations");
        let camera = |n: i64| format!("{n:08x}-0000-4000-8000-000000000000");
        let day = |minute: i64| format!("day-{:03}", minute / 1_440);
        let path = |cam: &str, minute: i64| {
            dir.join(cam)
                .join(day(minute))
                .join(format!("{cam}_{run}_1_{minute:05}.mkv"))
        };
        conn.execute_batch("BEGIN").expect("begin");
        for n in 0..cameras {
            let cam = camera(n);
            let mut source = dir.join("none");
            for minute in 0..minutes {
                let file = path(&cam, minute);
                if minute % 1_440 == 0 {
                    fs::create_dir_all(file.parent().expect("parent")).expect("day folder");
                }
                if minute % 10_000 == 0 {
                    source = dir.join(format!("{cam}-{minute}.source"));
                    finished_segment(&source, 0, 60_000.0);
                }
                fs::hard_link(&source, &file).expect("link");
                conn.prepare_cached(
                    "INSERT INTO segments(camera_id,start_ts,end_ts,path,size_bytes,timing_exact) \
                     VALUES(?1,?2,?3,?4,5000000,1)",
                )
                .expect("prepare")
                .execute(rusqlite::params![
                    cam,
                    run + minute * 60_000,
                    run + (minute + 1) * 60_000,
                    file.to_string_lossy()
                ])
                .expect("row");
                if minute % 10 == 0 {
                    conn.prepare_cached(
                        "INSERT INTO events(ts,end_ts,camera_id,event_type) VALUES(?1,?1+9000,?2,'motion')",
                    )
                    .expect("prepare")
                    .execute(rusqlite::params![run + minute * 60_000, cam])
                    .expect("event");
                }
            }
        }
        conn.execute_batch("COMMIT").expect("commit");
        println!("{} files indexed", cameras * minutes);
        let db = Arc::new(Mutex::new(conn));

        let stop = Arc::new(AtomicBool::new(false));
        let longest = Arc::new(Mutex::new(Duration::ZERO));
        let probe = {
            let (db, stop, longest) = (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&longest));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let asked = std::time::Instant::now();
                    drop(db.lock());
                    let waited = asked.elapsed();
                    let mut longest = longest.lock().expect("longest");
                    *longest = waited.max(*longest);
                    drop(longest);
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let mut worst = Duration::ZERO;
        let mut step = |name: &str, work: &mut dyn FnMut()| {
            *longest.lock().expect("longest") = Duration::ZERO;
            let started = std::time::Instant::now();
            work();
            std::thread::sleep(Duration::from_millis(20));
            let waited = *longest.lock().expect("longest");
            println!(
                "{name}: {:.1} s, longest wait for the index {} ms",
                started.elapsed().as_secs_f64(),
                waited.as_millis()
            );
            worst = worst.max(waited);
        };
        let recent = format!("day-{:03}", (minutes - 1) / 1_440 - 1);
        step("every folder, all known", &mut || {
            for n in 0..cameras {
                scan_camera_tree(&db, &camera(n), &dir.join(camera(n)), 60_000);
            }
        });
        step("the last days, two new files a camera", &mut || {
            for n in 0..cameras {
                let cam = camera(n);
                for minute in [minutes, minutes + 1] {
                    let file = path(&cam, minute);
                    fs::create_dir_all(file.parent().expect("parent")).expect("day folder");
                    finished_segment(&file, (minute * 60_000) as u64, 60_000.0);
                }
                // By name only: the folders were all made just now.
                for entry in fs::read_dir(dir.join(&cam)).expect("days").flatten() {
                    if entry.file_name().to_string_lossy().as_ref() >= recent.as_str() {
                        scan_and_record(&db, &cam, &entry.path(), 60_000);
                    }
                }
            }
        });
        for name in ["events marked, first time", "events marked, again"] {
            step(name, &mut || {
                for n in 0..cameras {
                    assert!(crate::recording::event_retention::refresh(
                        &db,
                        &camera(n),
                        None,
                        5,
                        10,
                        now,
                    ));
                }
            });
        }
        step(
            "drive over its threshold, 1 000 files to delete",
            &mut || {
                let size = fs::metadata(path(&camera(0), 0)).expect("file").len();
                let (total, used) = (1_000_000_000_000u64, 900_000_000_000u64 + size * 1_000);
                let cleanup = crate::recording::quota::enforce_disk_threshold(
                    &db,
                    &dir,
                    90,
                    SystemTime::now() + Duration::from_secs(60),
                    &[],
                    now - 30 * 86_400_000,
                    |_| Some((total, total - used)),
                );
                println!("  {:?}", cleanup.map(|pass| pass.cleanup.deleted));
            },
        );
        // One camera's index lost.
        db.lock()
            .expect("db")
            .execute("DELETE FROM segments WHERE camera_id = ?1", [camera(1)])
            .expect("lose");
        // Whoever waited for that is not this step's.
        std::thread::sleep(Duration::from_millis(100));
        step("one camera indexed anew", &mut || {
            scan_camera_tree(&db, &camera(1), &dir.join(camera(1)), 60_000);
        });
        stop.store(true, Ordering::Relaxed);
        probe.join().expect("probe");
        drop(db);
        let _ = fs::remove_dir_all(&dir);
        assert!(
            worst < Duration::from_secs(1),
            "everything else waited {worst:?} for the index"
        );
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
