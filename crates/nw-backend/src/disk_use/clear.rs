//! Removing the older part of what the user picked: small steps, each short
//! while it holds a database, with a pause after it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{params, Connection};

use super::measure::{exports, rotated_logs, Entry, Source};
use super::{cutoff_ms, Amount, DiskUse, Item};
use crate::plugin_host::history::History;
use crate::recording::proof::index::Reader;

/// Events removed, or relieved of their pictures, in one step.
const EVENTS_A_STEP: usize = 200;
/// Drawings removed in one step.
const DRAWINGS_A_STEP: usize = 1000;
/// Between two steps: longer than a step, so recording and playback come
/// first.
const PAUSE: Duration = Duration::from_millis(25);
/// Before a picture that could not be deleted is tried once more: on Windows
/// a virus scanner or the search index can have it open for a moment.
const SECOND_TRY: Duration = Duration::from_secs(1);

/// Remove what is older than `months` of `items`, and say how it went.
pub(super) fn run(job: &DiskUse, source: &Source, items: &[Item], months: u32) {
    let cutoff = cutoff_ms(crate::events::now_ms(), months);
    let mut problem = None;
    for item in items {
        if job.cancelled() {
            break;
        }
        let result = match item {
            Item::Events => events(job, source, cutoff, true),
            // Gone with their events already.
            Item::Pictures if items.contains(&Item::Events) => Ok(()),
            Item::Pictures => events(job, source, cutoff, false),
            Item::Drawings => source
                .history
                .as_ref()
                .map_or(Ok(()), |history| drawings(job, history, cutoff)),
            Item::Exports => {
                entries(
                    job,
                    exports(&source.places.data.join("exports")),
                    cutoff,
                    remove_export,
                );
                Ok(())
            }
            Item::Logs => {
                entries(job, rotated_logs(&source.places), cutoff, |path| {
                    std::fs::remove_file(path)
                });
                Ok(())
            }
            // Never offered, never done.
            _ => Ok(()),
        };
        if let Err(error) = result {
            tracing::warn!(item = item.key(), %error, "Could not free all the disk space asked for");
            problem = Some(error);
        }
    }
    job.finish(problem);
    if let Some(done) = job.job() {
        tracing::info!(
            months,
            removed = done.done,
            freed_mb = done.freed / (1024 * 1024),
            failed = done.failed,
            cancelled = done.cancelled,
            "Disk space freed"
        );
    }
}

struct Row {
    ts: i64,
    id: i64,
    picture: Option<String>,
}

/// The next events that ended before `cutoff` and are not kept, oldest first,
/// after `(ts, id)`.
fn next_events(
    conn: &Connection,
    cutoff: i64,
    after: (i64, i64),
    pictures_only: bool,
) -> rusqlite::Result<Vec<Row>> {
    let pictures = if pictures_only {
        "AND thumbnail IS NOT NULL"
    } else {
        ""
    };
    conn.prepare_cached(&format!(
        "SELECT ts, id, thumbnail FROM events \
         WHERE ts >= ?1 AND ts < ?3 AND (ts > ?1 OR id > ?2) \
         AND end_ts IS NOT NULL AND end_ts < ?3 AND kept = 0 {pictures} \
         ORDER BY ts, id LIMIT ?4"
    ))?
    .query_map(params![after.0, after.1, cutoff, EVENTS_A_STEP], |row| {
        Ok(Row {
            ts: row.get(0)?,
            id: row.get(1)?,
            picture: row.get(2)?,
        })
    })?
    .collect()
}

/// Remove the listed events (or forget their pictures, unless `whole`); the
/// ids changed. One kept since it was listed is left alone.
fn change(db: &Mutex<Connection>, rows: &[Row], whole: bool) -> rusqlite::Result<HashSet<i64>> {
    let mut conn = db.lock().unwrap_or_else(PoisonError::into_inner);
    let change = conn.transaction()?;
    let mut changed = HashSet::new();
    {
        let mut statement = change.prepare_cached(if whole {
            "DELETE FROM events WHERE id = ?1 AND kept = 0"
        } else {
            "UPDATE events SET thumbnail = NULL WHERE id = ?1 AND kept = 0"
        })?;
        for row in rows {
            if statement.execute([row.id])? > 0 {
                changed.insert(row.id);
            }
        }
    }
    change.commit()?;
    Ok(changed)
}

/// Remove events with their pictures (`whole`), or only the pictures.
fn events(job: &DiskUse, source: &Source, cutoff: i64, whole: bool) -> Result<(), String> {
    let mut left = Vec::new();
    let result = events_and_pictures(job, source, cutoff, whole, &mut left);
    // Their events are gone already: nothing would find them later.
    if !left.is_empty() {
        std::thread::sleep(SECOND_TRY);
    }
    for path in left {
        let (bytes, failed) = remove_file(&path).map_or((0, 1), |bytes| (bytes, 0));
        job.progress(Amount { bytes, count: 0 }, failed);
    }
    result
}

/// The steps of [`events`]; pictures that could not be deleted go to `left`.
fn events_and_pictures(
    job: &DiskUse,
    source: &Source,
    cutoff: i64,
    whole: bool,
    left: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let root = source.places.data.join("events");
    let reader = Reader::of(&source.db);
    let mut after = (i64::MIN, i64::MIN);
    while !job.cancelled() {
        // Listed on a connection of its own; the recording index is held only
        // for the change itself, and the files are deleted with it free.
        let rows = reader.with(|conn| next_events(conn, cutoff, after, !whole))?;
        let Some(last) = rows.last() else {
            return Ok(());
        };
        after = (last.ts, last.id);
        let changed = change(&source.db, &rows, whole).map_err(|error| error.to_string())?;
        let mut amount = Amount::default();
        for row in rows.iter().filter(|row| changed.contains(&row.id)) {
            if whole {
                amount.count += 1;
            }
            // Only a picture's own name is ever deleted.
            let Some(path) = row
                .picture
                .as_deref()
                .and_then(|name| crate::snapshot::picture_in(&root, name).ok())
            else {
                continue;
            };
            amount.count += 1;
            match remove_file(&path) {
                Ok(bytes) => amount.bytes += bytes,
                Err(_) => left.push(path),
            }
        }
        job.progress(amount, 0);
        std::thread::sleep(PAUSE);
    }
    Ok(())
}

/// Delete one file; its size. Already gone is as good.
fn remove_file(path: &Path) -> std::io::Result<u64> {
    let bytes = std::fs::symlink_metadata(path).map_or(0, |meta| meta.len());
    match std::fs::remove_file(path) {
        Ok(()) => Ok(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

fn drawings(job: &DiskUse, history: &Arc<History>, cutoff: i64) -> Result<(), String> {
    let cutoff_us = cutoff.saturating_mul(1000);
    while !job.cancelled() {
        let removed = history
            .remove_older(cutoff_us, DRAWINGS_A_STEP)
            .map_err(|error| error.to_string())?;
        if removed == 0 {
            // Its file keeps its largest size otherwise.
            let freed = history.compact().map_err(|error| error.to_string())?;
            job.progress(
                Amount {
                    bytes: freed,
                    count: 0,
                },
                0,
            );
            return Ok(());
        }
        job.progress(
            Amount {
                bytes: 0,
                count: removed as u64,
            },
            0,
        );
        std::thread::sleep(PAUSE);
    }
    Ok(())
}

/// Remove those of `found` last written before `cutoff`.
fn entries(
    job: &DiskUse,
    found: Vec<Entry>,
    cutoff: i64,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) {
    for entry in found.into_iter().filter(|entry| entry.written_ms < cutoff) {
        if job.cancelled() {
            return;
        }
        match remove(&entry.path) {
            Ok(()) => job.progress(
                Amount {
                    bytes: entry.bytes,
                    count: 1,
                },
                0,
            ),
            Err(error) => {
                tracing::warn!(path = %entry.path.display(), %error, "Could not delete a file to free disk space");
                job.progress(Amount { bytes: 0, count: 1 }, 1);
            }
        }
        std::thread::sleep(PAUSE);
    }
}

/// A clip with what was written beside it, or a whole evidence pack.
fn remove_export(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() {
        return std::fs::remove_dir_all(path);
    }
    std::fs::remove_file(path)?;
    // Only an MP4 clip has them: `clip.mkv` must not take `clip.mp4`'s.
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
    {
        crate::export::signing::remove_signature(path);
        let _ = std::fs::remove_file(path.with_extension("analytics.jsonl"));
    }
    Ok(())
}
