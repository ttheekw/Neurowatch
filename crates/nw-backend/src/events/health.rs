//! System-health events: a camera offline, a recording that failed, a
//! recording drive running out of space or missing, an analytics plugin that
//! stopped answering, disk maintenance (Windows defragmentation, Linux RAID
//! checks, scrubs, trims and file indexing) slowing a recording drive, the
//! backend starting.
//!
//! The tray used to be the only place that noticed these, and only while a
//! desktop session ran it; as events they reach the event list, alerts and
//! headless nodes too. [`HealthTracker`] turns periodic snapshots into event
//! starts and ends (pure, unit-tested); [`run`] feeds it from the backend.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nw_core::camera::CameraId;
use nw_core::event::{EventKind, EventSource};
use tokio::sync::{broadcast, RwLock};

use super::{EventHub, NewEvent};
use crate::app_state::AppState;

const POLL: Duration = Duration::from_secs(5);
/// Open events are marked as still going on this often.
const TOUCH_EVERY: u32 = 12;
/// A recording must stay failed this many polls before it is an event:
/// a recording that restarts at once is not worth a notification.
const FAILED_POLLS: u32 = 2;
/// How long a camera that has not answered since NeuroWatch started must stay
/// offline before it is an event. Its ingest reads offline after three quick
/// failures, about 3 s: a camera that starts together with the recorder (after
/// a power cut) was reported offline while it was still coming up.
const STARTUP_GRACE: Duration = Duration::from_secs(60);
/// Below this much free space (or above [`DISK_FULL_PERCENT`]) recording
/// is about to fail.
const DISK_LOW_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DISK_FULL_PERCENT: u64 = 98;
/// …and it is fine again above these (no flapping around the line).
const DISK_OK_BYTES: u64 = 3 * 1024 * 1024 * 1024;
const DISK_OK_PERCENT: u64 = 97;

/// One poll: each camera's ingest state and recording status, and each
/// recording drive's `(total, available)` bytes.
#[derive(Debug, Clone, Default)]
pub struct HealthSnapshot {
    pub cameras: Vec<CameraHealth>,
    pub drives: Vec<(PathBuf, Option<(u64, u64)>)>,
    /// Recording locations in use that are missing, with why
    /// (`crate::storage_guard`).
    pub missing_storage: Vec<(PathBuf, String)>,
    /// Over the disk threshold, and cleanup has nothing more to delete.
    pub cleanup_stuck: Vec<PathBuf>,
    /// Enabled analytics plugins and their connection.
    pub plugins: Vec<PluginHealth>,
    /// Cameras whose Cloud Backup is failing (`cloud::backup::FAIL_AFTER`),
    /// with why.
    pub backup_failing: Vec<(CameraId, String)>,
    /// Cameras whose backed-up stream sends more than its plan was priced
    /// for (`cloud::backup::CHANGED_AFTER`), with how.
    pub backup_stream_changed: Vec<(CameraId, String)>,
    /// Bindings to plugins over the network losing video
    /// (`plugin_host::lag`).
    pub plugin_lagging: Vec<crate::plugin_host::lag::LaggingBinding>,
    /// Why the archive is failing (`recording::archive::Archive::failing`).
    pub archive_failing: Option<String>,
    /// Why the recording index cannot be written
    /// (`recording::segment_tracker::index_failure`).
    pub index_failing: Option<String>,
    /// Disk maintenance runs while it can reach a recording drive: what to
    /// tell (`crate::disk_optimization::running_warning`).
    pub disk_optimization: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PluginHealth {
    pub id: String,
    pub name: String,
    /// Unreachable for [`crate::plugin_host::OFFLINE_AFTER`] or longer.
    pub offline: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CameraHealth {
    pub id: CameraId,
    pub name: String,
    /// Ingest state (`camera.status_all`).
    pub state: String,
    /// `recording.status_all`: `recording`, `starting`, `failed`, `idle`.
    pub recording: Option<String>,
    /// Its recording location is missing (that event explains its failure).
    pub storage_missing: bool,
    /// Why its recording failed, when its recorder or the watchdog said.
    pub recording_reason: Option<String>,
    /// What is wrong with its recording although it records
    /// (`AppState::recording_warning`).
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Offline(CameraId),
    RecordingFailed(CameraId),
    Disk(PathBuf),
    Storage(PathBuf),
    Plugin(String),
    Backup(CameraId),
    BackupStream(CameraId),
    PluginLag(String, CameraId),
    RecordingWarning(CameraId),
    Archive,
    Index,
    DiskOptimization,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HealthChange {
    Start(NewEventSpec),
    End(i64),
}

/// What to start; the tracker learns its id through [`HealthTracker::started`].
#[derive(Debug, Clone, PartialEq)]
pub struct NewEventSpec {
    key: Key,
    pub camera_id: Option<CameraId>,
    pub kind: EventKind,
    pub detail: Option<String>,
}

#[derive(Default)]
pub struct HealthTracker {
    open: HashMap<Key, i64>,
    failing: HashMap<CameraId, u32>,
    /// Offline polls a camera that never answered may have without an event.
    grace_polls: u32,
    /// Cameras that answered since the start: the grace is over for them.
    answered: HashSet<CameraId>,
    /// Offline polls of the cameras that have not answered yet.
    unanswered: HashMap<CameraId, u32>,
}

impl HealthTracker {
    /// The tracker of a recorder that has just started (see [`STARTUP_GRACE`]).
    fn starting() -> Self {
        Self {
            grace_polls: (STARTUP_GRACE.as_secs() / POLL.as_secs()) as u32,
            ..Self::default()
        }
    }

    /// Whether an offline camera is still given time to answer for the first
    /// time since the start.
    fn still_connecting(&mut self, id: &CameraId, offline: bool, online: bool) -> bool {
        if online {
            self.answered.insert(id.clone());
            self.unanswered.remove(id);
        }
        if !offline || self.answered.contains(id) {
            return false;
        }
        let polls = self.unanswered.entry(id.clone()).or_default();
        *polls = polls.saturating_add(1);
        *polls <= self.grace_polls
    }

    pub fn observe(&mut self, snapshot: &HealthSnapshot) -> Vec<HealthChange> {
        let mut wanted: HashMap<Key, NewEventSpec> = HashMap::new();
        let mut known: HashSet<Key> = HashSet::new();
        for camera in &snapshot.cameras {
            let offline_key = Key::Offline(camera.id.clone());
            let failed_key = Key::RecordingFailed(camera.id.clone());
            known.insert(offline_key.clone());
            known.insert(failed_key.clone());
            // A camera refusing its password, or refused for a changed
            // certificate, is as unreachable as an offline one.
            let offline = matches!(
                camera.state.as_str(),
                "offline"
                    | crate::pipeline::supervisor::UNAUTHORIZED
                    | crate::pipeline::supervisor::CERTIFICATE_CHANGED
            );
            let online = matches!(camera.state.as_str(), "streaming" | "recording_ready");
            // A refused password or certificate is an answer: no waiting.
            let connecting = self.still_connecting(&camera.id, camera.state == "offline", online);
            if (offline && !connecting) || (self.open.contains_key(&offline_key) && !online) {
                wanted.insert(
                    offline_key.clone(),
                    spec(
                        offline_key,
                        Some(&camera.id),
                        EventKind::CameraOffline,
                        None,
                    ),
                );
            }
            let failed = camera.recording.as_deref() == Some("failed");
            let polls = if failed {
                let polls = self.failing.entry(camera.id.clone()).or_default();
                *polls = polls.saturating_add(1);
                *polls
            } else {
                self.failing.remove(&camera.id);
                0
            };
            // An offline camera, or a missing recording location, explains
            // its failed recording: one event.
            if !offline && !camera.storage_missing && polls >= FAILED_POLLS {
                wanted.insert(
                    failed_key.clone(),
                    spec(
                        failed_key,
                        Some(&camera.id),
                        EventKind::RecordingFailed,
                        camera
                            .recording_reason
                            .as_ref()
                            .map(|reason| format!("{}: {reason}", camera.name)),
                    ),
                );
            }
        }
        // A camera that records, with something wrong about it: one event
        // until it is put right (a failed or offline camera has its own).
        for camera in &snapshot.cameras {
            let key = Key::RecordingWarning(camera.id.clone());
            known.insert(key.clone());
            if let (Some(warning), Some("recording")) =
                (&camera.warning, camera.recording.as_deref())
            {
                wanted.insert(
                    key.clone(),
                    spec(
                        key,
                        Some(&camera.id),
                        EventKind::RecordingWarning,
                        Some(format!("{}: {warning}", camera.name)),
                    ),
                );
            }
        }
        // The recorder's own storage of what it recorded.
        for (key, kind, failing, text) in [
            (
                Key::Archive,
                EventKind::ArchiveFailed,
                &snapshot.archive_failing,
                "Recordings due for the archive stay on the recording drive, where cleanup \
                 deletes the oldest",
            ),
            (
                Key::Index,
                EventKind::IndexFailed,
                &snapshot.index_failing,
                "New recordings do not show in playback and cleanup does not see them; \
                 is the drive holding NeuroWatch's data full?",
            ),
        ] {
            known.insert(key.clone());
            if let Some(why) = failing {
                let detail = if why.is_empty() {
                    text.to_owned()
                } else {
                    format!("{text} ({why})")
                };
                wanted.insert(key.clone(), spec(key, None, kind, Some(detail)));
            }
        }
        // Disk maintenance reaching a recording drive: one event of the
        // recorder's while it runs (the existing kind, which every client,
        // rule, MQTT and the cloud know). Only scheduled is no event: the
        // System Health page notes it.
        let key = Key::DiskOptimization;
        known.insert(key.clone());
        if let Some(text) = &snapshot.disk_optimization {
            wanted.insert(
                key.clone(),
                spec(key, None, EventKind::RecordingWarning, Some(text.clone())),
            );
        }
        self.failing
            .retain(|id, _| snapshot.cameras.iter().any(|c| &c.id == id));
        self.unanswered
            .retain(|id, _| snapshot.cameras.iter().any(|c| &c.id == id));
        self.answered
            .retain(|id| snapshot.cameras.iter().any(|c| &c.id == id));
        for (root, space) in &snapshot.drives {
            let key = Key::Disk(root.clone());
            known.insert(key.clone());
            let Some((total, available)) = *space else {
                continue;
            };
            let used_percent = total.saturating_sub(available).saturating_mul(100) / total.max(1);
            // Cleanup can't free more here: recording stops when it's full,
            // so this is said before it happens, whatever the numbers.
            let stuck = snapshot.cleanup_stuck.contains(root);
            let low = stuck || available < DISK_LOW_BYTES || used_percent >= DISK_FULL_PERCENT;
            let recovered = !stuck && available > DISK_OK_BYTES && used_percent < DISK_OK_PERCENT;
            if low || (self.open.contains_key(&key) && !recovered) {
                let mut detail = format!("{} free on {}", human_bytes(available), root.display());
                if stuck {
                    detail.push_str(
                        ": no older recordings left to delete, recording stops when it is full",
                    );
                }
                wanted.insert(
                    key.clone(),
                    spec(key, None, EventKind::DiskLow, Some(detail)),
                );
            }
        }
        for (root, reason) in &snapshot.missing_storage {
            let key = Key::Storage(root.clone());
            known.insert(key.clone());
            wanted.insert(
                key.clone(),
                spec(key, None, EventKind::StorageMissing, Some(reason.clone())),
            );
        }
        // A stopped plugin is one event until it answers again (or is switched
        // off or removed); nothing else about the recorder changes. Offline
        // means unreachable for a while, so a plugin still starting with the
        // recorder is not reported (the tray and status bar use the same rule).
        for plugin in &snapshot.plugins {
            let key = Key::Plugin(plugin.id.clone());
            known.insert(key.clone());
            if plugin.offline {
                let detail = match &plugin.detail {
                    Some(reason) => format!("{}: {reason}", plugin.name),
                    None => plugin.name.clone(),
                };
                wanted.insert(
                    key.clone(),
                    spec(key, None, EventKind::PluginOffline, Some(detail)),
                );
            }
        }
        // A camera's backup failing is one event until it is backed up again
        // (or its plan ends).
        for (camera, why) in &snapshot.backup_failing {
            let key = Key::Backup(camera.clone());
            known.insert(key.clone());
            wanted.insert(
                key.clone(),
                spec(
                    key,
                    Some(camera),
                    EventKind::BackupFailed,
                    Some(why.clone()),
                ),
            );
        }
        // A backed-up stream sending more than its plan was priced for: one
        // event per camera until it is back, priced again, or its plan ends.
        for (camera, how) in &snapshot.backup_stream_changed {
            let key = Key::BackupStream(camera.clone());
            known.insert(key.clone());
            wanted.insert(
                key.clone(),
                spec(
                    key,
                    Some(camera),
                    EventKind::BackupStreamChanged,
                    Some(how.clone()),
                ),
            );
        }
        // A plugin over the network not getting a camera's video fast enough:
        // one event per plugin and camera until it keeps up again.
        for lag in &snapshot.plugin_lagging {
            let camera: CameraId = lag.camera_id.clone();
            let key = Key::PluginLag(lag.server.clone(), camera.clone());
            known.insert(key.clone());
            let detail = format!(
                "{}: {}% of the video was not delivered in the last minute; the connection to the plugin is too slow.",
                lag.name, lag.percent_lost
            );
            wanted.insert(
                key.clone(),
                spec(key, Some(&camera), EventKind::PluginLagging, Some(detail)),
            );
        }
        // A location that is back (or no longer used) ends its event.
        for key in self.open.keys() {
            if matches!(
                key,
                Key::Storage(_)
                    | Key::Plugin(_)
                    | Key::Backup(_)
                    | Key::BackupStream(_)
                    | Key::PluginLag(..)
            ) {
                known.insert(key.clone());
            }
        }
        let mut changes: Vec<HealthChange> = Vec::new();
        let ended: Vec<Key> = self
            .open
            .keys()
            .filter(|key| !wanted.contains_key(*key) || !known.contains(*key))
            .cloned()
            .collect();
        for key in ended {
            if let Some(id) = self.open.remove(&key) {
                changes.push(HealthChange::End(id));
            }
        }
        let mut starts: Vec<NewEventSpec> = wanted
            .into_iter()
            .filter(|(key, _)| !self.open.contains_key(key))
            .map(|(_, spec)| spec)
            .collect();
        starts.sort_by(|a, b| format!("{:?}", a.key).cmp(&format!("{:?}", b.key)));
        changes.extend(starts.into_iter().map(HealthChange::Start));
        changes
    }

    /// The hub numbered an event this tracker asked to start.
    pub fn started(&mut self, spec: &NewEventSpec, id: i64) {
        self.open.insert(spec.key.clone(), id);
    }
}

fn spec(
    key: Key,
    camera: Option<&CameraId>,
    kind: EventKind,
    detail: Option<String>,
) -> NewEventSpec {
    NewEventSpec {
        key,
        camera_id: camera.cloned(),
        kind,
        detail,
    }
}

fn human_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    format!("{:.1} GB", bytes as f64 / GIB)
}

async fn snapshot(state: &Arc<RwLock<AppState>>) -> HealthSnapshot {
    let archive_failing;
    let (cameras, roots, missing_storage, plugins, backup, plugin_lagging, cleanup_stuck) = {
        let st = state.read().await;
        let backup = st.backup.report().cameras;
        let backup_stream_changed = backup
            .iter()
            .filter_map(|camera| Some((camera.camera_id.clone(), camera.stream_changed.clone()?)))
            .collect::<Vec<_>>();
        let backup_failing = backup
            .into_iter()
            .filter(|camera| camera.failing)
            .map(|camera| {
                let why = camera
                    .trouble
                    .unwrap_or_else(|| "Not backed up.".to_owned());
                (camera.camera_id, why)
            })
            .collect::<Vec<_>>();
        let plugins = st
            .plugins
            .offline(
                &st.config.plugins.servers,
                crate::plugin_host::OFFLINE_AFTER,
            )
            .into_iter()
            .map(|plugin| PluginHealth {
                id: plugin.id,
                name: plugin.name,
                offline: true,
                detail: plugin.detail,
            })
            .collect::<Vec<_>>();
        let states = st.supervisor_states();
        let recording = st.recording_statuses();
        let cameras = st
            .config
            .cameras
            .iter()
            .map(|cam| CameraHealth {
                id: cam.id.clone(),
                name: cam.name.clone(),
                state: states.get(&cam.id).cloned().unwrap_or_default(),
                recording: recording.get(&cam.id).cloned(),
                storage_missing: st.storage_blocked(&cam.id).is_some(),
                recording_reason: st.recording_failure(&cam.id),
                warning: st.recording_warning(&cam.id),
            })
            .collect::<Vec<_>>();
        // Drives something records to.
        let mut roots: Vec<PathBuf> = Vec::new();
        for cam in &st.config.cameras {
            // Its own folder, the failover folder or a recording drive.
            if let Some(root) = st.writing_root(cam) {
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
        }
        let in_use: Vec<PathBuf> = crate::storage_guard::locations(&st)
            .into_iter()
            .map(|(root, _)| root)
            .collect();
        // A location whose cameras record to the failover folder: its event
        // says so (also when the drive is there but cannot be written or is
        // full), instead of the plain "missing".
        let failover_root = st
            .failover_root()
            .filter(|root| st.storage.is_ready(root) && st.failover.failover_problem().is_none());
        let failed_over: Vec<(PathBuf, String)> = failover_root
            .iter()
            .flat_map(|failover| {
                st.failover.active().map(move |(root, active)| {
                    (
                        root.clone(),
                        format!(
                            "{} cannot be used ({}): recording continues in the failover folder {}",
                            root.display(),
                            active.reason,
                            failover.display()
                        ),
                    )
                })
            })
            .collect();
        let mut missing_storage: Vec<(PathBuf, String)> = st
            .storage
            .missing()
            .into_iter()
            .filter(|(root, _)| in_use.contains(root))
            .filter(|(root, _)| !failed_over.iter().any(|(over, _)| over == root))
            .collect();
        // A recording drive of several (`recording::pool`) that is missing or
        // cannot be written: its cameras record on the others, which its
        // event says.
        missing_storage.extend(
            st.pool_problems()
                .into_iter()
                .map(|(root, reason)| {
                    let detail = format!("{}: {reason}", root.display());
                    (root, detail)
                })
                .filter(|(root, _)| !failed_over.iter().any(|(over, _)| over == root)),
        );
        let pool = st.pool_roots();
        if pool.len() > 1 {
            for (root, reason) in &mut missing_storage {
                if pool.contains(root) && st.other_drive_usable(root) {
                    *reason =
                        format!("{reason}; recording continues on the other recording drives");
                }
            }
        }
        missing_storage.extend(failed_over);
        roots.retain(|root| st.storage.is_ready(root));
        let plugin_lagging = st.plugins.lagging(&st.config.plugins.servers);
        let cleanup_stuck: Vec<PathBuf> = st.cleanup_stuck.iter().cloned().collect();
        archive_failing = st.archive.failing();
        (
            cameras,
            roots,
            missing_storage,
            plugins,
            (backup_failing, backup_stream_changed),
            plugin_lagging,
            cleanup_stuck,
        )
    };
    let (backup_failing, backup_stream_changed) = backup;
    // The disk maintenance check (its own thread, Windows and Linux) reads
    // which drives are recorded to from here; a note, nothing waits.
    crate::disk_optimization::note_recording_roots(&roots);
    let drives = tokio::task::spawn_blocking(move || {
        roots
            .into_iter()
            .map(|root| {
                let space = crate::storage_drives::space(&root.to_string_lossy());
                (root, space)
            })
            .collect()
    })
    .await
    .unwrap_or_default();
    HealthSnapshot {
        cameras,
        drives,
        missing_storage,
        cleanup_stuck,
        plugins,
        backup_failing,
        backup_stream_changed,
        plugin_lagging,
        archive_failing,
        index_failing: crate::recording::segment_tracker::index_failure(),
        disk_optimization: crate::disk_optimization::running_warning(),
    }
}

/// How the "NeuroWatch started" event says the recorder restarted itself.
pub const SELF_RESTART_PHRASE: &str = "NeuroWatch restarted itself";

/// The "NeuroWatch started" event's detail: the version, then why the
/// previous run ended when that is known. The supervisor's reason for a
/// crash is said as before; without one, a previous run that did not shut
/// down cleanly ([`crate::run_marker`]) is said instead. A restart the
/// recorder asked for itself is never called unclean.
pub(crate) fn started_detail(
    version: &str,
    previous_exit: Option<&str>,
    self_restart: Option<&str>,
    previous_run: crate::run_marker::PreviousRun,
) -> String {
    let mut detail = format!("NeuroWatch {version}");
    if let Some(reason) = previous_exit {
        detail.push_str(&format!(
            "; {}: {reason}",
            crate::supervise::UNEXPECTED_STOP_PHRASE
        ));
    } else if self_restart.is_none() && previous_run == crate::run_marker::PreviousRun::Unclean {
        detail.push_str(&format!("; {}", crate::run_marker::UNCLEAN_NOTE));
    }
    if let Some(reason) = self_restart {
        detail.push_str(&format!("; {SELF_RESTART_PHRASE}: {reason}"));
    }
    detail
}

/// Report the backend's start, then watch cameras, recordings and drives
/// until shutdown.
pub async fn run(
    state: Arc<RwLock<AppState>>,
    hub: Arc<EventHub>,
    mut shutdown: broadcast::Receiver<()>,
) {
    let previous_exit = crate::supervise::previous_exit().map(|(reason, _restarts)| reason);
    let self_restart = crate::self_restart::take_report();
    if let Some(reason) = &self_restart {
        tracing::warn!(reason = %reason, "Started again: NeuroWatch restarted itself");
    }
    let detail = started_detail(
        env!("CARGO_PKG_VERSION"),
        previous_exit.as_deref(),
        self_restart.as_deref(),
        crate::run_marker::previous_run(),
    );
    hub.instant(
        NewEvent::new(None, EventKind::BackendStarted, EventSource::System).detail(detail),
        super::now_ms(),
    );
    // Disk maintenance (Windows and Linux), on its own slow background
    // check; this loop only reads its latest finding.
    crate::disk_optimization::start(shutdown.resubscribe());
    let mut tracker = HealthTracker::starting();
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Cameras need a moment to connect before "offline" means anything
    // (`STARTUP_GRACE`).
    tick.tick().await;
    let mut polls: u32 = 0;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shutdown.recv() => return,
        }
        let snapshot = snapshot(&state).await;
        for change in tracker.observe(&snapshot) {
            match change {
                HealthChange::End(id) => {
                    hub.end(id);
                }
                HealthChange::Start(spec) => {
                    let mut event =
                        NewEvent::new(spec.camera_id.clone(), spec.kind, EventSource::System);
                    event.detail = spec.detail.clone().or_else(|| {
                        let id = spec.camera_id.as_ref()?;
                        let camera = snapshot.cameras.iter().find(|c| &c.id == id)?;
                        Some(camera.name.clone())
                    });
                    let record = hub.start(event);
                    tracker.started(&spec, record.id);
                }
            }
        }
        polls = polls.wrapping_add(1);
        if polls.is_multiple_of(TOUCH_EVERY) {
            hub.touch_open();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_event_says_how_the_previous_run_ended() {
        use crate::run_marker::PreviousRun;
        assert_eq!(
            started_detail("1.2.3", None, None, PreviousRun::Clean),
            "NeuroWatch 1.2.3"
        );
        assert_eq!(
            started_detail("1.2.3", None, None, PreviousRun::Unknown),
            "NeuroWatch 1.2.3"
        );
        let unclean = started_detail("1.2.3", None, None, PreviousRun::Unclean);
        assert_eq!(
            unclean,
            format!("NeuroWatch 1.2.3; {}", crate::run_marker::UNCLEAN_NOTE)
        );
        assert!(crate::recording::coverage::startup_was_unclean(Some(
            &unclean
        )));
        // The supervisor's reason, worded as before, and said only once.
        let crashed = started_detail("1.2.3", Some("signal 11"), None, PreviousRun::Unclean);
        assert_eq!(
            crashed,
            "NeuroWatch 1.2.3; started again after the backend stopped unexpectedly: signal 11"
        );
        assert!(crate::recording::coverage::startup_was_unclean(Some(
            &crashed
        )));
        // A restart the recorder asked for is not unclean.
        let restarted = started_detail("1.2.3", None, Some("memory"), PreviousRun::Unclean);
        assert_eq!(
            restarted,
            "NeuroWatch 1.2.3; NeuroWatch restarted itself: memory"
        );
        assert!(!crate::recording::coverage::startup_was_unclean(Some(
            &restarted
        )));
        assert_eq!(
            started_detail("1.2.3", None, Some("memory"), PreviousRun::Clean),
            restarted
        );
    }

    fn camera(id: &str, state: &str, recording: Option<&str>) -> CameraHealth {
        CameraHealth {
            id: id.into(),
            name: format!("Camera {id}"),
            state: state.into(),
            recording: recording.map(str::to_owned),
            storage_missing: false,
            recording_reason: None,
            warning: None,
        }
    }

    fn observe(tracker: &mut HealthTracker, snapshot: HealthSnapshot) -> Vec<(String, EventKind)> {
        let mut out = Vec::new();
        let mut next_id = 100 + tracker.open.len() as i64 * 10;
        for change in tracker.observe(&snapshot) {
            match change {
                HealthChange::Start(spec) => {
                    next_id += 1;
                    tracker.started(&spec, next_id);
                    out.push(("start".into(), spec.kind));
                }
                HealthChange::End(_) => out.push(("end".into(), EventKind::Motion)),
            }
        }
        out
    }

    fn cams(cameras: Vec<CameraHealth>) -> HealthSnapshot {
        HealthSnapshot {
            cameras,
            drives: vec![],
            missing_storage: vec![],
            plugins: vec![],
            cleanup_stuck: vec![],
            backup_failing: vec![],
            backup_stream_changed: vec![],
            plugin_lagging: vec![],
            archive_failing: None,
            index_failing: None,
            disk_optimization: None,
        }
    }

    #[test]
    fn a_camera_still_coming_up_with_the_recorder_is_not_offline() {
        let poll = |t: &mut HealthTracker, state: &str| {
            observe(t, cams(vec![camera("a", state, None)])).len()
        };
        let mut t = HealthTracker::starting();
        for _ in 0..12 {
            assert_eq!(poll(&mut t, "offline"), 0, "within a minute of the start");
        }
        assert_eq!(
            poll(&mut t, "offline"),
            1,
            "a camera that stays away is told"
        );

        let mut t = HealthTracker::starting();
        assert_eq!(poll(&mut t, "offline"), 0);
        assert_eq!(poll(&mut t, "recording_ready"), 0);
        assert_eq!(poll(&mut t, "offline"), 1, "once it answered, at once");

        let mut t = HealthTracker::starting();
        assert_eq!(
            poll(&mut t, crate::pipeline::supervisor::UNAUTHORIZED),
            1,
            "a refused password does not get better by waiting"
        );
    }

    #[test]
    fn offline_starts_once_and_ends_when_the_camera_streams_again() {
        let mut t = HealthTracker::default();
        assert!(observe(&mut t, cams(vec![camera("a", "connecting", None)])).is_empty());
        assert_eq!(
            observe(&mut t, cams(vec![camera("a", "offline", None)])),
            [("start".to_owned(), EventKind::CameraOffline)]
        );
        assert!(observe(&mut t, cams(vec![camera("a", "offline", None)])).is_empty());
        // Still not back while reconnecting.
        assert!(observe(&mut t, cams(vec![camera("a", "reconnecting", None)])).is_empty());
        assert_eq!(
            observe(&mut t, cams(vec![camera("a", "streaming", None)])).len(),
            1
        );
        assert!(t.open.is_empty());
    }

    /// A camera that streams and is not recorded raises "Recording failed"
    /// from the recording's own report, with the reason, not only from a
    /// pipeline state or an offline camera (which would hide it).
    #[test]
    fn a_streaming_camera_whose_recording_failed_raises_recording_failed_with_the_reason() {
        let mut t = HealthTracker::default();
        let failing = || {
            let mut camera = camera("a", "streaming", Some("failed"));
            camera.recording_reason = Some("no video reached a file for 9 minutes".to_owned());
            cams(vec![camera])
        };
        assert!(t.observe(&failing()).is_empty(), "not on the first poll");
        let changes = t.observe(&failing());
        let [HealthChange::Start(spec)] = changes.as_slice() else {
            panic!("{changes:?}");
        };
        assert_eq!(spec.kind, EventKind::RecordingFailed);
        assert_eq!(
            spec.detail.as_deref(),
            Some("Camera a: no video reached a file for 9 minutes")
        );
    }

    /// Three problems that are told to the user: a camera whose footage is
    /// all being deleted because its detector went quiet, an archive that
    /// keeps failing, and an index that cannot be written.
    #[test]
    fn a_recording_with_something_wrong_and_the_recorders_own_storage_raise_events() {
        let mut t = HealthTracker::default();
        let mut camera = camera("a", "recording_ready", Some("recording"));
        camera.warning = Some("no event was reported for 24 hours".to_owned());
        let mut snapshot = cams(vec![camera.clone()]);
        snapshot.archive_failing = Some("No space left on device".to_owned());
        snapshot.index_failing = Some(String::new());
        let mut started: Vec<(EventKind, Option<String>, bool)> = t
            .observe(&snapshot)
            .into_iter()
            .filter_map(|change| match change {
                HealthChange::Start(spec) => {
                    let out = (spec.kind, spec.detail.clone(), spec.camera_id.is_some());
                    t.started(&spec, 1 + spec.kind as i64);
                    Some(out)
                }
                HealthChange::End(_) => None,
            })
            .collect();
        started.sort_by_key(|(kind, ..)| kind.as_str());
        let kinds: Vec<_> = started.iter().map(|(kind, ..)| *kind).collect();
        assert_eq!(
            kinds,
            [
                EventKind::ArchiveFailed,
                EventKind::IndexFailed,
                EventKind::RecordingWarning
            ]
        );
        assert!(started[0]
            .1
            .as_deref()
            .unwrap()
            .ends_with("(No space left on device)"));
        assert!(
            !started[0].2 && !started[1].2,
            "the recorder's, not a camera's"
        );
        assert_eq!(
            started[2].1.as_deref(),
            Some("Camera a: no event was reported for 24 hours")
        );
        // Put right: all three end.
        assert_eq!(
            t.observe(&cams(vec![super::CameraHealth {
                warning: None,
                ..camera.clone()
            }]))
            .len(),
            3
        );
        // A camera that is not recording has its own event, not this one.
        let mut failed = camera;
        failed.recording = Some("failed".to_owned());
        assert!(t
            .observe(&cams(vec![failed]))
            .iter()
            .all(|change| !matches!(change, HealthChange::Start(spec)
                if spec.kind == EventKind::RecordingWarning)));
    }

    /// Windows defragmenting a recording drive's hard disk is one recorder
    /// event (a recording problem saying what to change) while it runs, not
    /// repeated on later polls, ended when it stops; only scheduled, it is
    /// no event.
    #[test]
    fn windows_defragmenting_a_recording_drive_is_one_event_while_it_runs() {
        use crate::disk_optimization::{
            Assessor, Drive, Frequency, Media, Observation, Processes, Schedule, Service,
        };
        let round = |defrag: bool| Observation {
            processes: Some(Processes {
                defrag,
                optimize_window: false,
            }),
            service: Some(Service::NotRunning),
            schedule: Some(Schedule::Enabled(Some(Frequency::Weekly))),
            drives: vec![Drive {
                root: PathBuf::from(r"D:\NeuroWatch"),
                volume: r"D:\".to_owned(),
                media: Media::HardDisk,
            }],
        };
        // What the health watch reads (`running_warning`): the running text.
        let warning = |status: Option<crate::disk_optimization::Status>| {
            status
                .filter(|s| s.level == crate::disk_optimization::Level::Running)
                .map(|s| s.text)
        };
        let poll = |text: Option<String>| HealthSnapshot {
            disk_optimization: text,
            ..HealthSnapshot::default()
        };
        let mut assessor = Assessor::default();
        let mut tracker = HealthTracker::default();

        // Scheduled only: the System Health page's note, no event.
        assert_eq!(warning(assessor.observe(&round(false))), None);
        assert!(tracker.observe(&poll(None)).is_empty());

        let text = warning(assessor.observe(&round(true)));
        let changes = tracker.observe(&poll(text.clone()));
        let [HealthChange::Start(spec)] = changes.as_slice() else {
            panic!("one event: {changes:?}");
        };
        assert_eq!(spec.kind, EventKind::RecordingWarning);
        assert_eq!(spec.camera_id, None, "the recorder's, not a camera's");
        let detail = spec.detail.clone().unwrap_or_default();
        assert!(detail.starts_with(
            "Windows disk defragmentation (Optimize Drives) is running on this computer."
        ));
        assert!(detail.contains(r"Recording drive: D:\ (a hard disk)."));
        assert!(detail.contains("open Optimize Drives"));
        tracker.started(spec, 21);
        // Still running, polled every 5 s: no second event.
        for _ in 0..5 {
            let text = warning(assessor.observe(&round(true)));
            assert!(tracker.observe(&poll(text)).is_empty());
        }
        // Stopped: it ends once the check has seen it gone (two rounds).
        let text = warning(assessor.observe(&round(false)));
        assert!(tracker.observe(&poll(text)).is_empty());
        let text = warning(assessor.observe(&round(false)));
        assert_eq!(text, None);
        assert_eq!(tracker.observe(&poll(text)), vec![HealthChange::End(21)]);
        assert!(tracker.observe(&poll(None)).is_empty());
    }

    /// Linux disk maintenance (here a RAID check of the array under the
    /// recording folder) is one recorder event while it runs, not repeated,
    /// ended when it has stopped; a scheduled timer alone is no event.
    #[test]
    fn linux_maintenance_under_a_recording_drive_is_one_event_while_it_runs() {
        use crate::disk_optimization::linux::{
            Job, LinuxAssessor, LinuxDrive, LinuxObservation, MdAction, MdActivity,
        };
        use crate::disk_optimization::{Level, Media, Status};
        let drive = LinuxDrive {
            root: PathBuf::from("/srv/recordings"),
            mount_point: Some(PathBuf::from("/srv/recordings")),
            source: "/dev/md0".to_owned(),
            fstype: "ext4".to_owned(),
            devices: vec!["md0".to_owned(), "sda1".to_owned(), "sda".to_owned()],
            media: Media::HardDisk,
            indexed: false,
        };
        let round = |checking: bool| LinuxObservation {
            jobs: Some(if checking {
                vec![Job::Md(MdActivity {
                    array: "md0".to_owned(),
                    action: MdAction::Check,
                    done_tenths: Some(123),
                })]
            } else {
                Vec::new()
            }),
            timers: Some(vec!["mdcheck_start.timer".to_owned()]),
            drives: vec![drive.clone()],
            mounts: Vec::new(),
        };
        let warning =
            |status: Option<Status>| status.filter(|s| s.level == Level::Running).map(|s| s.text);
        let poll = |text: Option<String>| HealthSnapshot {
            disk_optimization: text,
            ..HealthSnapshot::default()
        };
        let mut assessor = LinuxAssessor::default();
        let mut tracker = HealthTracker::default();

        let note = assessor.observe(&round(false));
        assert_eq!(note.as_ref().map(|s| s.level), Some(Level::Scheduled));
        assert!(tracker.observe(&poll(warning(note))).is_empty());

        let text = warning(assessor.observe(&round(true)));
        let changes = tracker.observe(&poll(text));
        let [HealthChange::Start(spec)] = changes.as_slice() else {
            panic!("one event: {changes:?}");
        };
        assert_eq!(spec.kind, EventKind::RecordingWarning);
        assert_eq!(spec.camera_id, None);
        let detail = spec.detail.clone().unwrap_or_default();
        assert!(detail.starts_with(
            "Disk maintenance is running on this computer: RAID array md0 is checking its disks \
             (12.3% done)."
        ));
        assert!(detail.contains("Recording drive: /srv/recordings on /dev/md0."));
        assert!(detail.contains("rather than turning them off"));
        tracker.started(spec, 34);
        for _ in 0..5 {
            let text = warning(assessor.observe(&round(true)));
            assert!(tracker.observe(&poll(text)).is_empty());
        }
        let text = warning(assessor.observe(&round(false)));
        assert!(tracker.observe(&poll(text)).is_empty());
        let text = warning(assessor.observe(&round(false)));
        assert_eq!(text, None, "the schedule's note is left");
        assert_eq!(tracker.observe(&poll(text)), vec![HealthChange::End(34)]);
    }

    /// A check that cannot read (another system, a refusal, a time-out)
    /// gives the health watch nothing, so no event.
    #[test]
    fn a_disk_maintenance_check_that_reads_nothing_raises_nothing() {
        let mut assessor = crate::disk_optimization::Assessor::default();
        let failed = crate::disk_optimization::Observation::default();
        let mut linux = crate::disk_optimization::linux::LinuxAssessor::default();
        let linux_failed = crate::disk_optimization::linux::LinuxObservation::default();
        for _ in 0..5 {
            assert_eq!(assessor.observe(&failed), None);
            assert_eq!(linux.observe(&linux_failed), None);
        }
        // The check does not run in tests: nothing is reported.
        assert_eq!(crate::disk_optimization::running_warning(), None);
        let mut tracker = HealthTracker::default();
        assert!(tracker
            .observe(&HealthSnapshot {
                disk_optimization: None,
                ..HealthSnapshot::default()
            })
            .is_empty());
    }

    #[test]
    fn a_failed_recording_counts_after_two_polls_unless_the_camera_is_offline() {
        let mut t = HealthTracker::default();
        let failing = || cams(vec![camera("a", "error", Some("failed"))]);
        assert!(observe(&mut t, failing()).is_empty());
        assert_eq!(
            observe(&mut t, failing()),
            [("start".to_owned(), EventKind::RecordingFailed)]
        );
        assert_eq!(
            observe(
                &mut t,
                cams(vec![camera("a", "recording_ready", Some("recording"))])
            )
            .len(),
            1
        );

        let mut t = HealthTracker::default();
        let offline = || cams(vec![camera("a", "offline", Some("failed"))]);
        observe(&mut t, offline());
        let kinds: Vec<_> = observe(&mut t, offline())
            .into_iter()
            .map(|c| c.1)
            .collect();
        assert!(!kinds.contains(&EventKind::RecordingFailed));
    }

    #[test]
    fn a_removed_camera_ends_its_events() {
        let mut t = HealthTracker::default();
        observe(&mut t, cams(vec![camera("a", "offline", None)]));
        assert_eq!(
            observe(&mut t, cams(vec![])),
            [("end".to_owned(), EventKind::Motion)]
        );
    }

    /// Regression (2026-11-26): cleanup over the threshold with nothing left to
    /// delete was only a log line; recording stopped when the disk filled and
    /// nobody was told. Now it is the disk-low event, said before it happens.
    #[test]
    fn cleanup_with_nothing_left_to_delete_raises_disk_low_before_the_disk_is_full() {
        let gib: u64 = 1 << 30;
        let root = PathBuf::from("/srv/rec");
        let mut tracker = HealthTracker::default();
        let roomy = HealthSnapshot {
            drives: vec![(root.clone(), Some((100 * gib, 20 * gib)))],
            ..HealthSnapshot::default()
        };
        assert!(
            tracker.observe(&roomy).is_empty(),
            "20 GB free and cleanup fine: nothing"
        );
        let stuck = HealthSnapshot {
            cleanup_stuck: vec![root.clone()],
            ..roomy.clone()
        };
        let changes = tracker.observe(&stuck);
        let [HealthChange::Start(spec)] = changes.as_slice() else {
            panic!("one event: {changes:?}");
        };
        assert_eq!(spec.kind, EventKind::DiskLow);
        assert!(spec
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("no older recordings left to delete"));
        tracker.started(spec, 7);
        let changes = tracker.observe(&roomy);
        assert_eq!(
            changes,
            vec![HealthChange::End(7)],
            "cleanup working again: it ends"
        );
    }

    #[test]
    fn a_missing_location_is_one_event_that_explains_its_cameras_failures() {
        let missing = |cameras: Vec<CameraHealth>, gone: bool| HealthSnapshot {
            cameras,
            drives: vec![],
            missing_storage: if gone {
                vec![(
                    PathBuf::from("/mnt/nas/rec"),
                    "/mnt/nas is not mounted".into(),
                )]
            } else {
                vec![]
            },
            plugins: vec![],
            cleanup_stuck: vec![],
            backup_failing: vec![],
            backup_stream_changed: vec![],
            plugin_lagging: vec![],
            archive_failing: None,
            index_failing: None,
            disk_optimization: None,
        };
        let blocked = || {
            let mut cam = camera("a", "streaming", Some("failed"));
            cam.storage_missing = true;
            cam
        };
        let mut t = HealthTracker::default();
        assert_eq!(
            observe(&mut t, missing(vec![blocked()], true)),
            [("start".to_owned(), EventKind::StorageMissing)]
        );
        assert!(
            observe(&mut t, missing(vec![blocked()], true)).is_empty(),
            "no recording_failed for a camera whose location is missing"
        );
        let back = observe(
            &mut t,
            missing(
                vec![camera("a", "recording_ready", Some("recording"))],
                false,
            ),
        );
        assert_eq!(
            back.len(),
            1,
            "the event ends when the location is back: {back:?}"
        );
    }

    #[test]
    fn disk_low_has_hysteresis() {
        const GB: u64 = 1024 * 1024 * 1024;
        let drive = |available: u64| HealthSnapshot {
            cameras: vec![],
            drives: vec![(PathBuf::from("/rec"), Some((50 * GB, available)))],
            missing_storage: vec![],
            plugins: vec![],
            cleanup_stuck: vec![],
            backup_failing: vec![],
            backup_stream_changed: vec![],
            plugin_lagging: vec![],
            archive_failing: None,
            index_failing: None,
            disk_optimization: None,
        };
        let mut t = HealthTracker::default();
        assert!(observe(&mut t, drive(40 * GB)).is_empty());
        assert_eq!(
            observe(&mut t, drive(GB)),
            [("start".to_owned(), EventKind::DiskLow)]
        );
        // 2.5 GB free: no longer below the line, not yet clearly above it.
        assert!(observe(&mut t, drive(5 * GB / 2)).is_empty());
        assert_eq!(observe(&mut t, drive(40 * GB)).len(), 1);
    }

    #[test]
    fn a_stopped_plugin_is_one_event_until_it_answers_again() {
        let mut tracker = HealthTracker::default();
        let offline = |offline: bool| HealthSnapshot {
            plugins: offline
                .then(|| PluginHealth {
                    id: "motion".into(),
                    name: "Motion detection".into(),
                    offline: true,
                    detail: Some("Could not connect".into()),
                })
                .into_iter()
                .collect(),
            ..HealthSnapshot::default()
        };
        assert!(observe(&mut tracker, offline(false)).is_empty());
        let started = tracker.observe(&offline(true));
        let [HealthChange::Start(spec)] = started.as_slice() else {
            panic!("one start: {started:?}");
        };
        assert_eq!(spec.kind, EventKind::PluginOffline);
        assert_eq!(spec.camera_id, None);
        assert_eq!(
            spec.detail.as_deref(),
            Some("Motion detection: Could not connect")
        );
        tracker.started(spec, 7);
        assert!(observe(&mut tracker, offline(true)).is_empty(), "one event");
        // Answering again, switched off or removed: no longer offline.
        assert_eq!(tracker.observe(&offline(false)), vec![HealthChange::End(7)]);
    }

    #[test]
    fn a_changed_backup_stream_is_one_event_per_camera_until_it_is_back() {
        let mut tracker = HealthTracker::default();
        let changed = |cameras: &[&str]| HealthSnapshot {
            backup_stream_changed: cameras
                .iter()
                .map(|id| (id.to_string(), "4.0 Mbit/s (priced 1.0 Mbit/s)".to_owned()))
                .collect(),
            ..HealthSnapshot::default()
        };
        let started = tracker.observe(&changed(&["cam-1"]));
        let [HealthChange::Start(spec)] = started.as_slice() else {
            panic!("one start: {started:?}");
        };
        assert_eq!(spec.kind, EventKind::BackupStreamChanged);
        assert_eq!(spec.camera_id.as_deref(), Some("cam-1"));
        tracker.started(spec, 11);
        assert!(
            observe(&mut tracker, changed(&["cam-1"])).is_empty(),
            "one event"
        );
        assert_eq!(tracker.observe(&changed(&[])), vec![HealthChange::End(11)]);
    }

    #[test]
    fn a_failing_backup_is_one_event_per_camera_until_it_is_backed_up_again() {
        let mut tracker = HealthTracker::default();
        let failing = |cameras: &[&str]| HealthSnapshot {
            backup_failing: cameras
                .iter()
                .map(|id| {
                    (
                        id.to_string(),
                        "Not connected to the backup server.".to_owned(),
                    )
                })
                .collect(),
            ..HealthSnapshot::default()
        };
        assert!(observe(&mut tracker, failing(&[])).is_empty());
        let started = tracker.observe(&failing(&["cam-1"]));
        let [HealthChange::Start(spec)] = started.as_slice() else {
            panic!("one start: {started:?}");
        };
        assert_eq!(spec.kind, EventKind::BackupFailed);
        assert_eq!(spec.camera_id.as_deref(), Some("cam-1"));
        assert_eq!(
            spec.detail.as_deref(),
            Some("Not connected to the backup server.")
        );
        tracker.started(spec, 9);
        assert!(
            observe(&mut tracker, failing(&["cam-1"])).is_empty(),
            "one event"
        );
        assert_eq!(tracker.observe(&failing(&[])), vec![HealthChange::End(9)]);
    }

    #[test]
    fn a_plugin_too_slow_to_reach_is_one_event_per_camera_until_it_keeps_up() {
        use crate::plugin_host::lag::LaggingBinding;
        let mut tracker = HealthTracker::default();
        let lagging = |on: bool| HealthSnapshot {
            plugin_lagging: on
                .then(|| LaggingBinding {
                    server: "hosted.example".into(),
                    name: "Example plugin".into(),
                    camera_id: "cam-1".into(),
                    percent_lost: 20,
                })
                .into_iter()
                .collect(),
            ..HealthSnapshot::default()
        };
        assert!(observe(&mut tracker, lagging(false)).is_empty());
        let started = tracker.observe(&lagging(true));
        let [HealthChange::Start(spec)] = started.as_slice() else {
            panic!("one start: {started:?}");
        };
        assert_eq!(spec.kind, EventKind::PluginLagging);
        assert_eq!(spec.camera_id.as_deref(), Some("cam-1"));
        assert!(spec
            .detail
            .as_deref()
            .is_some_and(|d| d.starts_with("Example plugin: 20% of the video")));
        tracker.started(spec, 11);
        assert!(observe(&mut tracker, lagging(true)).is_empty(), "one event");
        assert_eq!(
            tracker.observe(&lagging(false)),
            vec![HealthChange::End(11)]
        );
    }

    fn app_state(config: crate::config::AppConfig, dir: &std::path::Path) -> Arc<RwLock<AppState>> {
        Arc::new(RwLock::new(AppState::with_database(
            config,
            dir.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )))
    }

    #[tokio::test(start_paused = true)]
    async fn the_watch_reports_the_start_and_a_missing_location_until_it_is_back() {
        use crate::storage_guard::Readiness;
        let dir = std::env::temp_dir().join(format!("nw-health-{}", uuid::Uuid::new_v4()));
        let root = dir.join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let mut config = crate::config::AppConfig::default();
        config.recording.storage_path = root.to_string_lossy().into_owned();
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://127.0.0.1:9/live");
        camera.id = "gate".into();
        camera.recording.local.enabled = true;
        camera.recording.local.storage_path = Some(root.to_string_lossy().into_owned());
        config.cameras.push(camera);
        let state = app_state(config, &dir);
        let hub = Arc::new(EventHub::new(Arc::new(std::sync::Mutex::new(
            crate::db::connection::open_in_memory().unwrap(),
        ))));
        let (shutdown, shutdown_rx) = broadcast::channel(1);
        let task = tokio::spawn(run(Arc::clone(&state), Arc::clone(&hub), shutdown_rx));

        tokio::task::yield_now().await;
        let started = hub.since(0).notices;
        assert!(
            started
                .iter()
                .any(|n| n.event.kind == EventKind::BackendStarted
                    && n.event
                        .detail
                        .as_deref()
                        .is_some_and(|d| d.starts_with("NeuroWatch "))),
            "the start is reported at once: {started:?}"
        );
        // The drive is gone: one event with the reason, however many polls pass.
        state
            .read()
            .await
            .storage
            .set(&root, Readiness::Missing("unplugged".into()));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let open = loop {
            let open = hub.open_events();
            if !open.is_empty() {
                break open;
            }
            assert!(std::time::Instant::now() < deadline, "no storage event");
            tokio::time::sleep(Duration::from_secs(5)).await;
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!(open[0].kind, EventKind::StorageMissing);
        assert_eq!(open[0].detail.as_deref(), Some("unplugged"));
        // Back again: the event ends.
        state.read().await.storage.set(&root, Readiness::Ready);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !hub.open_events().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the event never ended"
            );
            tokio::time::sleep(Duration::from_secs(5)).await;
            std::thread::sleep(Duration::from_millis(2));
        }
        // Long enough for the open-event refresh (every twelfth poll) to run.
        for _ in 0..14 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            std::thread::sleep(Duration::from_millis(2));
        }
        shutdown.send(()).unwrap();
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_camera_that_stays_down_after_going_offline_and_failures_that_clear_are_tracked() {
        let mut t = HealthTracker::default();
        // Unauthorized counts as offline; "streaming" or "recording_ready" ends it.
        let unauthorized = || {
            cams(vec![camera(
                "a",
                crate::pipeline::supervisor::UNAUTHORIZED,
                None,
            )])
        };
        assert_eq!(observe(&mut t, unauthorized()).len(), 1);
        assert!(observe(&mut t, cams(vec![camera("a", "connecting", None)])).is_empty());
        assert_eq!(
            observe(&mut t, cams(vec![camera("a", "recording_ready", None)])).len(),
            1
        );
        // A recording that recovers before the second poll never alerts.
        let mut t = HealthTracker::default();
        observe(&mut t, cams(vec![camera("b", "streaming", Some("failed"))]));
        assert!(observe(
            &mut t,
            cams(vec![camera("b", "streaming", Some("recording"))])
        )
        .is_empty());
        assert!(
            observe(&mut t, cams(vec![camera("b", "streaming", Some("failed"))])).is_empty(),
            "the count starts over"
        );
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024 / 2), "1.5 GB");
    }

    /// A location whose cameras record to the failover folder
    /// (`recording::failover`) is one "Recording storage missing" event that
    /// says recording continues, also when its drive is there but full; with
    /// the failover folder gone, the plain events as before.
    /// One of several recording drives (`recording::pool`) that goes missing,
    /// or can no longer be written, is an event saying where recording goes on.
    #[tokio::test]
    async fn a_lost_recording_drive_is_one_event_saying_recording_continues() {
        use crate::storage_guard::Readiness;
        let base = std::env::temp_dir().join(format!("nw-health-pool-{}", uuid::Uuid::new_v4()));
        let (a, b) = (base.join("a"), base.join("b"));
        let mut config = crate::config::AppConfig::default();
        config.recording.storage_path = a.to_string_lossy().into_owned();
        config.recording.extra_storage_paths = vec![b.to_string_lossy().into_owned()];
        let st = AppState::new(
            config,
            base.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
        );
        st.storage
            .set(&b, Readiness::Missing("b is not there".into()));
        let state = Arc::new(RwLock::new(st));

        let found = snapshot(&state).await.missing_storage;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, b);
        assert_eq!(
            found[0].1,
            "b is not there; recording continues on the other recording drives"
        );

        // There, but read-only.
        {
            let mut st = state.write().await;
            st.storage.set(&b, Readiness::Ready);
            st.pool_drives = vec![crate::recording::pool::Drive {
                root: b.clone(),
                ready: true,
                problem: Some("read-only".into()),
                settling: false,
                space: None,
                recorded_bytes: 0,
                recent_bytes: 0,
            }];
        }
        let found = snapshot(&state).await.missing_storage;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].1.contains("read-only"), "{found:?}");
        assert!(found[0].1.contains("recording continues"), "{found:?}");

        // Every drive gone: nothing claims that recording continues.
        {
            let mut st = state.write().await;
            st.pool_drives.clear();
            st.storage
                .set(&a, Readiness::Missing("a is not there".into()));
            st.storage
                .set(&b, Readiness::Missing("b is not there".into()));
        }
        let found = snapshot(&state).await.missing_storage;
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|(_, why)| !why.contains("continues")));
        let _ = std::fs::remove_dir_all(base);
    }

    #[tokio::test]
    async fn a_failed_over_location_is_one_event_saying_recording_continues() {
        use crate::storage_guard::Readiness;
        let base = std::env::temp_dir().join(format!("nw-health-fo-{}", uuid::Uuid::new_v4()));
        let (main, spare) = (base.join("main"), base.join("spare"));
        let mut config = crate::config::AppConfig::default();
        config.recording.storage_path = main.to_string_lossy().into_owned();
        config.recording.failover_path = Some(spare.to_string_lossy().into_owned());
        let mut st = AppState::new(
            config,
            base.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
        );
        st.storage
            .set(&main, Readiness::Missing("main is gone".into()));
        st.failover.activate(&main, "main is gone".into(), 1);
        let state = Arc::new(RwLock::new(st));

        let found = snapshot(&state).await.missing_storage;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, main);
        assert!(
            found[0].1.ends_with(&format!(
                "recording continues in the failover folder {}",
                spare.display()
            )),
            "{}",
            found[0].1
        );
        let mut tracker = HealthTracker::default();
        let changes = tracker.observe(&HealthSnapshot {
            missing_storage: found,
            ..HealthSnapshot::default()
        });
        let [HealthChange::Start(spec)] = changes.as_slice() else {
            panic!("one event: {changes:?}");
        };
        assert_eq!(spec.kind, EventKind::StorageMissing);

        // Drive there but full: still the one event.
        {
            let st = state.write().await;
            st.storage.set(&main, Readiness::Ready);
        }
        state
            .write()
            .await
            .failover
            .activate(&main, "its drive is full (12 MB free)".into(), 1);
        let found = snapshot(&state).await.missing_storage;
        assert_eq!(found.len(), 1);
        assert!(found[0].1.contains("full"));

        // The failover folder is gone too: the plain "missing" events.
        {
            let st = state.write().await;
            st.storage
                .set(&main, Readiness::Missing("main is gone".into()));
            st.storage
                .set(&spare, Readiness::Missing("spare is gone".into()));
        }
        let found = snapshot(&state).await.missing_storage;
        assert_eq!(
            found,
            vec![
                (main.clone(), "main is gone".to_owned()),
                (spare.clone(), "spare is gone".to_owned())
            ]
        );
        let _ = std::fs::remove_dir_all(base);
    }
}
