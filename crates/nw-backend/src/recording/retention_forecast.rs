//! Retention forecast: how many days of footage the recorder keeps, how many
//! it will keep at the current daily write rate, when the drive fills, and,
//! against an optional target, a plain warning with the measured reasons.
//!
//! **Read only, and out of the way.** Nothing here deletes, moves or changes
//! a recording, an index row or a cleanup decision; retention and quotas work
//! exactly as before. A background task ([`run`]) measures every
//! [`REFRESH`] (first a minute after start): aggregate queries on the
//! recording index, each under a short hold of the database lock (one camera
//! at a time, the lock let go in between), a `statvfs` per recording
//! location through the storage guard's time limit (a hanging network share
//! cannot stall it), and no walk of any folder. Files that are not
//! NeuroWatch recordings are measured cheaply: drive used bytes less indexed
//! recording bytes. The whole measurement has [`COMPUTE_TIMEOUT`]; a run
//! that fails or takes too long keeps the previous forecast, and one still
//! running is never started twice. `storage.retention_forecast` only reads
//! the cached forecast (applying the current targets is a few comparisons).
//!
//! **Several drives.** Recording drives of the pool, cameras' own folders on
//! other drives, the failover folder and the archive are measured per
//! physical drive (two folders on one drive count once); see
//! [`model`] for how capacity, groups, quotas and the archive are combined.
//!
//! **Target warning event.** When a retention target is not met, a
//! `recording_warning` system event (the existing type, so every client,
//! alert rule, MQTT and cloud notice already knows it; adding a new type
//! would leave older clients unable to name it) is started with the warning
//! as its detail, for the whole recorder (no camera) or the camera. It ends
//! when the target is met again, and the same scope is not raised again
//! within [`EVENT_COOLDOWN_MS`] of its last start, so a value hovering
//! around the target never floods alerts.

pub mod model;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nw_core::event::{EventKind, EventSource};
use serde_json::{json, Value};
use tokio::sync::{broadcast, RwLock};

use crate::app_state::{expand_user_path, AppState};
use crate::events::{EventHub, NewEvent};
use model::{
    ArchiveFacts, CameraFacts, DayGrid, DriveFacts, Facts, Forecast, Scope, Targets, DAY_BUCKETS,
    DAY_MS, GIB,
};

/// How often the forecast is measured again.
pub const REFRESH: Duration = Duration::from_secs(300);
/// The first measurement waits this long after the recorder starts.
const FIRST_AFTER: Duration = Duration::from_secs(60);
/// A measurement taking longer is given up (the previous forecast stays).
pub const COMPUTE_TIMEOUT: Duration = Duration::from_secs(120);
/// A scope's warning event is not started again sooner than this after its
/// last start.
pub const EVENT_COOLDOWN_MS: i64 = DAY_MS;
/// Kept bookmarks looked at (they are few; this only bounds the work).
const MAX_KEPT_BOOKMARKS: i64 = 10_000;

/// The latest forecast, shared by the background task and the IPC method.
#[derive(Debug, Default)]
pub struct ForecastCache {
    latest: std::sync::RwLock<Option<Arc<Forecast>>>,
    /// A measurement is running (possibly past its timeout).
    busy: AtomicBool,
}

impl ForecastCache {
    /// The latest forecast, if one was made.
    pub fn get(&self) -> Option<Arc<Forecast>> {
        match self.latest.read() {
            Ok(latest) => latest.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn set(&self, forecast: Forecast) {
        let forecast = Some(Arc::new(forecast));
        match self.latest.write() {
            Ok(mut latest) => *latest = forecast,
            Err(poisoned) => *poisoned.into_inner() = forecast,
        }
    }
}

/// Clears [`ForecastCache::busy`] when a measurement ends, however it ends.
struct Running(Arc<ForecastCache>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

/// What a recording location is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Recording,
    Failover,
    Archive,
}

#[derive(Debug, Clone)]
struct Location {
    root: PathBuf,
    kind: Kind,
    /// Its `(total, available)` from the drive pool's last check, if any.
    cached: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
struct CameraInput {
    id: String,
    name: String,
    quota_bytes: Option<u64>,
    /// The locations it records to (the pool's drives, or its own folder).
    roots: Vec<PathBuf>,
    event_trimmed: bool,
}

/// Everything read from the recorder's state for one measurement (taken
/// under a brief read lock, no I/O).
pub struct Inputs {
    now_ms: i64,
    threshold_percent: u8,
    cameras: Vec<CameraInput>,
    locations: Vec<Location>,
    stuck: HashSet<PathBuf>,
    archive: Option<(PathBuf, u32, Option<u64>)>,
    db: Arc<Mutex<rusqlite::Connection>>,
    guard: Arc<crate::storage_guard::StorageGuard>,
}

impl Inputs {
    pub fn from_state(st: &AppState, now_ms: i64) -> Self {
        let ready = |root: &Path| st.storage.is_ready(root);
        let cached = |root: &Path| {
            st.pool_drives
                .iter()
                .find(|drive| drive.root == root)
                .and_then(|drive| drive.space)
        };
        let mut locations: Vec<Location> = Vec::new();
        let add = |root: PathBuf, kind: Kind, locations: &mut Vec<Location>| {
            if ready(&root) && !locations.iter().any(|known| known.root == root) {
                locations.push(Location {
                    cached: cached(&root),
                    root,
                    kind,
                });
            }
        };
        let pool = st.pool_roots();
        for root in &pool {
            add(root.clone(), Kind::Recording, &mut locations);
        }
        let cameras = st
            .config
            .cameras
            .iter()
            .map(|cam| {
                let roots = if st.records_to_pool(cam) {
                    pool.clone()
                } else {
                    let own = st.camera_storage_root(cam);
                    add(own.clone(), Kind::Recording, &mut locations);
                    vec![own]
                };
                CameraInput {
                    id: cam.id.clone(),
                    name: cam.name.clone(),
                    quota_bytes: cam
                        .recording
                        .local
                        .quota_gb
                        .filter(|gb| *gb > 0)
                        .map(|gb| u64::from(gb) * GIB),
                    roots,
                    event_trimmed: st.event_retention_since(&cam.id).is_some(),
                }
            })
            .collect();
        if let Some(root) = st.failover_root() {
            add(root, Kind::Failover, &mut locations);
        }
        let archive_config = &st.config.recording.archive;
        let archive =
            (archive_config.enabled && !archive_config.path.trim().is_empty()).then(|| {
                let root = expand_user_path(&archive_config.path);
                add(root.clone(), Kind::Archive, &mut locations);
                (
                    root,
                    archive_config.after_days,
                    archive_config.quota_gb.map(|gb| u64::from(gb) * GIB),
                )
            });
        Self {
            now_ms,
            threshold_percent: st.config.recording.disk_threshold_percent,
            cameras,
            locations,
            stuck: st.cleanup_stuck.clone(),
            archive,
            db: Arc::clone(&st.db),
            guard: Arc::clone(&st.storage),
        }
    }
}

/// The recorder's UTC offset at `ms` (`crate::local_time`), in seconds.
pub fn recorder_offset_secs(ms: i64) -> i64 {
    let at = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    crate::local_time::offset_at(at).map_or(0, |offset| i64::from(offset.whole_seconds()))
}

/// Which physical drive `root` is on.
#[cfg(unix)]
fn drive_id(root: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(root)
        .ok()
        .map(|meta| format!("dev:{}", meta.dev()))
}

/// Which volume `root` is on (`C:`, `\\server\share`).
#[cfg(not(unix))]
fn drive_id(root: &Path) -> Option<String> {
    match root.components().next()? {
        std::path::Component::Prefix(prefix) => Some(format!(
            "vol:{}",
            prefix.as_os_str().to_string_lossy().to_lowercase()
        )),
        _ => None,
    }
}

/// Bytes of indexed recordings under `root` (a range of the path index).
fn indexed_bytes_under(db: &Mutex<rusqlite::Connection>, root: &Path) -> u64 {
    let separator = std::path::MAIN_SEPARATOR;
    let base = root.to_string_lossy();
    let base = base.trim_end_matches(separator);
    let low = format!("{base}{separator}");
    let high = format!("{base}{}", char::from(separator as u8 + 1));
    let Ok(conn) = db.lock() else { return 0 };
    conn.query_row(
        "SELECT COALESCE(SUM(size_bytes), 0) FROM segments \
         WHERE path >= ?1 AND path < ?2 AND local_deleted = 0",
        rusqlite::params![low, high],
        |row| row.get::<_, i64>(0),
    )
    .map(|bytes| u64::try_from(bytes).unwrap_or(0))
    .unwrap_or(0)
}

/// One camera's index facts: oldest recording, bytes per tier, bytes per
/// local day. One short hold of the lock, every query on an index.
fn camera_index_facts(
    db: &Mutex<rusqlite::Connection>,
    camera: &str,
    grid: &DayGrid,
) -> (Option<i64>, u64, u64, Vec<u64>) {
    let Ok(conn) = db.lock() else {
        return (None, 0, 0, Vec::new());
    };
    let oldest = conn
        .query_row(
            "SELECT start_ts FROM segments WHERE camera_id = ?1 AND local_deleted = 0 \
             ORDER BY start_ts ASC LIMIT 1",
            [camera],
            |row| row.get::<_, i64>(0),
        )
        .ok();
    let mut local = 0u64;
    let mut archive = 0u64;
    if let Ok(mut statement) = conn.prepare_cached(
        "SELECT tier, COALESCE(SUM(size_bytes), 0) FROM segments \
         WHERE camera_id = ?1 AND local_deleted = 0 GROUP BY tier",
    ) {
        if let Ok(rows) = statement.query_map([camera], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        }) {
            for (tier, bytes) in rows.flatten() {
                let bytes = u64::try_from(bytes).unwrap_or(0);
                if tier == crate::recording::quota::ARCHIVE_TIER {
                    archive = archive.saturating_add(bytes);
                } else {
                    local = local.saturating_add(bytes);
                }
            }
        }
    }
    let mut days = Vec::with_capacity(grid.starts.len());
    if let Ok(mut statement) = conn.prepare_cached(
        "SELECT COALESCE(SUM(size_bytes), 0) FROM segments \
         WHERE camera_id = ?1 AND start_ts >= ?2 AND start_ts < ?3 AND local_deleted = 0",
    ) {
        let mut end = i64::MAX;
        for start in &grid.starts {
            let bytes = statement
                .query_row(rusqlite::params![camera, start, end], |row| {
                    row.get::<_, i64>(0)
                })
                .map(|bytes| u64::try_from(bytes).unwrap_or(0))
                .unwrap_or(0);
            days.push(bytes);
            end = *start;
        }
    }
    (oldest, local, archive, days)
}

/// Bytes of each camera's recordings a kept bookmark protects (the rule of
/// `recording::NOT_KEPT`; recordings overlapping several bookmarks count
/// once). A recording is assumed to be shorter than a day, which lets each
/// bookmark read a short range of the camera index.
fn kept_bytes(db: &Mutex<rusqlite::Connection>, cameras: &[String]) -> HashMap<String, u64> {
    let bookmarks: Vec<(Option<String>, i64, i64)> = {
        let Ok(conn) = db.lock() else {
            return HashMap::new();
        };
        let Ok(mut statement) = conn.prepare(
            "SELECT camera_id, ts, COALESCE(end_ts, ts) FROM events \
             WHERE kept = 1 AND event_type = 'bookmark' ORDER BY ts LIMIT ?1",
        ) else {
            return HashMap::new();
        };
        statement
            .query_map([MAX_KEPT_BOOKMARKS], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    let mut seen: HashMap<String, HashSet<i64>> = HashMap::new();
    let mut bytes: HashMap<String, u64> = HashMap::new();
    for (camera, start, end) in bookmarks {
        let low = start - crate::recording::KEPT_PAD_MS;
        let high = end + crate::recording::KEPT_PAD_MS;
        let covered: Vec<&String> = match &camera {
            Some(id) => cameras.iter().filter(|known| *known == id).collect(),
            None => cameras.iter().collect(),
        };
        let Ok(conn) = db.lock() else { break };
        let Ok(mut statement) = conn.prepare_cached(
            "SELECT id, COALESCE(size_bytes, 0) FROM segments \
             WHERE camera_id = ?1 AND local_deleted = 0 AND start_ts < ?3 AND start_ts > ?2 - 86400000 \
               AND COALESCE(end_ts, start_ts + 86400000) > ?2",
        ) else {
            break;
        };
        for id in covered {
            let Ok(rows) = statement.query_map(rusqlite::params![id, low, high], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            }) else {
                continue;
            };
            let seen = seen.entry(id.clone()).or_default();
            let total = bytes.entry(id.clone()).or_default();
            for (segment, size) in rows.flatten() {
                if seen.insert(segment) {
                    *total = total.saturating_add(u64::try_from(size).unwrap_or(0));
                }
            }
        }
    }
    bytes
}

/// A location's `(total, available)` bytes and the drive it is on, when
/// known.
type Measured = ((u64, u64), Option<String>);

/// Measure everything a forecast needs (blocking: run off the async
/// runtime). `space` reads a location's `(total, available)` and its drive
/// (time-limited in production).
fn measure_with(
    inputs: &Inputs,
    space: &dyn Fn(&Path) -> Option<Measured>,
    offset_secs: &dyn Fn(i64) -> i64,
) -> Facts {
    let threshold = inputs.threshold_percent;
    // Each measured location on its drive.
    let mut drives: Vec<DriveFacts> = Vec::new();
    let mut drive_keys: Vec<String> = Vec::new();
    let mut drive_roots: Vec<Vec<PathBuf>> = Vec::new();
    let mut location_drive: HashMap<PathBuf, usize> = HashMap::new();
    for location in &inputs.locations {
        let measured = space(&location.root).or_else(|| location.cached.map(|space| (space, None)));
        let Some(((total, available), id)) = measured else {
            continue;
        };
        let key = id.unwrap_or_else(|| format!("path:{}", location.root.display()));
        let index = match drive_keys.iter().position(|known| *known == key) {
            Some(index) => index,
            None => {
                drive_keys.push(key);
                drives.push(DriveFacts {
                    total,
                    available,
                    ..DriveFacts::default()
                });
                drive_roots.push(Vec::new());
                drives.len() - 1
            }
        };
        if let (Some(drive), Some(roots)) = (drives.get_mut(index), drive_roots.get_mut(index)) {
            drive
                .paths
                .push(location.root.to_string_lossy().into_owned());
            drive.stuck |= inputs.stuck.contains(&location.root);
            roots.push(location.root.clone());
        }
        location_drive.insert(location.root.clone(), index);
    }
    // NeuroWatch's bytes on each drive; a folder inside another is counted
    // with it.
    for (drive, roots) in drives.iter_mut().zip(&drive_roots) {
        drive.recorded = roots
            .iter()
            .filter(|root| {
                !roots
                    .iter()
                    .any(|other| other != *root && root.starts_with(other))
            })
            .map(|root| indexed_bytes_under(&inputs.db, root))
            .sum();
    }

    // Drive groups: cameras sharing a recording drive are projected together.
    let recording_drive = |root: &PathBuf| -> Option<usize> {
        inputs
            .locations
            .iter()
            .any(|location| location.root == *root && location.kind == Kind::Recording)
            .then(|| location_drive.get(root).copied())
            .flatten()
    };
    let mut parent: Vec<usize> = (0..drives.len()).collect();
    fn find(parent: &mut [usize], mut at: usize) -> usize {
        while let Some(&up) = parent.get(at) {
            if up == at {
                break;
            }
            at = up;
        }
        at
    }
    let camera_drives: Vec<Vec<usize>> = inputs
        .cameras
        .iter()
        .map(|camera| {
            let mut found: Vec<usize> = camera.roots.iter().filter_map(recording_drive).collect();
            found.sort_unstable();
            found.dedup();
            found
        })
        .collect();
    for found in &camera_drives {
        if let Some((&first, rest)) = found.split_first() {
            for &other in rest {
                let (a, b) = (find(&mut parent, first), find(&mut parent, other));
                if let Some(slot) = parent.get_mut(b) {
                    *slot = a;
                }
            }
        }
    }
    let mut group_of_root: BTreeMap<usize, usize> = BTreeMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut group_for = |drive: usize, groups: &mut Vec<Vec<usize>>| -> usize {
        let root = find(&mut parent, drive);
        *group_of_root.entry(root).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        })
    };
    let mut camera_group: Vec<Option<usize>> = Vec::new();
    for found in &camera_drives {
        let mut group = None;
        for &drive in found {
            let index = group_for(drive, &mut groups);
            if let Some(members) = groups.get_mut(index) {
                if !members.contains(&drive) {
                    members.push(drive);
                }
            }
            group = Some(index);
        }
        camera_group.push(group);
    }
    for members in &mut groups {
        members.sort_unstable();
    }

    // Each camera's index facts, one camera at a time.
    let grid = DayGrid::new(inputs.now_ms, DAY_BUCKETS, offset_secs);
    let ids: Vec<String> = inputs
        .cameras
        .iter()
        .map(|camera| camera.id.clone())
        .collect();
    let kept = kept_bytes(&inputs.db, &ids);
    let cameras: Vec<CameraFacts> = inputs
        .cameras
        .iter()
        .zip(camera_group)
        .map(|(camera, group)| {
            let (oldest_ms, local_bytes, archive_bytes, days) =
                camera_index_facts(&inputs.db, &camera.id, &grid);
            // Low priority: let the recorder's own work have the lock.
            std::thread::yield_now();
            CameraFacts {
                id: camera.id.clone(),
                name: camera.name.clone(),
                oldest_ms,
                local_bytes,
                archive_bytes,
                days,
                kept_bytes: kept.get(&camera.id).copied().unwrap_or(0),
                quota_bytes: camera.quota_bytes,
                event_trimmed: camera.event_trimmed,
                group,
            }
        })
        .collect();

    let archive = inputs
        .archive
        .as_ref()
        .and_then(|(root, after_days, quota)| {
            let drive = location_drive.get(root).copied();
            let shared_drive =
                drive.is_some_and(|drive| groups.iter().flatten().any(|d| *d == drive));
            let drive_capacity = drive
                .and_then(|drive| drives.get(drive))
                .map(|drive| drive.capacity(threshold));
            let capacity = match (*quota, drive_capacity) {
                (Some(quota), Some(drive)) => Some(quota.min(drive)),
                (quota, drive) => quota.or(drive),
            }?;
            Some(ArchiveFacts {
                after_days: *after_days,
                capacity,
                bytes: cameras.iter().map(|camera| camera.archive_bytes).sum(),
                shared_drive,
            })
        });

    Facts {
        now_ms: inputs.now_ms,
        threshold_percent: threshold,
        grid,
        cameras,
        groups,
        drives,
        archive,
    }
}

/// A location's space and drive, within the storage guard's time limit.
fn bounded_space(guard: &crate::storage_guard::StorageGuard, root: &Path) -> Option<Measured> {
    crate::storage_guard::bounded_run(root, guard, |root| {
        let space = crate::storage_drives::space(&root.to_string_lossy());
        Ok(space.map(|space| (space, drive_id(root))))
    })
    .ok()
    .flatten()
}

/// Measure and compute a forecast (blocking).
pub fn compute_blocking(inputs: &Inputs) -> Forecast {
    let guard = Arc::clone(&inputs.guard);
    let facts = measure_with(
        inputs,
        &|root| bounded_space(&guard, root),
        &recorder_offset_secs,
    );
    model::forecast(&facts, &recorder_offset_secs)
}

/// Compute a forecast off the async runtime, within [`COMPUTE_TIMEOUT`].
/// `None`: one is still running, or this one failed or took too long (the
/// previous forecast stays).
pub async fn compute(inputs: Inputs, cache: &Arc<ForecastCache>) -> Option<Forecast> {
    if cache.busy.swap(true, Ordering::SeqCst) {
        tracing::debug!("Retention forecast still being measured; this refresh is skipped");
        return None;
    }
    let running = Running(Arc::clone(cache));
    let job = tokio::task::spawn_blocking(move || {
        let _running = running;
        compute_blocking(&inputs)
    });
    match tokio::time::timeout(COMPUTE_TIMEOUT, job).await {
        Ok(Ok(forecast)) => Some(forecast),
        Ok(Err(error)) => {
            tracing::warn!(%error, "Retention forecast failed; the previous one is kept");
            None
        }
        Err(_) => {
            tracing::warn!("Retention forecast took too long; the previous one is kept");
            None
        }
    }
}

/// What the alert gate asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateChange {
    Start(Scope, String),
    End(i64),
}

/// Turns target warnings into events: one per scope while it lasts, not
/// started again within [`EVENT_COOLDOWN_MS`] of its last start.
#[derive(Debug, Default)]
pub struct AlertGate {
    open: HashMap<Scope, i64>,
    last_start: HashMap<Scope, i64>,
}

impl AlertGate {
    pub fn changes(&mut self, wanted: &[(Scope, String)], now_ms: i64) -> Vec<GateChange> {
        let mut changes = Vec::new();
        let ended: Vec<Scope> = self
            .open
            .keys()
            .filter(|scope| !wanted.iter().any(|(want, _)| want == *scope))
            .cloned()
            .collect();
        for scope in ended {
            if let Some(id) = self.open.remove(&scope) {
                changes.push(GateChange::End(id));
            }
        }
        for (scope, text) in wanted {
            if self.open.contains_key(scope) {
                continue;
            }
            let cooling = self
                .last_start
                .get(scope)
                .is_some_and(|at| now_ms.saturating_sub(*at) < EVENT_COOLDOWN_MS);
            if !cooling {
                changes.push(GateChange::Start(scope.clone(), text.clone()));
            }
        }
        changes
    }

    /// The hub numbered an event the gate asked to start.
    pub fn started(&mut self, scope: Scope, id: i64, now_ms: i64) {
        self.last_start.insert(scope.clone(), now_ms);
        self.open.insert(scope, id);
    }
}

/// Start and end warning events for `warnings`.
pub fn deliver(gate: &mut AlertGate, hub: &EventHub, warnings: &[(Scope, String)], now_ms: i64) {
    for change in gate.changes(warnings, now_ms) {
        match change {
            GateChange::End(id) => {
                hub.end(id);
            }
            GateChange::Start(scope, text) => {
                let camera = match &scope {
                    Scope::Overall => None,
                    Scope::Camera(id) => Some(id.clone()),
                };
                let record = hub.start(
                    NewEvent::new(camera, EventKind::RecordingWarning, EventSource::System)
                        .detail(text),
                );
                gate.started(scope, record.id, now_ms);
            }
        }
    }
}

/// One refresh: measure, cache, and raise or end target warning events.
pub async fn refresh_once(state: &Arc<RwLock<AppState>>, gate: &mut AlertGate) {
    let now_ms = crate::events::now_ms();
    let (inputs, cache, hub) = {
        let st = state.read().await;
        (
            Inputs::from_state(&st, now_ms),
            Arc::clone(&st.retention_forecast),
            Arc::clone(&st.events),
        )
    };
    if let Some(forecast) = compute(inputs, &cache).await {
        cache.set(forecast);
    }
    let Some(forecast) = cache.get() else { return };
    let targets = state
        .read()
        .await
        .config
        .recording
        .retention_target
        .targets();
    let warnings = model::warnings(&forecast, &targets);
    deliver(gate, &hub, &warnings, crate::events::now_ms());
}

/// Measure the forecast every [`REFRESH`] until shutdown.
pub async fn run(state: Arc<RwLock<AppState>>, mut shutdown: broadcast::Receiver<()>) {
    let mut gate = AlertGate::default();
    let mut wait = FIRST_AFTER;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.recv() => return,
        }
        refresh_once(&state, &mut gate).await;
        wait = REFRESH;
    }
}

fn days_value(days: Option<f64>) -> Value {
    days.filter(|days| days.is_finite())
        .map_or(Value::Null, |days| json!((days * 10.0).round() / 10.0))
}

/// What `storage.retention_forecast` answers: the cached forecast with the
/// current targets applied (warnings, and the reasons when retention is short
/// or shrinking).
pub fn snapshot_json(forecast: Option<&Forecast>, targets: &Targets) -> Value {
    let cameras_targets: BTreeMap<&str, u32> = targets
        .cameras
        .iter()
        .map(|(id, days)| (id.as_str(), *days))
        .collect();
    let Some(forecast) = forecast else {
        return json!({
            "available": false,
            "computed_at": null,
            "refresh_seconds": REFRESH.as_secs(),
            "message": "The retention forecast is not available yet.",
            "target_days": targets.days,
            "camera_targets": cameras_targets,
        });
    };
    let warnings = model::warnings(forecast, targets);
    let show_causes = !warnings.is_empty() || model::shrinking(forecast);
    let warning_for = |scope: &Scope| {
        warnings
            .iter()
            .find(|(of, _)| of == scope)
            .map(|(_, text)| text.clone())
    };
    let overall = &forecast.overall;
    let cameras: Vec<Value> = forecast
        .cameras
        .iter()
        .map(|camera| {
            json!({
                "id": camera.id,
                "name": camera.name,
                "oldest_ms": camera.oldest_ms,
                "oldest_text": camera.oldest_text,
                "days_kept": days_value(camera.days_kept),
                "bytes": camera.bytes,
                "bytes_per_day": camera.rate.map(|rate| rate.bytes_per_day.round() as u64),
                "rate_estimated": camera.rate.is_some_and(|rate| rate.estimated),
                "share_percent": (camera.share_percent * 10.0).round() / 10.0,
                "projected_days": days_value(camera.projected_days),
                "fills_in_days": days_value(camera.fills_in_days),
                "quota_bytes": camera.quota_bytes,
                "quota_limited": camera.quota_limited,
                "state": camera.state.as_str(),
                "target_days": targets.cameras.get(&camera.id),
                "warning": warning_for(&Scope::Camera(camera.id.clone())),
            })
        })
        .collect();
    let drives: Vec<Value> = forecast
        .drives
        .iter()
        .map(|drive| {
            json!({
                "paths": drive.paths,
                "total_bytes": drive.total,
                "available_bytes": drive.available,
                "recorded_bytes": drive.recorded,
                "other_bytes": drive.other(),
                "capacity_bytes": drive.capacity(forecast.threshold_percent),
                "full": drive.full(forecast.threshold_percent),
            })
        })
        .collect();
    json!({
        "available": true,
        "computed_at": forecast.computed_at_ms,
        "refresh_seconds": REFRESH.as_secs(),
        "summary": model::summary(forecast),
        "overall": {
            "oldest_ms": overall.oldest_ms,
            "oldest_text": overall.oldest_text,
            "days_kept": days_value(overall.days_kept),
            "bytes": overall.bytes,
            "bytes_per_day": overall.rate.map(|rate| rate.bytes_per_day.round() as u64),
            "rate_days": overall.rate.map(|rate| rate.days),
            "rate_estimated": overall.rate.is_some_and(|rate| rate.estimated),
            "capacity_bytes": overall.capacity,
            "free_for_recordings_bytes": overall.room,
            "fills_in_days": days_value(overall.fills_in_days),
            "projected_days": days_value(overall.projected_days),
            "state": overall.state.as_str(),
            "drive_count": overall.drive_count,
            "other_bytes": overall.other_bytes,
            "kept_bytes": overall.kept_bytes,
        },
        "cameras": cameras,
        "drives": drives,
        "archive": forecast.archive.as_ref().map(|archive| json!({
            "after_days": archive.after_days,
            "capacity_bytes": archive.capacity,
            "bytes": archive.bytes,
            "shared_drive": archive.shared_drive,
        })),
        "target_days": targets.days,
        "camera_targets": cameras_targets,
        "warnings": warnings.iter().map(|(_, text)| text.clone()).collect::<Vec<_>>(),
        "causes": if show_causes { forecast.causes.clone() } else { Vec::new() },
        "notes": forecast.notes,
    })
}
