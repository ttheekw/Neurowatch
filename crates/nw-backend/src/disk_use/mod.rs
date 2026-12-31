//! Disk space: what NeuroWatch keeps on this computer, by kind, and removing
//! the older part of what is not a recording (Settings → Disk Space).
//!
//! **Out of the way.** Nothing is measured until someone looks: the page gets
//! the last measurement at once, and one older than [`STALE_MS`] starts a new
//! one on a thread of its own ([`measure`]). Recordings are never walked;
//! their size is what the retention forecast added up from the index. Removal
//! ([`clear`]) runs one job at a time, on its own thread, in small steps with
//! pauses, so the recording index is free again after each step.
//!
//! **What is never removed:** recordings, kept bookmarks and their pictures,
//! events still open, anything from the last [`KEEP_LAST_MS`] (footage kept
//! for its events is marked from recent ones), the audit log, settings, and
//! any file NeuroWatch does not know as its own.

pub mod clear;
pub mod measure;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};

/// A measurement older than this is made again when someone looks.
pub const STALE_MS: i64 = 10 * 60 * 1000;
/// Asked for again (the refresh button) sooner than this, the last one stays.
const SPACING_MS: i64 = 10 * 1000;
/// Never removed: whatever is newer than this, "everything" included.
pub const KEEP_LAST_MS: i64 = 24 * 60 * 60 * 1000;
/// The longest age that can be asked for: ten years.
pub const MAX_MONTHS: u32 = 120;

/// A kind of data NeuroWatch keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Item {
    Recordings,
    /// The recording index: the list of recordings.
    Index,
    Events,
    Pictures,
    Drawings,
    Exports,
    Logs,
    Audit,
    /// Plugins' files, such as detection models.
    Plugins,
    /// Settings and everything else.
    Other,
}

impl Item {
    pub const ALL: [Self; 10] = [
        Self::Recordings,
        Self::Index,
        Self::Events,
        Self::Pictures,
        Self::Drawings,
        Self::Exports,
        Self::Logs,
        Self::Audit,
        Self::Plugins,
        Self::Other,
    ];
    /// What the user may remove, in the order it is done.
    pub const CLEARABLE: [Self; 5] = [
        Self::Events,
        Self::Pictures,
        Self::Drawings,
        Self::Exports,
        Self::Logs,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Recordings => "recordings",
            Self::Index => "index",
            Self::Events => "events",
            Self::Pictures => "pictures",
            Self::Drawings => "drawings",
            Self::Exports => "exports",
            Self::Logs => "logs",
            Self::Audit => "audit",
            Self::Plugins => "plugins",
            Self::Other => "other",
        }
    }

    pub fn clearable(self) -> bool {
        Self::CLEARABLE.contains(&self)
    }

    /// The clearable item named `key`.
    pub fn parse_clearable(key: &str) -> Option<Self> {
        Self::CLEARABLE.into_iter().find(|item| item.key() == key)
    }
}

/// Bytes and how many things (events, files) they are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Amount {
    pub bytes: u64,
    pub count: u64,
}

impl Amount {
    fn add(&mut self, bytes: u64, count: u64) {
        self.bytes = self.bytes.saturating_add(bytes);
        self.count = self.count.saturating_add(count);
    }
}

/// One kind's size, and what removing its older part would free.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    /// None: not known yet (recordings, before the first forecast).
    pub total: Option<Amount>,
    /// `older[n]`: what is older than `n` months; `older[0]` everything that
    /// may be removed. Shorter than asked: nothing is that old.
    pub older: Vec<Amount>,
    /// Bytes of `total` that are empty room inside a database file, used
    /// again before the file grows.
    pub reusable: u64,
}

/// A finished measurement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Measured {
    pub at_ms: i64,
    pub items: Vec<(Item, Usage)>,
}

impl Measured {
    pub fn usage(&self, item: Item) -> Option<&Usage> {
        self.items
            .iter()
            .find_map(|(of, usage)| (*of == item).then_some(usage))
    }
}

/// Where NeuroWatch keeps its files (tests: folders of their own).
#[derive(Debug, Clone)]
pub struct Places {
    /// `<local data dir>/neurowatch`: the databases, `events`, `exports`.
    pub data: PathBuf,
    /// The state folder: `logs`, `plugins`. On Windows the same as `data`.
    pub state: PathBuf,
    /// The settings folder.
    pub config: Option<PathBuf>,
}

impl Places {
    /// The recorder's own folders. The settings folder is `config_path`'s
    /// only when it is NeuroWatch's: a settings file kept somewhere else says
    /// nothing about what lies beside it.
    #[cfg(not(test))]
    pub fn of_recorder(config_path: &std::path::Path) -> Self {
        let data = crate::events::events_dir()
            .parent()
            .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
        let config = config_path
            .parent()
            .filter(|dir| {
                dir.file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("neurowatch"))
            })
            .map(std::path::Path::to_path_buf);
        Self {
            data,
            state: crate::logging::state_dir(),
            config,
        }
    }

    /// In tests: folders beside the test's settings file, never the user's.
    #[cfg(test)]
    pub fn of_recorder(config_path: &std::path::Path) -> Self {
        let base = config_path.with_extension("places");
        Self {
            data: base.join("data"),
            state: base.join("state"),
            config: None,
        }
    }
}

/// How a removal is going, or how the last one went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub running: bool,
    pub cancelled: bool,
    pub items: Vec<Item>,
    pub months: u32,
    /// Things gone through, and about how many there were to begin with.
    pub done: u64,
    pub expected: u64,
    /// Bytes given back to the drive. Room made inside the recording index
    /// is not among them: that file is made smaller at a start.
    pub freed: u64,
    /// Files that could not be deleted.
    pub failed: u64,
    pub error: Option<String>,
    pub finished_ms: Option<i64>,
}

/// The latest measurement and the removal under way, shared by the requests
/// and their threads.
#[derive(Debug, Default)]
pub struct DiskUse {
    latest: Mutex<Option<Arc<Measured>>>,
    measuring: AtomicBool,
    job: Mutex<Option<Job>>,
    cancel: AtomicBool,
}

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clears [`DiskUse::measuring`] however a measurement ends.
struct Measuring(Arc<DiskUse>);

impl Drop for Measuring {
    fn drop(&mut self) {
        self.0.measuring.store(false, Ordering::SeqCst);
    }
}

impl DiskUse {
    pub fn latest(&self) -> Option<Arc<Measured>> {
        held(&self.latest).clone()
    }

    pub fn job(&self) -> Option<Job> {
        held(&self.job).clone()
    }

    fn running(&self) -> bool {
        held(&self.job).as_ref().is_some_and(|job| job.running)
    }

    /// Whether a new measurement should start: the last is `STALE_MS` old,
    /// or `SPACING_MS` when it was `asked` for. Not while one runs, nor while
    /// things are being removed (one follows the removal).
    fn wants_measuring(&self, now_ms: i64, asked: bool) -> bool {
        let spacing = if asked { SPACING_MS } else { STALE_MS };
        !self.measuring.load(Ordering::SeqCst)
            && !self.running()
            && self
                .latest()
                .is_none_or(|last| (now_ms - last.at_ms).abs() >= spacing)
    }

    /// Measure on a thread of its own, unless the last one still serves.
    /// `source` is only asked for what it needs when one starts.
    pub fn measure_if_due(self: &Arc<Self>, source: impl FnOnce() -> measure::Source, asked: bool) {
        if self.wants_measuring(crate::events::now_ms(), asked) {
            self.measure_on_thread(source());
        }
    }

    fn measure_on_thread(self: &Arc<Self>, source: measure::Source) {
        if self.measuring.swap(true, Ordering::SeqCst) {
            return;
        }
        // From here `measuring` is cleared whatever happens.
        let guard = Measuring(Arc::clone(self));
        let spawned = std::thread::Builder::new()
            .name("nw-disk-use".into())
            .spawn(move || {
                let measured = Arc::new(measure::measure(&source));
                *held(&guard.0.latest) = Some(measured);
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "Disk space could not be measured");
        }
    }

    /// Start removing what is older than `months` (0: everything but the
    /// last day) of `items`. An error when a removal already runs.
    pub fn start(
        self: &Arc<Self>,
        source: measure::Source,
        items: &[Item],
        months: u32,
    ) -> Result<(), String> {
        let items = with_dependents(items);
        let expected = self.latest().map_or(0, |last| {
            items
                .iter()
                .filter_map(|item| last.usage(*item)?.older.get(months as usize))
                .map(|amount| amount.count)
                .sum()
        });
        {
            let mut job = held(&self.job);
            if job.as_ref().is_some_and(|job| job.running) {
                return Err("NeuroWatch is already freeing disk space".into());
            }
            self.cancel.store(false, Ordering::SeqCst);
            *job = Some(Job {
                running: true,
                cancelled: false,
                items: items.clone(),
                months,
                done: 0,
                expected,
                freed: 0,
                failed: 0,
                error: None,
                finished_ms: None,
            });
        }
        let this = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("nw-disk-clear".into())
            .spawn(move || {
                let guard = Clearing(Arc::clone(&this));
                clear::run(&this, &source, &items, months);
                drop(guard);
                // What the page shows next.
                this.measure_on_thread(source);
            });
        spawned.map(|_| ()).map_err(|error| {
            self.finish(Some(error.to_string()));
            "NeuroWatch could not start freeing disk space".into()
        })
    }

    /// Ask the running removal to stop after its current step.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Count `amount` as gone through, and `failed` files left behind.
    pub(crate) fn progress(&self, amount: Amount, failed: u64) {
        if let Some(job) = held(&self.job).as_mut() {
            job.done = job.done.saturating_add(amount.count);
            job.freed = job.freed.saturating_add(amount.bytes);
            job.failed = job.failed.saturating_add(failed);
        }
    }

    pub(crate) fn finish(&self, error: Option<String>) {
        if let Some(job) = held(&self.job).as_mut().filter(|job| job.running) {
            job.running = false;
            job.cancelled = self.cancelled();
            job.error = error;
            job.finished_ms = Some(crate::events::now_ms());
        }
    }

    /// What `disk_use.get` answers.
    pub fn to_json(&self) -> Value {
        let latest = self.latest();
        let items: Vec<Value> = latest
            .iter()
            .flat_map(|last| &last.items)
            .map(|(item, usage)| {
                json!({
                    "key": item.key(),
                    "bytes": usage.total.map(|total| total.bytes),
                    "count": usage.total.map(|total| total.count),
                    "clearable": item.clearable(),
                    "reusable_bytes": usage.reusable,
                    "older": usage.older.iter()
                        .map(|amount| json!([amount.bytes, amount.count]))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        json!({
            "measured_at_ms": latest.as_ref().map(|last| last.at_ms),
            "measuring": self.measuring.load(Ordering::SeqCst),
            "max_months": MAX_MONTHS,
            "items": items,
            "job": self.job().map(|job| json!({
                "running": job.running,
                "cancelled": job.cancelled,
                "items": job.items.iter().map(|item| item.key()).collect::<Vec<_>>(),
                "older_than_months": job.months,
                "done": job.done,
                "expected": job.expected.max(job.done),
                "freed_bytes": job.freed,
                "failed": job.failed,
                "error": job.error,
                "finished_at_ms": job.finished_ms,
            })),
        })
    }
}

/// Ends the job as failed if its thread does (a panic): the page must never
/// show one that runs for ever, and the next one must be able to start.
struct Clearing(Arc<DiskUse>);

impl Drop for Clearing {
    fn drop(&mut self) {
        self.0
            .finish(Some("Freeing disk space stopped unexpectedly".into()));
    }
}

/// `items` once each, in the order they are done. Events take their pictures
/// with them: a picture without its event could never be found again.
fn with_dependents(items: &[Item]) -> Vec<Item> {
    Item::CLEARABLE
        .into_iter()
        .filter(|item| {
            items.contains(item) || (*item == Item::Pictures && items.contains(&Item::Events))
        })
        .collect()
}

/// The moment `months` calendar months before `now_ms` in the recorder's
/// time zone (31 March less one month: 28 or 29 February), or
/// [`KEEP_LAST_MS`] before it for 0.
pub fn cutoff_ms(now_ms: i64, months: u32) -> i64 {
    if months == 0 {
        return now_ms - KEEP_LAST_MS;
    }
    let Ok(now) = time::OffsetDateTime::from_unix_timestamp(now_ms.div_euclid(1000)) else {
        return i64::MIN;
    };
    let local = crate::local_time::local(now);
    let index =
        i64::from(local.year()) * 12 + i64::from(u8::from(local.month())) - 1 - i64::from(months);
    let year = i32::try_from(index.div_euclid(12)).unwrap_or(1970);
    let month = u8::try_from(index.rem_euclid(12) + 1)
        .ok()
        .and_then(|month| time::Month::try_from(month).ok())
        .unwrap_or(time::Month::January);
    let day = local.day().min(month.length(year));
    time::Date::from_calendar_date(year, month, day).map_or(i64::MIN, |date| {
        local.replace_date(date).unix_timestamp() * 1000 + now_ms.rem_euclid(1000)
    })
}
