//! Measuring what NeuroWatch keeps: its own folders walked once (never a
//! recording folder), and a few indexed reads of its databases on a
//! connection of their own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension};

use super::{cutoff_ms, Amount, Item, Measured, Places, Usage, MAX_MONTHS};
use crate::plugin_host::history::History;
use crate::recording::proof::index::Reader;

/// Files looked at between two pauses.
const FILES_A_STEP: u32 = 256;
const PAUSE: Duration = Duration::from_millis(2);
/// Folders inside folders looked into, at most (a loop of mounts ends).
const MAX_DEPTH: u32 = 12;
/// Rows whose length stands for the others'.
const SAMPLE: i64 = 1000;
/// What an event or audit row takes besides its text: numbers, its place in
/// the table and in the indexes.
const ROW_EXTRA: u64 = 160;

/// What a measurement or a removal works on (taken under a brief lock).
#[derive(Clone)]
pub struct Source {
    pub places: Places,
    pub db: Arc<Mutex<Connection>>,
    pub history: Option<Arc<History>>,
    /// Indexed bytes of recordings, when the retention forecast has them.
    pub recorded: Option<u64>,
    /// Folders recordings may be in: never walked.
    pub recording_roots: Vec<PathBuf>,
}

/// One file or folder that is removed whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub written_ms: i64,
    pub bytes: u64,
}

fn millis(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(0))
}

/// The last writing of `meta`'s file; without one, now (never old enough).
pub(super) fn written_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .map_or_else(|_| crate::events::now_ms(), millis)
}

/// A log's rotated copy: `<name>.log.<n>`. The log written now never is.
pub fn is_rotated_log(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(log, number)| {
        !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
            && Path::new(log)
                .extension()
                .is_some_and(|extension| extension == "log")
    })
}

/// NeuroWatch's finished exports in its exports folder: clips and evidence
/// packs. Anything else there is left alone.
pub fn exports(dir: &Path) -> Vec<Entry> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        // Of the entry itself: a link is never followed.
        let Ok(meta) = entry.metadata() else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = entry.path();
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let pack = name.starts_with("Evidence_");
        if meta.is_file()
            && (matches!(extension.as_str(), "mp4" | "mkv") || (pack && extension == "zip"))
        {
            found.push(Entry {
                written_ms: written_ms(&meta),
                bytes: meta.len(),
                path,
            });
        } else if meta.is_dir() && pack && path.join(crate::export::pack::layout::CLIPS).is_dir() {
            let mut walk = Walk::default();
            walk.folder(&path, 0, &[], &mut |_, _| {});
            found.push(Entry {
                written_ms: crate::export::pack::layout::last_written(&path)
                    .map_or_else(crate::events::now_ms, millis),
                bytes: walk.bytes,
                path,
            });
        }
    }
    found
}

/// The rotated logs: in the logs folder, and the app's own beside its data.
pub fn rotated_logs(places: &Places) -> Vec<Entry> {
    let app = |name: &str| name.starts_with("neurowatch.log.");
    [
        (places.state.join("logs"), None),
        (places.data.clone(), Some(app)),
    ]
    .into_iter()
    .flat_map(|(dir, only)| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(move |entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                let meta = entry.metadata().ok()?;
                (meta.is_file() && is_rotated_log(name) && only.is_none_or(|only| only(name))).then(
                    || Entry {
                        written_ms: written_ms(&meta),
                        bytes: meta.len(),
                        path: entry.path(),
                    },
                )
            })
    })
    .collect()
}

/// Bytes of a database's pages that hold nothing.
fn empty_bytes(db: &Reader) -> u64 {
    db.with(|conn| {
        let number = |pragma: &str| {
            conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get::<_, u64>(0))
        };
        Ok(number("freelist_count")?.saturating_mul(number("page_size")?))
    })
    .unwrap_or(0)
}

/// A walk of a folder that pauses often.
#[derive(Default)]
struct Walk {
    seen: u32,
    bytes: u64,
}

impl Walk {
    /// Every file under `dir` to `each`; links and `skip` are not followed.
    fn folder(
        &mut self,
        dir: &Path,
        depth: u32,
        skip: &[PathBuf],
        each: &mut dyn FnMut(&Path, &std::fs::Metadata),
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let path = entry.path();
            if meta.is_dir() {
                if !skip.contains(&path) {
                    self.folder(&path, depth + 1, skip, each);
                }
            } else if meta.is_file() {
                self.bytes = self.bytes.saturating_add(meta.len());
                each(&path, &meta);
            }
            self.seen += 1;
            if self.seen.is_multiple_of(FILES_A_STEP) {
                std::thread::sleep(PAUSE);
            }
        }
    }
}

/// The size of the file at `path`. Windows lists a file that is open (a
/// database, a log) with the size it had when it was opened: it is asked for
/// itself there. Not pictures: they are many, and never written to again.
fn size_of(path: &Path, listed: &std::fs::Metadata, kind: Item) -> u64 {
    if cfg!(windows) && kind != Item::Pictures {
        std::fs::metadata(path).map_or(listed.len(), |meta| meta.len())
    } else {
        listed.len()
    }
}

/// Which kind a file of the data or state folder is, by its place there.
fn kind_of(relative: &Path) -> Item {
    let mut parts = relative.components();
    let first = parts
        .next()
        .map(|part| part.as_os_str().to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let inside = parts.next().is_some();
    match first.as_str() {
        "events" if inside => Item::Pictures,
        "exports" if inside => Item::Exports,
        "logs" if inside => Item::Logs,
        "plugins" | "plugin-downloads" if inside => Item::Plugins,
        name if !inside && name.starts_with("neurowatch.db") => Item::Index,
        name if !inside && name.starts_with("overlays.db") => Item::Drawings,
        name if !inside && (name.starts_with("neurowatch.log") || name == "crash.log") => {
            Item::Logs
        }
        _ => Item::Other,
    }
}

/// The start (ms) of the UTC day a picture's folder is named after.
fn day_start_ms(folder: &str) -> Option<i64> {
    let mut parts = folder.splitn(3, '-');
    let year = parts.next()?.parse().ok()?;
    let month = time::Month::try_from(parts.next()?.parse::<u8>().ok()?).ok()?;
    let date = time::Date::from_calendar_date(year, month, parts.next()?.parse().ok()?).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp() * 1000)
}

/// `amounts` (when each was written, and its size) as what is older than
/// each of `cutoffs`, without the empty end.
fn older(amounts: impl IntoIterator<Item = (i64, Amount)>, cutoffs: &[i64]) -> Vec<Amount> {
    let mut older = vec![Amount::default(); cutoffs.len()];
    for (at, amount) in amounts {
        // The cutoffs go back in time: those an amount is older than come first.
        for (sum, _) in older
            .iter_mut()
            .zip(cutoffs)
            .take_while(|(_, cut)| at < **cut)
        {
            sum.add(amount.bytes, amount.count);
        }
    }
    trimmed(older)
}

fn trimmed(mut older: Vec<Amount>) -> Vec<Amount> {
    while older.last() == Some(&Amount::default()) {
        older.pop();
    }
    older
}

fn of_entries(entries: &[Entry], cutoffs: &[i64]) -> Vec<Amount> {
    let amounts = entries.iter().map(|entry| {
        let amount = Amount {
            bytes: entry.bytes,
            count: 1,
        };
        (entry.written_ms, amount)
    });
    older(amounts, cutoffs)
}

fn row_count(db: &Reader, table: &str) -> u64 {
    db.with(|conn| {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get::<_, u64>(0)
        })
    })
    .unwrap_or(0)
}

/// About how many bytes a row of `table` takes: the latest ones' text.
fn row_bytes(db: &Reader, table: &str, text: &[&str]) -> u64 {
    let length = text
        .iter()
        .map(|column| format!("COALESCE(LENGTH({column}), 0)"))
        .collect::<Vec<_>>()
        .join(" + ");
    let sampled = db.with(|conn| {
        conn.query_row(
            &format!(
                "SELECT COALESCE(AVG(size), 0) FROM \
                 (SELECT {length} AS size FROM {table} ORDER BY id DESC LIMIT {SAMPLE})"
            ),
            [],
            |row| row.get::<_, f64>(0),
        )
    });
    sampled.map_or(0, |bytes| bytes.max(0.0) as u64) + ROW_EXTRA
}

/// Events that may be removed and are older than each cutoff. Counted between
/// two cutoffs at a time, on the index of times, until none is older.
fn older_events(db: &Reader, bytes_each: u64, cutoffs: &[i64]) -> Vec<Amount> {
    let before = |from: i64, to: i64| {
        db.with(|conn| {
            conn.prepare_cached("SELECT COUNT(*) FROM events WHERE ts >= ?1 AND ts < ?2")?
                .query_row([from, to], |row| row.get::<_, u64>(0))
        })
        .unwrap_or(0)
    };
    let kept: Vec<i64> = db
        .with(|conn| {
            conn.prepare("SELECT ts FROM events WHERE kept = 1 LIMIT 10000")?
                .query_map([], |row| row.get(0))?
                .collect()
        })
        .unwrap_or_default();
    let oldest = db
        .with(|conn| {
            conn.query_row("SELECT ts FROM events ORDER BY ts LIMIT 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .optional()
        })
        .ok()
        .flatten();
    let Some(oldest) = oldest else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    for (index, to) in cutoffs.iter().enumerate() {
        if *to <= oldest {
            break;
        }
        let from = cutoffs.get(index + 1).copied().unwrap_or(i64::MIN);
        let kept = kept.iter().filter(|ts| from <= **ts && **ts < *to).count();
        parts.push(before(from, *to).saturating_sub(kept as u64));
        std::thread::sleep(PAUSE);
    }
    let mut sum = 0u64;
    let mut older: Vec<Amount> = parts
        .iter()
        .rev()
        .map(|count| {
            sum = sum.saturating_add(*count);
            Amount {
                bytes: sum.saturating_mul(bytes_each),
                count: sum,
            }
        })
        .collect();
    older.reverse();
    trimmed(older)
}

/// Measure everything `source` names.
pub fn measure(source: &Source) -> Measured {
    let now = crate::events::now_ms();
    let cutoffs: Vec<i64> = (0..=MAX_MONTHS).map(|n| cutoff_ms(now, n)).collect();
    let mut sizes: BTreeMap<Item, Amount> = BTreeMap::new();
    // Pictures by the day of their event (their folder), old ones without a
    // folder by when they were saved.
    let mut days: BTreeMap<i64, Amount> = BTreeMap::new();
    let day_ms = 24 * 60 * 60 * 1000;

    let mut walk = Walk::default();
    let mut roots: Vec<(PathBuf, bool)> = Vec::new();
    for (dir, own) in [
        (Some(&source.places.data), true),
        (Some(&source.places.state), true),
        (source.places.config.as_ref(), false),
    ] {
        // One folder under two names (Windows) is walked once.
        let Some(dir) = dir.and_then(|dir| std::fs::canonicalize(dir).ok()) else {
            continue;
        };
        if !roots.iter().any(|(known, _)| dir.starts_with(known)) {
            roots.push((dir, own));
        }
    }
    let mut skip: Vec<PathBuf> = source
        .recording_roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect();
    // One of these folders inside another is walked as itself.
    skip.extend(roots.iter().map(|(root, _)| root.clone()));
    // Recordings kept in one of these folders itself, not in one inside it:
    // only the folders NeuroWatch keeps other things in are looked into.
    for (root, own) in &roots {
        if skip.iter().filter(|dir| *dir == root).count() > 1 {
            for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
                let known =
                    *own && kind_of(&Path::new(&entry.file_name()).join("x")) != Item::Other;
                if !known {
                    skip.push(entry.path());
                }
            }
        }
    }
    for (root, own) in &roots {
        walk.folder(root, 0, &skip, &mut |path, meta| {
            let relative = path.strip_prefix(root).unwrap_or(path);
            let kind = if *own { kind_of(relative) } else { Item::Other };
            sizes
                .entry(kind)
                .or_default()
                .add(size_of(path, meta, kind), 1);
            if kind == Item::Pictures {
                let folder = relative
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str());
                let at = folder.and_then(day_start_ms).map_or_else(
                    || written_ms(meta),
                    // Older than a cutoff only when its whole day is.
                    |start| start + day_ms - 1,
                );
                days.entry(at).or_default().add(meta.len(), 1);
            }
        });
    }

    let reader = Reader::of(&source.db);
    let event_bytes = row_bytes(
        &reader,
        "events",
        &[
            "detail",
            "metadata",
            "zones",
            "bbox",
            "topic",
            "detection",
            "thumbnail",
        ],
    );
    let events = row_count(&reader, "events");
    let audit = row_count(&reader, "audit_log");
    let audit_bytes = row_bytes(&reader, "audit_log", &["details", "target"]);
    let index = sizes.get(&Item::Index).copied().unwrap_or_default().bytes;
    // They share the index's file: never more than it holds.
    let index_empty = empty_bytes(&reader).min(index);
    let in_index = |count: u64, each: u64, left: u64| Amount {
        bytes: count.saturating_mul(each).min(left),
        count,
    };
    let events = in_index(events, event_bytes, index - index_empty);
    let audit = in_index(audit, audit_bytes, index - index_empty - events.bytes);
    let segments = Amount {
        bytes: index - events.bytes - audit.bytes,
        count: 0,
    };

    let exported = exports(&source.places.data.join("exports"));
    let logs = rotated_logs(&source.places);
    let (drawings, drawings_empty) = source
        .history
        .as_ref()
        .and_then(|history| history.older_than(&cutoffs).ok())
        .unwrap_or_default();
    let drawings = trimmed(
        drawings
            .into_iter()
            .map(|(bytes, count)| Amount { bytes, count })
            .collect(),
    );

    let mut items: Vec<(Item, Usage)> = Item::ALL
        .into_iter()
        .map(|item| {
            let walked = || Some(sizes.get(&item).copied().unwrap_or_default());
            let (total, older) = match item {
                Item::Recordings => (
                    source.recorded.map(|bytes| Amount { bytes, count: 0 }),
                    Vec::new(),
                ),
                Item::Index => (Some(segments), Vec::new()),
                Item::Events => (Some(events), older_events(&reader, event_bytes, &cutoffs)),
                Item::Audit => (Some(audit), Vec::new()),
                Item::Pictures => (
                    walked(),
                    older(days.iter().map(|(at, amount)| (*at, *amount)), &cutoffs),
                ),
                Item::Drawings => (walked(), drawings.clone()),
                Item::Exports => (walked(), of_entries(&exported, &cutoffs)),
                Item::Logs => (walked(), of_entries(&logs, &cutoffs)),
                Item::Plugins | Item::Other => (walked(), Vec::new()),
            };
            let reusable = match item {
                Item::Index => index_empty,
                Item::Drawings => drawings_empty.min(total.map_or(0, |total| total.bytes)),
                _ => 0,
            };
            (
                item,
                Usage {
                    total,
                    older,
                    reusable,
                },
            )
        })
        .collect();
    // Largest first; what is not known yet (recordings) before all.
    items.sort_by_key(|(_, usage)| {
        std::cmp::Reverse(usage.total.map_or(u64::MAX, |total| total.bytes))
    });
    Measured {
        at_ms: crate::events::now_ms(),
        items,
    }
}
