//! Shared application state — cameras, supervisor lifecycle, config persistence.
//!
//! Each configured camera has an encoded **ingest** ([`IngestSupervisor`]):
//! its status and its recording, never decoding. A **desktop view**
//! ([`PipelineSupervisor`]) decodes a camera only while a desktop UI's
//! renewable lease ([`AppState::set_view_demand`]) shows it; a UI that
//! closes, hides the wall or stops renewing (crashes) releases it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nw_core::camera::{CameraConfig, CameraId};
use nw_core::control_plane::{CameraAssignment, Lease, CONTROL_PROTOCOL_VERSION};
use nw_core::traits::{EventBus, LogEventBus};
use time::OffsetDateTime;
use tokio::sync::watch;

use crate::assignment::{AssignmentError, AssignmentRegistry, LocalAssignmentRegistry};
use crate::config::AppConfig;
use crate::pipeline::reachability::Reachability;
use crate::pipeline::{
    hwaccel::HwAccelKind,
    ingest::IngestSupervisor,
    supervisor::{PipelineSupervisor, StreamInfo},
};
use crate::playback::session::PlaybackSession;
use crate::recording::supervisor::RecordingSupervisor;
use crate::stats::StreamHealthRegistry;
use crate::taps::{FrameTap, KeyframeSink};
use nw_core::json::ValueExt;

pub struct AppState {
    pub config: AppConfig,
    pub config_path: PathBuf,
    pub hwaccel: HwAccelKind,
    pub db: Arc<Mutex<rusqlite::Connection>>,
    /// Recording state machine — tracks which cameras are actively recording.
    pub recording: RecordingSupervisor,
    recording_intervals: crate::recording::event_retention::EligibilityClock,
    /// Active playback sessions keyed by session_id.
    pub playback_sessions: HashMap<String, PlaybackSession>,
    event_bus: Arc<dyn EventBus>,
    assignment_registry: Arc<dyn AssignmentRegistry>,
    assignment_generations: HashMap<CameraId, u64>,
    stop_txs: HashMap<CameraId, watch::Sender<bool>>,
    /// Supervisor threads, so shutdown can wait (bounded) for recordings to finalize.
    supervisor_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Receiving end of each supervisor's state watch channel.
    /// `watch::Receiver::borrow()` is non-blocking — safe to call while holding the RwLock.
    supervisor_state_rx: HashMap<CameraId, watch::Receiver<String>>,
    /// Receiving end of each supervisor stream-info (codec, resolution) channel.
    supervisor_stream_info_rx: HashMap<CameraId, watch::Receiver<StreamInfo>>,
    /// Live-view stream per camera: a selector for `CameraConfig::stream_url`.
    /// Absent means the sub stream, which keeps multi-camera walls light.
    live_stream: HashMap<CameraId, String>,
    /// Cameras whose stream was switched and whose view has not started since:
    /// it goes first (`pipeline::catch_up`).
    switched: HashSet<CameraId>,
    /// The views that are catching up with their camera.
    catching_up: crate::pipeline::catch_up::Places,
    /// Encoded ingest per camera: status and recording.
    ingest: HashMap<CameraId, IngestHandle>,
    /// Cameras whose desktop view (decoder) is running.
    views: HashSet<CameraId>,
    /// Set when a camera's latest desktop view supervisor has exited.
    view_ended: HashMap<CameraId, Arc<AtomicBool>>,
    /// Desktop UIs' view leases: which cameras each shows, until when.
    view_demand: HashMap<String, (HashSet<CameraId>, Instant)>,
    /// Streams kept decoding for plugins (`always_decode`), by camera and
    /// stream selector, with the URL each decodes.
    always_decoders: HashMap<(CameraId, String), (String, crate::streams::always::AlwaysDecoder)>,
    /// Whether each running desktop view shows an always-on decoder's pictures.
    view_borrows: HashMap<CameraId, bool>,
    /// Which camera each desktop UI listens to live, until when (its lease).
    audio_demand: HashMap<String, (CameraId, Instant)>,
    /// The camera played live on this computer's audio output, if any.
    live_audio: Option<(CameraId, watch::Sender<bool>)>,
    /// Cameras asked to record whose source has no compressed video to keep.
    recording_unsupported: HashSet<CameraId>,
    /// Recording locations' readiness (`crate::storage_guard`).
    pub storage: Arc<crate::storage_guard::StorageGuard>,
    /// Recording locations over the disk threshold where cleanup found
    /// nothing more to delete (`recording::retention`): recording there stops
    /// when the disk is full, so health and diagnostics say so.
    pub cleanup_stuck: std::collections::HashSet<std::path::PathBuf>,
    /// Cameras that keep only footage with events and whose detector has
    /// reported nothing for a day (`recording::retention`).
    pub detector_silent: std::collections::HashSet<CameraId>,
    /// Cameras asked to record whose location is missing, with why.
    storage_blocked: HashMap<CameraId, String>,
    /// Where manual recordings are kept for the next start
    /// (`recording::manual`); `None`: not kept (tests).
    manual_recordings: Option<PathBuf>,
    /// The archive tier's mover (`recording::archive`).
    pub archive: Arc<crate::recording::archive::Archive>,
    /// Recording locations whose cameras record to the failover folder
    /// (`recording::failover`); empty unless one is configured.
    pub failover: crate::recording::failover::Failover,
    /// Where cameras recording to the recording folder record when there
    /// are several recording drives (`recording::pool`); shared with the
    /// segment writers.
    pub placement: Arc<crate::recording::pool::Placement>,
    /// The recording drives as the last periodic check found them.
    pub pool_drives: Vec<crate::recording::pool::Drive>,
    /// When the placement was last made: the local date and the drives
    /// cameras could be placed on.
    pool_planned: Option<(String, Vec<PathBuf>)>,
    /// Recording drives that could not be used, with since when each has
    /// worked again (`None`: it still does not).
    pool_returning: HashMap<PathBuf, Option<Instant>>,
    /// Registry of per-camera renderer/decoder health counters, shared with
    /// active supervisors and read by the stats aggregator.
    pub stream_health: Arc<StreamHealthRegistry>,
    /// Shared camera connections, one per stream (`crate::streams`).
    pub streams: Arc<crate::streams::StreamHubs>,
    /// No desktop UI: camera pipelines skip the SHM ring and convert frames
    /// only when a [`FrameTap`] wants them.
    headless: bool,
    /// Optional consumer of decoded frames (see [`crate::taps`]).
    frame_tap: Option<Arc<dyn FrameTap>>,
    /// Optional consumer of each recording ingest's keyframes.
    keyframe_sink: Option<Arc<dyn KeyframeSink>>,
    /// Per camera, shared by its ingest and desktop view (and kept across
    /// their restarts): whoever gets data first ends the other's backoff.
    reachability: HashMap<CameraId, Arc<Reachability>>,
    /// Clip export jobs, shared by every client (desktop IPC, web portal).
    pub exports: Arc<crate::export::ExportService>,
    /// Motion, camera analytics, health and bookmarks ([`crate::events`]).
    pub events: Arc<crate::events::EventHub>,
    /// The cameras' own events over ONVIF ([`crate::onvif_events`]).
    pub onvif_events: Arc<crate::onvif_events::OnvifEvents>,
    /// Opt-in analysis decoders, independent of desktop views and recording.
    pub ptz: Arc<crate::ptz::PtzService>,
    /// Alert notifications (`crate::alerts`).
    pub alerts: Arc<crate::alerts::AlertService>,
    /// MQTT and Home Assistant (`crate::mqtt`).
    pub mqtt: Arc<crate::mqtt::MqttService>,
    /// The RTSP restreaming server (`crate::restream`); off unless switched on.
    pub restream: Arc<crate::restream::RestreamService>,
    /// Signed-in local accounts (`crate::accounts`).
    pub sessions: Arc<crate::accounts::Sessions>,
    /// Who did what (`crate::audit`): written on its own thread.
    pub audit: Arc<crate::audit::AuditLog>,
    /// Two-way audio: who talks through which camera (`crate::talk`).
    pub talk: Arc<crate::talk::TalkService>,
    /// Analytics plugin sessions (`crate::plugin_host`).
    pub plugins: Arc<crate::plugin_host::PluginHost>,
    pub snapshots: Arc<crate::snapshot::SnapshotService>,
    /// Camera picture health: its status, settings and requests
    /// (`crate::picture_health`); its checks run on their own worker.
    pub picture_health: Arc<crate::picture_health::PictureHealth>,
    /// Cloud Backup's latest status (set by `crate::cloud::backup`; "off"
    /// without a cloud link or plan): health events, `system.status`.
    pub backup: Arc<crate::cloud::backup::BackupStatus>,
    /// Which physical camera is behind each configured one (`camera_identity`).
    pub identities: Arc<crate::camera_identity::CameraIdentities>,
    /// The license: how many cameras may be added (`crate::license`). The
    /// Free tier until startup has read it; only an ended trial stops a
    /// running camera (`check_trial_end`).
    pub license: crate::license::LicenseState,
    /// Offline cameras found at another address (`camera_recovery`).
    pub relocation: Arc<crate::camera_recovery::CameraRecovery>,
    /// The recording proof's on-demand check and latest results
    /// (`recording::proof`).
    pub proof: Arc<crate::recording::proof::ProofService>,
    /// Each camera's security check (`camera_security`).
    pub security: Arc<crate::camera_security::CameraSecurity>,
    /// The latest retention forecast (`recording::retention_forecast`),
    /// measured in the background and read by `storage.retention_forecast`.
    pub retention_forecast: Arc<crate::recording::retention_forecast::ForecastCache>,
    /// What NeuroWatch keeps on this computer, as last measured, and the
    /// removal under way (`disk_use`).
    pub disk_use: Arc<crate::disk_use::DiskUse>,
}

impl AppState {
    // Start-up only (called from `runtime::main` before anything records): the
    // recorder cannot run without its recording index.
    #[allow(clippy::expect_used)]
    pub fn new(config: AppConfig, config_path: PathBuf, hwaccel: HwAccelKind) -> Self {
        // This crate's tests never touch the user's real recording index.
        #[cfg(test)]
        let db = crate::db::connection::open_in_memory();
        #[cfg(not(test))]
        let db = crate::db::connection::open_db();
        Self::with_database(
            config,
            config_path,
            hwaccel,
            db.expect("Failed to open SQLite database"),
        )
    }

    /// Like [`Self::new`], with the given recording index (tests of other
    /// crates pass [`crate::db::connection::open_in_memory`]).
    pub fn with_database(
        config: AppConfig,
        config_path: PathBuf,
        hwaccel: HwAccelKind,
        db: rusqlite::Connection,
    ) -> Self {
        let db = Arc::new(Mutex::new(db));
        let events = Arc::new(crate::events::EventHub::new(Arc::clone(&db)));
        let audit = Arc::new(crate::audit::AuditLog::new(Arc::clone(&db)));
        let streams = Arc::new(crate::streams::StreamHubs::default());
        let snapshots = Arc::new(crate::snapshot::SnapshotService::new(Arc::clone(&streams)));
        let plugins = Arc::new(crate::plugin_host::PluginHost::with_database(Arc::clone(
            &db,
        )));
        crate::camera_tls::sync_all(config.cameras.iter().chain(&config.cameras_over_limit));
        let signing_key = crate::export::signing::key_path(&config_path);
        let unfinished_pack = config_path.with_file_name("evidence-pack.unfinished.json");
        let mut state = Self {
            config,
            config_path,
            hwaccel,
            db,
            recording: RecordingSupervisor::new(),
            recording_intervals: crate::recording::event_retention::EligibilityClock::default(),
            playback_sessions: HashMap::new(),
            event_bus: Arc::new(LogEventBus),
            assignment_registry: Arc::new(LocalAssignmentRegistry::new()),
            assignment_generations: HashMap::new(),
            stop_txs: HashMap::new(),
            supervisor_tasks: Vec::new(),
            supervisor_state_rx: HashMap::new(),
            supervisor_stream_info_rx: HashMap::new(),
            live_stream: HashMap::new(),
            switched: HashSet::new(),
            catching_up: Default::default(),
            ingest: HashMap::new(),
            views: HashSet::new(),
            view_ended: HashMap::new(),
            view_demand: HashMap::new(),
            always_decoders: HashMap::new(),
            view_borrows: HashMap::new(),
            audio_demand: HashMap::new(),
            live_audio: None,
            recording_unsupported: HashSet::new(),
            storage: Arc::default(),
            cleanup_stuck: std::collections::HashSet::new(),
            detector_silent: std::collections::HashSet::new(),
            storage_blocked: HashMap::new(),
            manual_recordings: None,
            archive: Arc::default(),
            failover: crate::recording::failover::Failover::default(),
            placement: Arc::default(),
            pool_drives: Vec::new(),
            pool_planned: None,
            pool_returning: HashMap::new(),
            stream_health: Arc::new(StreamHealthRegistry::new()),
            streams,
            headless: false,
            frame_tap: None,
            keyframe_sink: None,
            reachability: HashMap::new(),
            exports: Arc::new(
                crate::export::ExportService::new()
                    .with_drawing_history(plugins.overlays.history.clone())
                    .with_signing_key(signing_key)
                    .with_unfinished_pack_note(unfinished_pack),
            ),
            events,
            onvif_events: Arc::new(crate::onvif_events::OnvifEvents::new()),
            ptz: Arc::new(crate::ptz::PtzService::default()),
            alerts: Arc::new(crate::alerts::AlertService::default()),
            mqtt: Arc::new(crate::mqtt::MqttService::default()),
            restream: Arc::new(crate::restream::RestreamService::default()),
            sessions: Arc::new(crate::accounts::Sessions::default()),
            audit,
            talk: Arc::new(crate::talk::TalkService::default()),
            plugins,
            snapshots,
            picture_health: Arc::new(crate::picture_health::PictureHealth::new(
                crate::picture_health::default_root(),
            )),
            backup: Arc::default(),
            identities: Arc::default(),
            license: crate::license::LicenseState::unloaded(),
            relocation: Arc::default(),
            proof: Arc::default(),
            security: Arc::default(),
            retention_forecast: Arc::default(),
            disk_use: Arc::default(),
        };
        state.sync_pool();
        state
    }

    /// Install a consumer of decoded frames, before the cameras start.
    pub fn set_frame_tap(&mut self, tap: Arc<dyn FrameTap>) {
        self.frame_tap = Some(tap);
    }

    /// Install a consumer of recorded keyframes, before the cameras start.
    pub fn set_keyframe_sink(&mut self, sink: Arc<dyn KeyframeSink>) {
        self.keyframe_sink = Some(sink);
    }

    pub fn set_headless(&mut self, headless: bool) {
        self.headless = headless;
    }

    /// Started without a desktop UI (`NW_HEADLESS=1`).
    pub fn headless(&self) -> bool {
        self.headless
    }

    /// Start (or restart) a camera: its ingest, and its desktop view if a
    /// desktop UI shows it. Used when a camera is added or its config changed.
    pub fn spawn_supervisor(&mut self, cam: &CameraConfig) {
        // First: whatever reads the camera from now on is masked as it is
        // configured now, and connections masked otherwise are closed.
        self.streams.set_privacy_masks(&cam.id, &cam.privacy_masks);
        self.restart_ingest(cam);
        if self.desired_views().contains(&cam.id) {
            self.spawn_view(cam);
        }
    }

    /// Keep manual recordings in `path`, so they survive a restart.
    pub fn keep_manual_recordings_in(&mut self, path: PathBuf) {
        self.manual_recordings = Some(path);
    }

    /// Record `cam` because someone asked to (`recording.start`): to its
    /// folder, only while that location is really there. The camera's ingest
    /// is not restarted here.
    pub fn start_manual_recording(&mut self, cam: &CameraConfig) -> Result<PathBuf, String> {
        let storage_dir = if own_folder(cam).is_some() {
            let storage_dir = self.local_recording_output_dir(cam);
            let root = self.camera_storage_root(cam);
            self.prepare_recording_dir(&root, &storage_dir)?
        } else {
            self.prepare_pool_dir(cam)?
        };
        self.recording.start(cam.id.clone(), storage_dir.clone());
        if let Some(path) = &self.manual_recordings {
            crate::recording::manual::remember(path, &cam.id);
        }
        Ok(storage_dir)
    }

    /// `cam_id` is no longer recorded by hand (stopped, or removed).
    pub fn forget_manual_recording(&mut self, cam_id: &str) {
        if let Some(path) = &self.manual_recordings {
            crate::recording::manual::forget(path, cam_id);
        }
    }

    /// At start, before the cameras': record again what was started by hand
    /// before the recorder stopped; how many cameras.
    pub fn restore_manual_recordings(&mut self) -> usize {
        let Some(path) = self.manual_recordings.clone() else {
            return 0;
        };
        let mut restored = 0;
        for id in crate::recording::manual::read(&path) {
            let Some(cam) = self.config.cameras.iter().find(|cam| cam.id == id).cloned() else {
                crate::recording::manual::forget(&path, &id);
                continue;
            };
            match self.start_manual_recording(&cam) {
                Ok(_) => {}
                Err(reason) => {
                    // Still wanted: recorded once its location is back.
                    tracing::warn!(cam_id = %id, reason = %reason, "A manual recording waits for its location");
                    let storage_dir = self.local_recording_output_dir(&cam);
                    self.recording.start(cam.id.clone(), storage_dir);
                }
            }
            restored += 1;
        }
        if restored > 0 {
            tracing::info!(
                cameras = restored,
                "Recording again what was started by hand"
            );
        }
        restored
    }

    /// (Re)start the camera's encoded ingest, picking up recording changes.
    /// Desktop views and browser live view are not touched.
    pub fn restart_ingest(&mut self, cam: &CameraConfig) {
        // Its connections check `rtsps://` certificates as its settings say now.
        crate::camera_tls::sync(cam);
        if !self.records_to_pool(cam) {
            self.placement.forget(&cam.id);
        }
        self.recording_intervals.observe(&cam.id, "", false, 0);
        if let Some(old) = self.ingest.remove(&cam.id) {
            let _ = old.stop_tx.send(true);
        }
        if let Some(sink) = &self.keyframe_sink {
            sink.forget(&cam.id);
        }
        self.snapshots.forget(&cam.id);
        self.storage_blocked.remove(&cam.id);
        // Global setting: automatically enable local recording for every camera.
        // Manual recording sessions take precedence and are preserved.
        if self.config.recording.local_all_cameras && !self.recording.wants_recording(&cam.id) {
            match self.prepare_pool_dir(cam) {
                Ok(storage_dir) => self
                    .recording
                    .start_global_all_local(cam.id.clone(), storage_dir),
                Err(reason) => {
                    tracing::warn!(cam_id = %cam.id, reason = %reason, "Camera streams without recording: its recording location is unavailable");
                    self.storage_blocked.insert(cam.id.clone(), reason);
                }
            }
        }
        self.reconcile_configured_local_recording(cam);
        if crate::recording::policy::current_mode(cam) == nw_core::camera::RecordingMode::Off {
            self.recording.pause_automatic(&cam.id);
        }

        let (stop_tx, stop_rx) = watch::channel(false);
        let (state_tx, state_rx) = watch::channel("connecting".to_owned());
        let (stream_info_tx, info_rx) = watch::channel(StreamInfo::default());
        let mut ingest = IngestSupervisor::new(
            cam.clone(),
            Arc::clone(&self.event_bus),
            stop_rx,
            state_tx,
            stream_info_tx,
        )
        .with_health_counters(self.stream_health.counters_for(&cam.id))
        .with_stream_hubs(Arc::clone(&self.streams));
        ingest = ingest.with_reachability(self.reachability_of(&cam.id));
        ingest = ingest.with_keyframes(Arc::new(crate::snapshot::KeyframeFanout {
            local: Arc::clone(&self.snapshots),
            cloud: self.keyframe_sink.clone(),
        }));
        self.recording_unsupported.remove(&cam.id);
        // A recording that started before its location failed over (or came
        // back) records in the right folder from now on.
        self.route_recording(cam);
        // Last check before the ingest is given a folder (manual recordings
        // included): the location's cached readiness, kept current by
        // `run_storage_checks`.
        let recording_path = self
            .recording
            .recording_storage_path(&cam.id)
            .cloned()
            .filter(|path| {
                let root = self.storage_root_of(cam, path);
                match self
                    .storage
                    .status(&root)
                    .and_then(|status| status.reason().map(str::to_owned))
                {
                    Some(reason) => {
                        self.storage_blocked.insert(cam.id.clone(), reason);
                        false
                    }
                    None => true,
                }
            });
        if recording_path.is_none() {
            // Not recording: an earlier recording failure is no longer one.
            self.stream_health
                .counters_for(&cam.id)
                .recording
                .recovered();
        }
        // A USB camera is recorded from the H.264 its shared connection
        // encodes, on a computer with a hardware encoder, and only while it
        // is recorded: otherwise its desktop view reads the device itself, as
        // before. A view running on the other path starts again on this one.
        let usb_recorded = crate::streams::local::is_device(cam)
            && recording_path.is_some()
            && self.streams.capture_encodable(cam);
        if self.streams.set_capture_recorded(&cam.id, usb_recorded)
            && self.stop_txs.contains_key(&cam.id)
        {
            self.spawn_view(cam);
        }
        self.placement.started(&cam.id, recording_path.as_deref());
        ingest = ingest.with_placement(Arc::clone(&self.placement));
        if let Some(storage_path) = recording_path {
            if crate::pipeline::builder::recording_supported(&cam.url)
                || self.streams.encodes_capture(cam)
            {
                ingest = ingest.with_recording(
                    storage_path.to_string_lossy().to_string(),
                    self.config.recording.segment_minutes,
                );
            } else if let Some(reason) = crate::streams::local::unrecordable(cam) {
                tracing::warn!(cam_id = %cam.id, reason = %reason, "Recording unavailable");
                self.recording_unsupported.insert(cam.id.clone());
            } else {
                tracing::warn!(cam_id = %cam.id, "Recording unavailable: this source has no compressed video to keep");
                self.recording_unsupported.insert(cam.id.clone());
            }
        }
        self.supervisor_tasks.retain(|task| !task.is_finished());
        self.supervisor_tasks
            .push(tokio::task::spawn_blocking(move || ingest.run()));
        self.ingest.insert(
            cam.id.clone(),
            IngestHandle {
                stop_tx,
                state_rx,
                info_rx,
            },
        );
    }

    /// Start the camera's desktop view: decode it for the desktop wall.
    fn spawn_view(&mut self, cam: &CameraConfig) {
        if crate::pipeline::hwaccel::live_view_block_reason().is_some() {
            return;
        }
        if self.stop_txs.contains_key(&cam.id) {
            self.stop_view(&cam.id);
        }

        let assignment = self.local_assignment(cam);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (state_tx, state_rx) = watch::channel("connecting".to_owned());
        let (stream_info_tx, stream_info_rx) = watch::channel(StreamInfo::default());
        let startup_stop_rx = stop_rx.clone();
        let startup_state_tx = state_tx.clone();
        let effective_cam = self.effective_camera_config(cam);
        // Its stream decoded all the time: show those pictures, decode nothing.
        let borrow = self.always_decodes(&cam.id, &effective_cam.url);
        self.view_borrows.insert(cam.id.clone(), borrow);
        let switched = self.switched.remove(&cam.id);
        let health_counters = self.stream_health.counters_for(&cam.id);
        let mut supervisor = PipelineSupervisor::new(
            effective_cam,
            self.hwaccel,
            Arc::clone(&self.event_bus),
            stop_rx,
            state_tx,
            stream_info_tx,
        )
        .with_assignment(assignment.clone(), Arc::clone(&self.assignment_registry))
        .with_health_counters(Arc::clone(&health_counters))
        .with_headless(self.headless)
        .with_stream_hubs(Arc::clone(&self.streams))
        .with_borrowed_pictures(borrow)
        .with_catch_up(self.catching_up.clone(), switched);
        if let Some(tap) = self.frame_tap.clone() {
            supervisor = supervisor.with_frame_tap(tap);
        }
        supervisor = supervisor.with_reachability(self.reachability_of(&cam.id));

        // Installing a replacement can wait for the old pipeline's verified
        // teardown. Keep that wait off the Tokio worker and outside AppState's
        // write lock so status/diagnostics and other cameras remain responsive.
        //
        // A replacement (a stream switch restarts the view in place) waits
        // for that teardown for as long as the view is wanted: giving up left
        // a camera the wall shows with no decoder until the view was stopped
        // and started again (bug: frozen until the window was minimized). A
        // slow teardown (many hardware decoders closing at once) is reported
        // as `teardown_failed` meanwhile, and the view starts once it ends.
        let registry = Arc::clone(&self.assignment_registry);
        let ended = Arc::new(AtomicBool::new(false));
        let task_ended = Arc::clone(&ended);
        self.supervisor_tasks.retain(|task| !task.is_finished());
        let task = tokio::task::spawn_blocking(move || {
            let mut status_before = None;
            let installed =
                install_local_assignment(&*registry, &assignment, &startup_stop_rx, || {
                    status_before = Some(health_counters.state_snapshot());
                    health_counters.set_state("teardown_failed");
                    let _ = startup_state_tx.send("teardown_failed".to_owned());
                });
            match installed {
                Ok(true) => {
                    if let Some(before) = status_before {
                        tracing::info!(cam_id = %assignment.camera_id, "Prior desktop view stopped; the replacement starts now");
                        // The camera's own status again, unless it moved on.
                        if health_counters.state_snapshot() == "teardown_failed" {
                            health_counters.set_state(before);
                        }
                    }
                    supervisor.run();
                }
                Ok(false) => {
                    let _ = startup_state_tx.send("offline".to_owned());
                }
                Err(error) => {
                    health_counters.set_state("teardown_failed");
                    let _ = startup_state_tx.send("teardown_failed".to_owned());
                    tracing::error!(cam_id = %assignment.camera_id, %error, "Supervisor spawn skipped; assignment fence was not available");
                }
            }
            task_ended.store(true, AtomicOrdering::SeqCst);
        });
        self.supervisor_tasks.push(task);
        self.view_ended.insert(cam.id.clone(), ended);
        self.stop_txs.insert(cam.id.clone(), stop_tx);
        self.supervisor_state_rx.insert(cam.id.clone(), state_rx);
        self.supervisor_stream_info_rx
            .insert(cam.id.clone(), stream_info_rx);
        self.views.insert(cam.id.clone());
        tracing::info!(cam_id = %cam.id, name = %cam.name, "Desktop view started");
    }

    /// Send stop signal to a camera's desktop view (non-blocking).
    ///
    /// Channel handles are intentionally retained after the stop signal is sent.
    /// They are replaced when a new view is spawned, or cleared on full
    /// shutdown via `stop_all`. Retaining them lets the assignment registry fence
    /// remain observable and prevents a replacement from racing with an
    /// unquiesced teardown.
    fn stop_view(&mut self, cam_id: &CameraId) {
        self.views.remove(cam_id);
        self.view_ended.remove(cam_id);
        self.view_borrows.remove(cam_id);
        if let Some(tx) = self.stop_txs.get(cam_id) {
            let _ = tx.send(true);
            tracing::info!(cam_id = %cam_id, "Desktop view stop requested");
        }
    }

    /// Stop everything for a camera: its desktop view and its ingest.
    /// The camera's shared "it answered" signal (see [`Reachability`]).
    /// Subscribe to a camera's stream through its shared connection (opened
    /// if none is open; see [`crate::streams`]). `stream` is `main`, `sub`
    /// (the main stream when no sub stream is configured, sharing its
    /// connection) or a listed stream id. Dropping the subscription
    /// unsubscribes.
    pub fn subscribe_stream(
        &self,
        camera_id: &str,
        stream: &str,
        policy: crate::streams::SubscriberPolicy,
    ) -> Result<crate::streams::Subscription, String> {
        let camera = self
            .config
            .cameras
            .iter()
            .find(|camera| camera.id == camera_id)
            .ok_or_else(|| "Camera not found".to_owned())?;
        let url = camera
            .stream_url(stream)
            .filter(|url| !url.trim().is_empty())
            .ok_or_else(|| format!("camera has no stream '{stream}'"))?;
        let mut source = camera.clone();
        source.url = url;
        self.streams
            .subscribe(&source, policy, self.reachability.get(camera_id).cloned())
    }

    fn reachability_of(&mut self, cam_id: &CameraId) -> Arc<Reachability> {
        Arc::clone(self.reachability.entry(cam_id.clone()).or_default())
    }

    pub fn stop_supervisor(&mut self, cam_id: &CameraId) {
        self.ptz.forget(cam_id, Arc::clone(&self.events));
        self.stop_view(cam_id);
        if let Some(ingest) = self.ingest.remove(cam_id) {
            let _ = ingest.stop_tx.send(true);
        }
        if let Some(sink) = &self.keyframe_sink {
            sink.forget(cam_id);
        }
        self.snapshots.forget(cam_id);
        self.recording_unsupported.remove(cam_id);
        self.reachability.remove(cam_id);
        // A USB camera's encoded connection closes with it.
        self.streams.set_capture_recorded(cam_id, false);
    }

    /// Stop all running supervisors and playback sessions.
    pub fn stop_all(&mut self) {
        self.ptz.shutdown(Arc::clone(&self.events));
        for (cam_id, tx) in self.stop_txs.drain() {
            let _ = tx.send(true);
            tracing::info!(cam_id = %cam_id, "Desktop view stop requested (shutdown)");
        }
        for (cam_id, ingest) in self.ingest.drain() {
            let _ = ingest.stop_tx.send(true);
            tracing::info!(cam_id = %cam_id, "Ingest stop requested (shutdown)");
        }
        self.views.clear();
        self.view_ended.clear();
        self.view_demand.clear();
        Self::drop_off_thread(self.always_decoders.drain().map(|(_, (_, d))| d).collect());
        self.audio_demand.clear();
        if let Some((cam_id, stop)) = self.live_audio.take() {
            let _ = stop.send(true);
            tracing::info!(cam_id = %cam_id, "Live audio stop requested (shutdown)");
        }
        // A clip cut short by shutdown would be broken: stop and remove it.
        self.exports.cancel_all();
        self.supervisor_state_rx.clear();
        self.supervisor_stream_info_rx.clear();
        self.live_stream.clear();
        // Stop any open playback sessions.
        for (session_id, session) in self.playback_sessions.drain() {
            session.stop();
            tracing::info!(session_id = %session_id, "Playback session stopped (shutdown)");
        }
    }

    /// Supervisor threads that may still be running, for shutdown to wait on.
    pub fn take_supervisor_tasks(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        std::mem::take(&mut self.supervisor_tasks)
    }

    // -- streams decoded for plugins ------------------------------------------------

    /// Keep decoding exactly the streams cameras ask for (`always_decode`):
    /// start the missing, stop the unwanted, restart one whose URL or
    /// privacy masks changed.
    /// Cheap when nothing changed (run every second).
    pub fn reconcile_always_decoders(&mut self) {
        let mut wanted: HashMap<(CameraId, String), CameraConfig> = HashMap::new();
        let blocked = !crate::streams::enabled()
            || crate::pipeline::hwaccel::live_view_block_reason().is_some();
        if !blocked {
            for camera in &self.config.cameras {
                for selector in &camera.always_decode {
                    let Some(url) = camera.stream_url(selector) else {
                        continue;
                    };
                    // Sub without a URL of its own is Main: one decoder per stream.
                    let duplicate = wanted
                        .iter()
                        .any(|((id, _), other)| id == &camera.id && other.url == url);
                    let mut source = camera.clone();
                    source.url = url;
                    if !duplicate && crate::streams::shareable(&source) {
                        wanted.insert((camera.id.clone(), selector.clone()), source);
                    }
                }
            }
        }
        let stale: Vec<(CameraId, String)> = self
            .always_decoders
            .iter()
            .filter(|(key, (url, decoder))| {
                wanted
                    .get(*key)
                    .is_none_or(|source| &source.url != url || !decoder.masks_match(source))
            })
            .map(|(key, _)| key.clone())
            .collect();
        // Views of a camera whose always-on decoding changes are rebuilt below:
        // a view borrows those pictures, or decodes again, only when it starts.
        let mut changed: HashSet<CameraId> = stale.iter().map(|(id, _)| id.clone()).collect();
        let stopped: Vec<_> = stale
            .iter()
            .filter_map(|key| {
                tracing::info!(cam_id = %key.0, stream = %key.1, "Always-on decoder stopping");
                self.always_decoders.remove(key).map(|(_, decoder)| decoder)
            })
            .collect();
        Self::drop_off_thread(stopped);
        for (key, source) in wanted {
            if self.always_decoders.contains_key(&key) {
                continue;
            }
            let url = source.url.clone();
            match crate::streams::always::AlwaysDecoder::start(
                (*self.streams).clone(),
                source,
                key.1.clone(),
            ) {
                Ok(decoder) => {
                    tracing::info!(cam_id = %key.0, stream = %key.1, "Always-on decoder started");
                    changed.insert(key.0.clone());
                    self.always_decoders.insert(key, (url, decoder));
                }
                Err(error) => {
                    tracing::warn!(cam_id = %key.0, stream = %key.1, %error, "Could not start an always-on decoder");
                }
            }
        }
        for camera in self.config.cameras.clone() {
            if !changed.contains(&camera.id) || !self.views.contains(&camera.id) {
                continue;
            }
            let url = self.effective_camera_config(&camera).url;
            let borrow = self.always_decodes(&camera.id, &url);
            if self.view_borrows.get(&camera.id) != Some(&borrow) {
                tracing::info!(cam_id = %camera.id, borrow, "Desktop view rebuilt for the camera's always-on decoding");
                self.spawn_view(&camera);
            }
        }
    }

    /// Whether an always-on decoder runs on `url` of camera `cam_id`.
    fn always_decodes(&self, cam_id: &str, url: &str) -> bool {
        self.always_decoders
            .iter()
            .any(|((id, _), (decoded, _))| id == cam_id && decoded == url)
    }

    /// Streams being decoded for plugins right now, as `(camera, selector)`.
    pub fn always_decoded(&self) -> Vec<(CameraId, String)> {
        self.always_decoders.keys().cloned().collect()
    }

    /// Stopping a decoder waits for its thread: never on the caller's
    /// (an async worker holding the state lock).
    fn drop_off_thread(decoders: Vec<crate::streams::always::AlwaysDecoder>) {
        if decoders.is_empty() {
            return;
        }
        if let Err(error) = std::thread::Builder::new()
            .name("always-decode-stop".into())
            .spawn(move || drop(decoders))
        {
            tracing::warn!(%error, "Could not stop always-on decoders off thread");
        }
    }

    // -- desktop view leases ---------------------------------------------------------

    /// A desktop UI shows exactly `cameras` for `ttl` from now. It renews
    /// this while it shows them; letting it lapse releases them.
    pub fn set_view_demand(&mut self, client_id: &str, cameras: HashSet<CameraId>, ttl: Duration) {
        self.view_demand
            .insert(client_id.to_owned(), (cameras, Instant::now() + ttl));
        self.reconcile_views();
    }

    /// A desktop UI listens to `camera` live (or to nothing), for the same
    /// `ttl` as its view lease: a UI that closes or crashes goes silent.
    pub fn set_listen(&mut self, client_id: &str, camera: Option<CameraId>, ttl: Duration) {
        match camera {
            Some(camera) => {
                self.audio_demand
                    .insert(client_id.to_owned(), (camera, Instant::now() + ttl));
            }
            None => {
                self.audio_demand.remove(client_id);
            }
        }
        self.reconcile_audio();
    }

    /// The camera played live right now, if any.
    pub fn listening(&self) -> Option<CameraId> {
        self.live_audio.as_ref().map(|(cam_id, _)| cam_id.clone())
    }

    /// A desktop UI shows no cameras any more.
    pub fn release_view_demand(&mut self, client_id: &str) {
        let listened = self.audio_demand.remove(client_id).is_some();
        if self.view_demand.remove(client_id).is_some() {
            self.reconcile_views();
        } else if listened {
            self.reconcile_audio();
        }
    }

    /// A camera that reports `state` without a running supervisor (tests of
    /// what status reads show).
    #[cfg(test)]
    pub(crate) fn pretend_camera_state(&mut self, id: &str, state: &str) {
        let (stop_tx, _) = watch::channel(false);
        let (_, state_rx) = watch::channel(state.to_owned());
        let (_, info_rx) = watch::channel(StreamInfo::default());
        self.ingest.insert(
            id.to_owned(),
            IngestHandle {
                stop_tx,
                state_rx,
                info_rx,
            },
        );
    }

    /// Stop and drop playback sessions no client has used for too long (a
    /// crashed UI never closes its own); returns their ids.
    pub fn expire_playback_sessions(&mut self, now: Instant) -> Vec<String> {
        let idle: Vec<String> = self
            .playback_sessions
            .iter()
            .filter(|(_, session)| session.expired(now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &idle {
            if let Some(session) = self.playback_sessions.remove(id) {
                session.stop();
                tracing::info!(session_id = %id, "Playback session expired (no client used it)");
            }
        }
        idle
    }

    /// Drop leases not renewed by `now`; returns the clients that lapsed.
    pub fn expire_view_demand(&mut self, now: Instant) -> Vec<String> {
        let lapsed: Vec<String> = self
            .view_demand
            .iter()
            .filter(|(_, (_, until))| *until <= now)
            .map(|(client, _)| client.clone())
            .collect();
        let silent: Vec<String> = self
            .audio_demand
            .iter()
            .filter(|(_, (_, until))| *until <= now)
            .map(|(client, _)| client.clone())
            .collect();
        for client in &silent {
            self.audio_demand.remove(client);
        }
        if !lapsed.is_empty() {
            for client in &lapsed {
                self.view_demand.remove(client);
                self.audio_demand.remove(client);
            }
            tracing::info!(clients = lapsed.len(), "Desktop view leases lapsed");
            self.reconcile_views();
        } else if !silent.is_empty() {
            self.reconcile_audio();
        }
        lapsed
    }

    fn desired_views(&self) -> HashSet<CameraId> {
        let now = Instant::now();
        self.view_demand
            .values()
            .filter(|(_, until)| *until > now)
            .flat_map(|(cameras, _)| cameras.iter().cloned())
            .collect()
    }

    /// Run a desktop view for exactly the cameras some UI shows.
    pub fn reconcile_views(&mut self) {
        let desired = self.desired_views();
        let cameras = self.config.cameras.clone();
        for cam in &cameras {
            let started = self.views.contains(&cam.id);
            if desired.contains(&cam.id) && !started {
                self.spawn_view(cam);
            } else if desired.contains(&cam.id) && self.view_ended(&cam.id) {
                // Its supervisor exited although the view is still shown (it
                // could not take over the camera): a shown camera always has
                // a decoder, so start it again.
                tracing::warn!(cam_id = %cam.id, "Desktop view ended while still shown; starting it again");
                self.spawn_view(cam);
            } else if !desired.contains(&cam.id) && started {
                self.stop_view(&cam.id);
            }
        }
        self.reconcile_audio();
    }

    /// The camera to play live: the most recently renewed listener's, if it
    /// is still configured. One computer has one audio output.
    fn desired_audio(&self) -> Option<CameraConfig> {
        if self.headless {
            return None;
        }
        let now = Instant::now();
        let (camera, _) = self
            .audio_demand
            .values()
            .filter(|(_, until)| *until > now)
            .max_by_key(|(_, until)| *until)?;
        self.config
            .cameras
            .iter()
            .find(|c| &c.id == camera)
            .cloned()
    }

    /// Play exactly the camera some desktop UI listens to.
    pub fn reconcile_audio(&mut self) {
        let desired = self.desired_audio();
        let running = self.live_audio.as_ref().map(|(cam_id, _)| cam_id.clone());
        if desired.as_ref().map(|c| &c.id) == running.as_ref() {
            return;
        }
        if let Some((cam_id, stop)) = self.live_audio.take() {
            let _ = stop.send(true);
            tracing::info!(cam_id = %cam_id, "Live audio stop requested");
        }
        if let Some(camera) = desired {
            let (stop_tx, stop_rx) = watch::channel(false);
            let cam_id = camera.id.clone();
            let listener = crate::pipeline::audio::LiveAudio::new(camera, stop_rx)
                .with_stream_hubs(Arc::clone(&self.streams));
            if tokio::runtime::Handle::try_current().is_ok() {
                tokio::task::spawn_blocking(move || listener.run());
            } else {
                std::thread::spawn(move || listener.run());
            }
            self.live_audio = Some((cam_id, stop_tx));
        }
    }

    /// Whether the camera's latest desktop view supervisor has exited.
    fn view_ended(&self, cam_id: &str) -> bool {
        self.view_ended
            .get(cam_id)
            .is_some_and(|ended| ended.load(AtomicOrdering::SeqCst))
    }

    /// Cameras being decoded for a desktop view right now.
    pub fn active_views(&self) -> usize {
        self.views.len()
    }

    /// Which cameras a desktop view is decoding right now.
    pub fn viewed_cameras(&self) -> HashSet<CameraId> {
        self.views.clone()
    }

    /// Whether `cam_id` was asked to record but its source cannot be recorded.
    pub fn recording_unsupported(&self, cam_id: &str) -> bool {
        self.recording_unsupported.contains(cam_id)
    }

    /// Each camera's recording status (`recording.status_all`): `idle`,
    /// `starting`, `recording` or `failed`. "recording" is said only of a
    /// camera whose video reaches its file: one whose recording failed and
    /// is being retried reads `starting`, and from the third failure in a
    /// row (or when the watchdog gave up) `failed`, even while its
    /// connection is fine.
    pub fn recording_statuses(&self) -> HashMap<CameraId, String> {
        let mut map = self
            .recording
            .status_all_with_pipeline_states(&self.supervisor_states());
        for cam in &self.config.cameras {
            let status = map
                .entry(cam.id.clone())
                .or_insert_with(|| "idle".to_owned());
            // Asked to record, but there is nothing compressed to keep (a
            // V4L2 device) or nowhere to keep it: recording fails explicitly.
            if self.recording_unsupported(&cam.id) || self.storage_blocked(&cam.id).is_some() {
                *status = "failed".to_owned();
            }
        }
        for (id, status) in &mut map {
            if status == "idle" || status == "failed" {
                continue;
            }
            match self.stream_health.counters_for(id).recording.problem() {
                Some(problem) if problem.failed() => *status = "failed".to_owned(),
                Some(_) if status == "recording" => *status = "starting".to_owned(),
                _ => {}
            }
        }
        map
    }

    /// Why `cam_id`'s recording is failed, when its recorder or the
    /// watchdog said so.
    pub fn recording_failure(&self, cam_id: &CameraId) -> Option<String> {
        if !self.recording.wants_recording(cam_id) {
            return None;
        }
        if self.recording_unsupported(cam_id) {
            let usb = self
                .config
                .cameras
                .iter()
                .find(|camera| &camera.id == cam_id)
                .and_then(crate::streams::local::unrecordable);
            return Some(
                usb.unwrap_or_else(|| "this source has no compressed video to keep".to_owned()),
            );
        }
        self.stream_health
            .counters_for(cam_id)
            .recording
            .problem()
            .filter(crate::recording::progress::Problem::failed)
            .map(|problem| problem.reason)
    }

    /// What is wrong with `cam_id`'s recording although it records, if
    /// anything (the `recording_warning` event's text).
    pub fn recording_warning(&self, cam_id: &CameraId) -> Option<String> {
        if self.detector_silent.contains(cam_id) {
            return Some(
                "only footage with events is kept, and no event was reported for 24 hours: \
                 everything it records is being deleted. Check that its detection still works"
                    .to_owned(),
            );
        }
        self.stream_health.counters_for(cam_id).recording.warning()
    }

    /// [`Self::supervisor_states`] for readers that take `recording_ready`
    /// as "is being recorded" (the cloud's inventory): a camera whose
    /// recording has a problem reads `streaming`.
    pub fn reported_states(&self) -> HashMap<CameraId, String> {
        let mut states = self.supervisor_states();
        for (id, state) in &mut states {
            if state == "recording_ready"
                && self
                    .stream_health
                    .counters_for(id)
                    .recording
                    .problem()
                    .is_some()
            {
                *state = "streaming".to_owned();
            }
        }
        states
    }

    /// Each camera's status, from its ingest. `watch::Receiver::borrow()` is
    /// non-blocking — no risk of holding the RwLock across an await point.
    pub fn supervisor_states(&self) -> HashMap<CameraId, String> {
        self.ingest
            .iter()
            .map(|(id, ingest)| (id.clone(), ingest.state_rx.borrow().clone()))
            .collect()
    }

    /// Best-effort detected codec per camera.
    pub fn supervisor_codecs(&self) -> HashMap<CameraId, String> {
        self.supervisor_stream_infos()
            .into_iter()
            .map(|(id, info)| (id, info.codec))
            .collect()
    }

    /// The main stream's video codec as the camera's ingest saw it, once it
    /// connected (`StreamInfo::codec`, e.g. "H265"); None before that.
    pub fn camera_main_codec(&self, camera_id: &str) -> Option<nw_core::encoded::VideoCodec> {
        use nw_core::encoded::VideoCodec;
        match self.ingest.get(camera_id)?.info_rx.borrow().codec.as_str() {
            "H264" => Some(VideoCodec::H264),
            "H265" => Some(VideoCodec::H265),
            _ => None,
        }
    }

    /// The camera's audio track as its ingest described it, if it sends one.
    pub fn camera_audio(&self, camera_id: &str) -> Option<String> {
        self.ingest.get(camera_id)?.info_rx.borrow().audio.clone()
    }

    /// Codec and size per camera: the desktop view's input while one runs
    /// (it may show another stream), else what the ingest saw. The audio
    /// track is always the ingest's (it describes the camera).
    pub fn supervisor_stream_infos(&self) -> HashMap<CameraId, StreamInfo> {
        self.ingest
            .iter()
            .map(|(id, ingest)| {
                let described = ingest.info_rx.borrow().clone();
                let view = self
                    .views
                    .contains(id)
                    .then(|| self.supervisor_stream_info_rx.get(id))
                    .flatten()
                    .map(|rx| rx.borrow().clone())
                    .filter(|info| info.codec != StreamInfo::default().codec);
                let mut info = view.unwrap_or_else(|| described.clone());
                info.audio = described.audio;
                (id.clone(), info)
            })
            .collect()
    }

    /// Use `license` from now on, and let cameras held back by an older free
    /// version run within its limit. Running cameras are never touched.
    /// Returns how many held cameras now run.
    pub fn set_license(&mut self, license: crate::license::LicenseState) -> usize {
        self.license = license;
        let promoted = self.promote_held_cameras();
        if promoted > 0 {
            if let Err(error) = self.save_config() {
                tracing::warn!(%error, "The cameras that run again could not be saved");
            }
        }
        promoted
    }

    /// Start cameras held back by an older free version while the license's
    /// limit leaves room (first in wall order first). Returns how many; the
    /// caller saves the config.
    pub fn promote_held_cameras(&mut self) -> usize {
        let limit = self.license.camera_limit();
        let promoted = crate::edition::promote_held(&mut self.config, limit);
        for camera in &promoted {
            tracing::info!(cam_id = %camera.id, limit, "Camera runs again: within the camera limit");
            self.spawn_supervisor(camera);
        }
        promoted.len()
    }

    /// Check, store and use the license `token`, start held cameras its limit
    /// leaves room for, and bring the trial record up to date.
    pub fn use_license(&mut self, token: &str) -> Result<(), String> {
        // Before held cameras start: a trial's record names the cameras that
        // ran without it.
        let running = self.config.cameras.clone();
        self.license.install(token)?;
        let promoted = self.promote_held_cameras();
        if self
            .license
            .active()
            .is_some_and(crate::license::VerifiedLicense::is_trial)
        {
            self.license.note_installed(&running);
        } else {
            self.license.note_installed(&self.config.cameras);
        }
        if promoted > 0 {
            self.save_config().map_err(|error| {
                format!("The cameras that run again could not be saved ({error}).")
            })?;
        }
        Ok(())
    }

    /// Whether an ended trial has something due ([`crate::license::trial`]);
    /// cameras whose grace is over are held back here.
    pub fn check_trial_end(
        &mut self,
        now: i64,
        ran: std::time::Duration,
    ) -> Option<crate::license::trial::Step> {
        let step = self.license.check_trial(&self.config.cameras, now, ran)?;
        if let crate::license::trial::Step::Stop(ids) = &step {
            self.hold_cameras(ids);
        }
        Some(step)
    }

    /// Stop the cameras named by `ids` as if removed, but keep them with all
    /// their settings (`cameras_over_limit`) and their recordings.
    fn hold_cameras(&mut self, ids: &[String]) {
        for id in ids {
            tracing::warn!(cam_id = %id, "Camera stopped: the trial has ended and it is over the camera limit");
            self.stop_supervisor(id);
            self.clear_live_stream(id);
            self.stream_health.forget(id);
            self.placement.forget(id);
        }
        crate::edition::hold(&mut self.config, ids);
        if let Err(error) = self.save_config() {
            // They stay stopped now, and the next start's check stops them again.
            tracing::warn!(%error, "The stopped cameras could not be saved");
        }
    }

    /// `license.status`, with the cameras an ended trial will stop
    /// (`trial_stop`: `stops_at` RFC 3339, `cameras` with id and name).
    pub fn license_status(&self) -> serde_json::Value {
        let now = crate::license::now_epoch();
        let mut status = self.license.status_json_at(self.config.cameras.len(), now);
        let pending = self.license.trial_pending(&self.config.cameras, now);
        if pending.is_some() {
            // Not "they all keep running": only a problem with the file.
            status.set("warning", serde_json::json!(self.license.warning()));
        }
        status.set(
            "trial_stop",
            pending.map_or(serde_json::Value::Null, |pending| {
                let cameras: Vec<_> = self
                    .config
                    .cameras
                    .iter()
                    .filter(|camera| pending.cameras.contains(&camera.id))
                    .map(|camera| serde_json::json!({ "id": camera.id, "name": camera.name }))
                    .collect();
                serde_json::json!({
                    "stops_at": crate::license::token::rfc3339(pending.stops_at),
                    "cameras": cameras,
                })
            }),
        );
        status
    }

    /// Atomically save config to disk.
    pub fn save_config(&self) -> anyhow::Result<()> {
        crate::camera_tls::sync_all(
            self.config
                .cameras
                .iter()
                .chain(&self.config.cameras_over_limit),
        );
        match self.config.save(&self.config_path) {
            Ok(()) => {
                tracing::debug!(path = %self.config_path.display(), "Config saved to disk");
                Ok(())
            }
            Err(e) => {
                tracing::error!(path = %self.config_path.display(), error = %e, "Failed to save config");
                Err(e)
            }
        }
    }

    /// Save the certificates pinned on first use since the last call
    /// (`crate::camera_tls`) with their cameras. A camera that has a pin
    /// already, or skips the check, keeps its settings. Called every second.
    pub fn save_certificate_pins(&mut self) {
        let pins = crate::camera_tls::unsaved_pins();
        if pins.is_empty() {
            return;
        }
        let mut changed = false;
        for (id, pinned) in &pins {
            let camera = self
                .config
                .cameras
                .iter_mut()
                .chain(self.config.cameras_over_limit.iter_mut())
                .find(|camera| camera.id == *id);
            if let Some(camera) = camera {
                if camera.tls.pinned_sha256.is_none() && !camera.tls.skip_check {
                    camera.tls.pinned_sha256 = Some(pinned.clone());
                    changed = true;
                }
            }
        }
        // A failed save is tried again on the next call.
        if !changed || self.save_config().is_ok() {
            crate::camera_tls::mark_saved(&pins);
        }
    }

    /// Switch a camera's live view to another stream. `selector` is
    /// `"main"`, `"sub"` or a stream id; recording keeps the main stream.
    /// Restarts the camera's supervisor only when its live URL changes.
    pub fn set_live_stream(&mut self, cam_id: &str, selector: &str) -> anyhow::Result<()> {
        let cam = self
            .config
            .cameras
            .iter()
            .find(|c| c.id == cam_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Camera not found"))?;
        let Some(url) = cam.stream_url(selector) else {
            anyhow::bail!("Unknown stream");
        };

        // Unchanged URL (e.g. "sub" on a camera without a sub stream):
        // restarting would only interrupt the view.
        let unchanged = self.effective_camera_config(&cam).url == url;
        self.live_stream.insert(cam.id.clone(), selector.to_owned());
        if unchanged {
            return Ok(());
        }
        tracing::info!(cam_id = %cam_id, stream = selector, "Live stream changed");
        self.switched.insert(cam.id.clone());
        // Only the desktop view decodes this stream; recording and browser
        // live view keep running.
        if self.views.contains(&cam.id) {
            self.spawn_view(&cam);
        }
        Ok(())
    }

    pub fn clear_live_stream(&mut self, cam_id: &str) {
        self.live_stream.remove(cam_id);
        self.switched.remove(cam_id);
    }

    /// Merge top-level config keys (site_name, timezone, wall, ui, debug, video,
    /// recording) from a JSON value. Does NOT touch cameras. Saves to disk
    /// after updating.
    pub fn update_config_settings(&mut self, value: &serde_json::Value) -> anyhow::Result<()> {
        // Checked before anything changes: a bad time zone or layout leaves
        // all settings as they were.
        let timezone = timezone_change(value)?;
        let desktop = value
            .get("desktop")
            .filter(|v| v.is_object())
            .map(crate::config::DesktopConfig::from_value)
            .transpose()?;
        let events = value
            .get("events")
            .filter(|v| v.is_object())
            .map(|events| crate::config::EventsConfig::changed(&self.config.events, events))
            .transpose()?;
        let exports = value
            .get("exports")
            .filter(|v| v.is_object())
            .map(|exports| crate::config::ExportsConfig::changed(&self.config.exports, exports))
            .transpose()?;
        let web_portal = value
            .get("web_portal")
            .filter(|v| v.is_object())
            .map(|changes| {
                crate::config::WebPortalConfig::changed(&self.config.web_portal, changes)
            })
            .transpose()?;
        let audit = value
            .get("audit")
            .filter(|v| v.is_object())
            .map(|audit| crate::audit::AuditConfig::changed(&self.config.audit, audit))
            .transpose()?;
        let video = value
            .get("video")
            .filter(|v| v.is_object())
            .map(|video| crate::config::VideoConfig::changed(&self.config.video, video))
            .transpose()?;
        let archive = value
            .get("recording")
            .and_then(|rec| rec.get("archive"))
            .filter(|v| v.is_object())
            .map(|archive| {
                crate::config::ArchiveConfig::changed(&self.config.recording.archive, archive)
            })
            .transpose()?;
        if let Some(archive) = archive.as_ref().filter(|a| a.enabled) {
            let mut roots = crate::recording::archive::recording_roots(self);
            if let Some(path) = value.at("recording").at("storage_path").as_str() {
                roots.push(expand_user_path(path));
            }
            if let Some(reason) =
                crate::recording::archive::overlap(&expand_user_path(&archive.path), &roots)
            {
                anyhow::bail!("{reason}");
            }
        }
        let retention_target = value
            .get("recording")
            .and_then(|rec| rec.get("retention_target"))
            .filter(|v| v.is_object())
            .map(|changes| {
                crate::config::RetentionTargetConfig::changed(
                    &self.config.recording.retention_target,
                    changes,
                )
            })
            .transpose()?;
        let failover = self.failover_change(value, archive.as_ref())?;
        let extra_drives = self.extra_drives_change(value, archive.as_ref())?;
        let local_all_before = self.config.recording.local_all_cameras;
        let storage_before = self.config.recording.storage_path.clone();
        let pool_before = self.pool_roots();
        if let Some(s) = value.at("site_name").as_str() {
            self.config.site_name = s.to_owned();
        }
        if let Some(wall) = value.get("wall").filter(|v| v.is_object()) {
            if let Some(v) = wall.at("rows").as_u64() {
                self.config.wall.rows = v as u32;
            }
            if let Some(v) = wall.at("cols").as_u64() {
                self.config.wall.cols = v as u32;
            }
            if let Some(v) = wall.at("auto_fit").as_bool() {
                self.config.wall.auto_fit = v;
            }
            if let Some(v) = wall.at("page_interval_sec").as_u64() {
                self.config.wall.page_interval_sec = v as u32;
            }
        }
        if let Some(ui) = value.get("ui").filter(|v| v.is_object()) {
            if let Some(s) = ui.at("theme").as_str() {
                self.config.ui.theme = s.to_owned();
            }
            if let Some(v) = ui.at("fullscreen").as_bool() {
                self.config.ui.fullscreen = v;
            }
            if let Some(v) = ui.at("fullscreen_status").as_bool() {
                self.config.ui.fullscreen_status = v;
            }
            if let Some(v) = ui.at("fullscreen_status_opacity").as_u64() {
                self.config.ui.fullscreen_status_opacity = v.min(100) as u8;
            }
            if let Some(fps) = ui.get("preview_fps").filter(|v| v.is_object()) {
                self.config.ui.preview_fps = self.config.ui.preview_fps.updated(fps);
            }
            if let Some(mode) = ui
                .at("wall_drawings")
                .as_str()
                .and_then(crate::config::WallDrawings::parse)
            {
                self.config.ui.wall_drawings = mode;
            }
            if let Some(v) = ui.at("drawings_on_analysed").as_bool() {
                self.config.ui.drawings_on_analysed = v;
            }
            if let Some(v) = ui.at("show_counts").as_bool() {
                self.config.ui.show_counts = v;
            }
            if let Some(v) = ui.at("show_tile_info").as_bool() {
                self.config.ui.show_tile_info = v;
            }
            if let Some(Ok(large)) = ui
                .get("smartv_large")
                .map(|v| serde_json::from_value(v.clone()))
            {
                self.config.ui.smartv_large = large;
            }
            if let Some(Ok(tiles)) = ui.get("tile_plugins").map(|v| {
                serde_json::from_value::<
                    std::collections::BTreeMap<String, crate::config::TilePluginView>,
                >(v.clone())
            }) {
                self.config.ui.tile_plugins = tiles;
            }
        }
        if let Some(desktop) = desktop {
            self.config.desktop = desktop;
        }
        // Applied when the backend starts (`config.set` restarts it).
        if let Some(video) = video {
            self.config.video = video;
        }
        if let Some(dbg) = value.get("debug").filter(|v| v.is_object()) {
            if let Some(s) = dbg.at("gst_log").as_str() {
                self.config.debug.gst_log = s.to_owned();
            }
            if let Some(v) = dbg.at("extended").as_bool() {
                self.config.debug.extended = v;
            }
        }
        if let Some(rec) = value.get("recording").filter(|v| v.is_object()) {
            if let Some(s) = rec.at("storage_path").as_str() {
                self.config.recording.storage_path = s.to_owned();
            }
            if let Some(extra) = extra_drives {
                self.config.recording.extra_storage_paths = extra;
            }
            if let Some(v) = rec.at("segment_minutes").as_u64() {
                self.config.recording.segment_minutes = v as u32;
            }
            if let Some(v) = rec.at("pre_buffer_sec").as_u64() {
                self.config.recording.pre_buffer_sec = v as u32;
            }
            if let Some(v) = rec.at("local_all_cameras").as_bool() {
                self.config.recording.local_all_cameras = v;
            }
            if let Some(v) = rec
                .at("disk_threshold_percent")
                .as_u64()
                .filter(|v| *v <= u64::from(crate::config::MAX_DISK_THRESHOLD_PERCENT))
            {
                self.config.recording.disk_threshold_percent = v as u8;
            }
        }

        if let Some(retention_target) = retention_target {
            // Only the forecast compares with it; nothing else changes.
            self.config.recording.retention_target = retention_target;
        }
        if let Some(archive) = archive {
            if archive != self.config.recording.archive {
                self.config.recording.archive = archive;
                self.archive.reconfigured();
            }
        }
        if let Some(events) = events {
            // Retention applies on the next cleanup pass; a new push port
            // when the camera-event listener next starts (recorder restart).
            self.config.events = events;
        }
        if let Some(web_portal) = web_portal {
            self.config.web_portal = web_portal;
        }
        if let Some(exports) = exports {
            // Applies on the next cleanup of the exports folder.
            self.config.exports = exports;
        }
        if let Some(audit) = audit {
            // Applies on the next pruning of the audit log.
            self.config.audit = audit;
        }
        if let Some(timezone) = timezone {
            // Live: the next schedule tick, alert, export name and recording
            // segment use it. A segment being written stays in the day
            // folder it started in.
            crate::local_time::set_zone(timezone.as_deref())?;
            self.config.timezone = timezone;
        }

        let local_all_after = self.config.recording.local_all_cameras;
        let cams = self.config.cameras.clone();
        let mut restart: HashSet<CameraId> = HashSet::new();
        if let Some(failover) = failover {
            restart.extend(self.set_failover(failover));
        }
        let pool_after = self.pool_roots();
        if pool_after != pool_before {
            // Cameras whose files go to a drive no longer in use.
            for cam in &cams {
                if self
                    .placement
                    .writing(&cam.id)
                    .is_some_and(|root| !pool_after.contains(&root))
                {
                    restart.insert(cam.id.clone());
                }
            }
            self.sync_pool();
            for root in pool_before.iter().filter(|root| !pool_after.contains(root)) {
                tracing::info!(storage = %root.display(), "Recording drive no longer used; its recordings stay where they are");
            }
        }
        // Recordings on a drive no longer in use continue on the others.
        let mut left: Vec<PathBuf> = pool_before
            .iter()
            .filter(|root| !pool_after.contains(root))
            .cloned()
            .collect();
        if storage_before != self.config.recording.storage_path {
            let old = expand_user_path(&storage_before);
            if !left.contains(&old) && !pool_after.contains(&old) {
                left.push(old);
            }
        }
        for root in left {
            restart.extend(self.move_recordings(&root));
        }
        if local_all_before != local_all_after {
            if !local_all_after {
                for cam in &cams {
                    self.recording.stop_global_all_local(&cam.id);
                }
            }
            restart.extend(cams.iter().map(|cam| cam.id.clone()));
        }
        for cam in cams.iter().filter(|cam| restart.contains(&cam.id)) {
            self.restart_ingest(cam);
        }

        self.save_config()
    }

    /// The extra recording drives a `config.set` asks for
    /// (`recording.extra_storage_paths`, `recording::pool`): `None` when it
    /// does not change them. Each must be a full path, and none may overlap
    /// the recording folder, another drive, the failover folder or the
    /// archive, and one that is new must be there and writable.
    fn extra_drives_change(
        &mut self,
        value: &serde_json::Value,
        archive: Option<&crate::config::ArchiveConfig>,
    ) -> anyhow::Result<Option<Vec<String>>> {
        let Some(list) = value.at("recording").get("extra_storage_paths") else {
            return Ok(None);
        };
        let Some(items) = list.as_array() else {
            anyhow::bail!("the extra recording drives must be a list of folders");
        };
        let storage_path = value
            .at("recording")
            .at("storage_path")
            .as_str()
            .unwrap_or(&self.config.recording.storage_path);
        let mut roots = vec![expand_user_path(storage_path)];
        let mut extra = Vec::new();
        for item in items {
            let Some(raw) = item.as_str().map(str::trim).filter(|raw| !raw.is_empty()) else {
                anyhow::bail!("each extra recording drive must be a folder");
            };
            let root = expand_user_path(raw);
            if !root.is_absolute() {
                anyhow::bail!("the recording drive {raw} must be a full path");
            }
            if let Some(known) = roots
                .iter()
                .find(|known| crate::recording::failover::overlaps(known, &root))
            {
                anyhow::bail!(
                    "the recording drive {} overlaps the recording folder {}",
                    root.display(),
                    known.display()
                );
            }
            roots.push(root);
            extra.push(raw.to_owned());
        }
        if extra == self.config.recording.extra_storage_paths
            && storage_path == self.config.recording.storage_path
        {
            return Ok(None);
        }
        let archive = archive.unwrap_or(&self.config.recording.archive);
        if archive.enabled && !archive.path.trim().is_empty() {
            if let Some(reason) =
                crate::recording::archive::overlap(&expand_user_path(&archive.path), &roots)
            {
                anyhow::bail!("{reason}");
            }
        }
        let failover = value
            .at("recording")
            .get("failover_path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.config.recording.failover_path.clone())
            .filter(|path| !path.trim().is_empty());
        if let Some(failover) = failover {
            let failover = expand_user_path(&failover);
            if let Some(root) = roots
                .iter()
                .find(|root| crate::recording::failover::overlaps(&failover, root))
            {
                anyhow::bail!(
                    "the failover folder must be outside the recording drive {}",
                    root.display()
                );
            }
        }
        // A drive added now must be usable now: it gets its marker, so an
        // empty mount point is never taken for it later.
        let known = self.pool_roots();
        for root in roots.iter().skip(1).filter(|root| !known.contains(root)) {
            self.check_storage_now(root)
                .map_err(|reason| anyhow::anyhow!("cannot use the recording drive: {reason}"))?;
        }
        Ok(Some(extra))
    }

    /// The failover folder a `config.set` asks for (`recording.failover_path`;
    /// `""` or `null` turns it off): `None` when it does not change it,
    /// `Some(None)` to turn it off. A new folder must be a full path outside
    /// every recording location and the archive, and is created and marked
    /// now (`storage_guard::claim`) so that recordings never go to an
    /// unmounted drive's empty mount point later.
    fn failover_change(
        &mut self,
        value: &serde_json::Value,
        archive: Option<&crate::config::ArchiveConfig>,
    ) -> anyhow::Result<Option<Option<String>>> {
        let recording = value.get("recording").filter(|v| v.is_object());
        let current = self
            .config
            .recording
            .failover_path
            .clone()
            .filter(|path| !path.trim().is_empty());
        let storage_path = recording
            .and_then(|rec| rec.get("storage_path"))
            .and_then(serde_json::Value::as_str);
        let wanted = match recording.and_then(|rec| rec.get("failover_path")) {
            None => None,
            Some(serde_json::Value::Null) => Some(None),
            Some(value) => {
                let path = value
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("the failover folder is a folder's path"))?
                    .trim();
                Some((!path.is_empty()).then(|| path.to_owned()))
            }
        };
        let changed = wanted.as_ref().filter(|wanted| **wanted != current);
        // The folder that will be in use, checked when it or what it must
        // stay outside of changes.
        let next = changed.cloned().unwrap_or_else(|| current.clone());
        if let Some(path) = &next {
            let moved = storage_path.is_some_and(|path| path != self.config.recording.storage_path)
                || archive.is_some_and(|archive| *archive != self.config.recording.archive);
            if changed.is_some() || moved {
                let root = expand_user_path(path);
                if !root.is_absolute() {
                    anyhow::bail!("the failover folder must be a full path");
                }
                if let Some(reason) = self.failover_overlap(&root, storage_path, archive) {
                    anyhow::bail!("{reason}");
                }
                if changed.is_some() {
                    self.check_storage_now(&root).map_err(|reason| {
                        anyhow::anyhow!("cannot use the failover folder: {reason}")
                    })?;
                }
            }
        }
        Ok(changed.cloned())
    }

    /// Use `path` as the failover folder from now on (`None`: off). Recordings
    /// in the old one go back to their locations; cameras that could not
    /// record may now. Returns the cameras to restart.
    fn set_failover(&mut self, path: Option<String>) -> Vec<CameraId> {
        let old = self.failover_root();
        self.config.recording.failover_path = path;
        self.failover.clear();
        let mut restart = Vec::new();
        for cam in self.config.cameras.clone() {
            let in_old = old.as_ref().is_some_and(|old| {
                self.recording
                    .recording_storage_path(&cam.id)
                    .is_some_and(|path| path.starts_with(old))
            });
            if in_old {
                let prepared = if self.records_to_pool(&cam) {
                    self.prepare_pool_dir(&cam)
                } else {
                    let main = self.main_root_of(&cam);
                    let dir = main.join(&cam.id).join(current_local_date_stamp());
                    self.prepare_recording_dir(&main, &dir)
                };
                match prepared {
                    Ok(to) => {
                        if let Some(old) = &old {
                            self.recording.relocate(&cam.id, old, to);
                        }
                    }
                    Err(reason) => {
                        tracing::warn!(cam_id = %cam.id, reason = %reason, "Recording stays in the previous failover folder: its location cannot be used");
                    }
                }
            }
            if in_old || self.storage_blocked.contains_key(&cam.id) {
                restart.push(cam.id.clone());
            }
        }
        match self.failover_root() {
            Some(root) => tracing::info!(failover = %root.display(), "Failover folder set"),
            None => tracing::info!("Failover folder off"),
        }
        restart
    }

    /// The recording location moved away from `old_base`: recordings that
    /// were written there continue in the new location. Cameras with their
    /// own folder keep it. Returns the cameras whose recording moved; their
    /// ingest must restart to write the new folder.
    fn move_recordings(&mut self, old_base: &Path) -> Vec<CameraId> {
        let mut moved = Vec::new();
        for cam in self.config.cameras.clone() {
            let in_old_base = self
                .recording
                .recording_storage_path(&cam.id)
                .is_some_and(|path| path.starts_with(old_base));
            if cam.recording.local.storage_path.is_some() || !in_old_base {
                continue;
            }
            let to = match self.prepare_pool_dir(&cam) {
                Ok(to) => to,
                Err(reason) => {
                    tracing::warn!(
                        cam_id = %cam.id,
                        reason = %reason,
                        "Cannot record in the new location; recording stays in the old location"
                    );
                    continue;
                }
            };
            if self.recording.relocate(&cam.id, old_base, to) {
                moved.push(cam.id.clone());
            }
        }
        moved
    }

    pub fn local_recording_output_dir(&self, cam: &CameraConfig) -> PathBuf {
        let raw_path = cam
            .recording
            .local
            .storage_path
            .clone()
            .unwrap_or_else(|| self.config.recording.storage_path.clone());
        let base = expand_user_path(&raw_path);
        let date_stamp = current_local_date_stamp();
        base.join(&cam.id).join(date_stamp)
    }

    /// The global recording location.
    pub fn global_storage_root(&self) -> PathBuf {
        expand_user_path(&self.config.recording.storage_path)
    }

    /// Where `cam` records on its own (`recording.local`, manual Start): its
    /// own folder when it has one, else the global location.
    pub fn camera_storage_root(&self, cam: &CameraConfig) -> PathBuf {
        cam.recording
            .local
            .storage_path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .map_or_else(|| self.global_storage_root(), expand_user_path)
    }

    /// Where `cam` records automatically: its own location when it records
    /// by itself, else the global one ("record all cameras").
    fn automatic_storage_root(&self, cam: &CameraConfig) -> PathBuf {
        if cam.recording.local.enabled {
            self.camera_storage_root(cam)
        } else {
            self.global_storage_root()
        }
    }

    /// The recording location a recording folder of `cam` lies in (the
    /// failover folder for one in it).
    pub(crate) fn storage_root_of(&self, cam: &CameraConfig, path: &Path) -> PathBuf {
        if let Some(own) = own_folder(cam).map(expand_user_path) {
            if path.starts_with(&own) {
                return own;
            }
        }
        if let Some(root) = crate::recording::pool::root_of(&self.pool_roots(), path) {
            return root.clone();
        }
        match self.failover_root() {
            Some(failover) if path.starts_with(&failover) => failover,
            _ => self.global_storage_root(),
        }
    }

    /// The recording drives (`recording::pool`): the recording folder first,
    /// then `recording.extra_storage_paths` (blank ones, repeats and ones
    /// inside another left out). One entry: a single drive, as before.
    pub fn pool_roots(&self) -> Vec<PathBuf> {
        pool_roots_of(&self.config.recording)
    }

    /// Tell the segment writers about the recording drives (they changed).
    pub fn sync_pool(&mut self) {
        let pool = self.pool_roots();
        self.pool_drives.retain(|drive| pool.contains(&drive.root));
        self.pool_returning.retain(|root, _| pool.contains(root));
        self.placement.set_pool(pool);
        self.pool_planned = None;
    }

    /// Whether `cam` records to the recording folder, and so to the pool:
    /// it has no folder of its own, or records as one of all cameras.
    pub fn records_to_pool(&self, cam: &CameraConfig) -> bool {
        own_folder(cam).is_none() || self.recording.records_as_one_of_all(&cam.id)
    }

    /// Whether the pool drive `root` can be recorded to now (cached results
    /// only): its marker is there, it can be written and it is not full.
    pub fn pool_drive_usable(&self, root: &Path) -> bool {
        self.storage.is_ready(root)
            && !self
                .pool_drives
                .iter()
                .any(|drive| drive.root == root && (drive.full() || drive.problem.is_some()))
    }

    /// Whether a recording drive other than `root` can be recorded to.
    pub fn other_drive_usable(&self, root: &Path) -> bool {
        let pool = self.pool_roots();
        pool.len() > 1
            && pool
                .iter()
                .any(|other| other != root && self.pool_drive_usable(other))
    }

    /// Recording drives that are there but cannot be written, with why (one
    /// that is missing is the storage guard's to report).
    pub fn pool_problems(&self) -> Vec<(PathBuf, String)> {
        self.pool_drives
            .iter()
            .filter(|drive| self.storage.is_ready(&drive.root))
            .filter_map(|drive| Some((drive.root.clone(), drive.problem.clone()?)))
            .collect()
    }

    /// The drives beside the recording folder without a remembered marker
    /// (written into the config file by hand): not recorded to until the
    /// periodic check has found and marked them.
    fn unclaimed_drives(&self) -> HashSet<PathBuf> {
        let ids = &self.config.recording.storage_ids;
        self.pool_roots()
            .into_iter()
            .skip(1)
            .filter(|root| !ids.contains_key(root.to_string_lossy().as_ref()))
            .collect()
    }

    /// The pool drives to try for `cam`, best first: its place, then the
    /// others that are usable, emptiest (relative to its size) first.
    fn pool_order(&self, cam: &CameraConfig) -> Vec<PathBuf> {
        let pool = self.pool_roots();
        let mut order: Vec<PathBuf> = self
            .placement
            .assigned(&cam.id)
            .filter(|root| pool.contains(root))
            .into_iter()
            .collect();
        let used = |root: &Path| {
            self.pool_drives
                .iter()
                .find(|drive| drive.root == root)
                .and_then(|drive| drive.space)
                .map_or(0, |(total, available)| {
                    total.saturating_sub(available).saturating_mul(1000) / total.max(1)
                })
        };
        let mut rest: Vec<PathBuf> = pool
            .into_iter()
            .filter(|root| !order.contains(root))
            .collect();
        // One that just came back is the last choice.
        rest.sort_by_key(|root| (self.pool_returning.contains_key(root), used(root)));
        order.extend(rest);
        let unclaimed = self.unclaimed_drives();
        order.retain(|root| self.pool_drive_usable(root) && !unclaimed.contains(root));
        order
    }

    /// Create today's recording folder for `cam` on the pool and return it:
    /// on its place, else another usable drive; with none (or one drive),
    /// the recording folder with its failover, as with one drive.
    pub fn prepare_pool_dir(&mut self, cam: &CameraConfig) -> Result<PathBuf, String> {
        let pool = self.pool_roots();
        let day = current_local_date_stamp();
        if pool.len() > 1 {
            for root in self.pool_order(cam) {
                let dir = root.join(&cam.id).join(&day);
                match self.prepare_dir_in(&root, &dir) {
                    Ok(()) => {
                        self.placement.assign(&cam.id, &root);
                        return Ok(dir);
                    }
                    Err(reason) => {
                        tracing::debug!(cam_id = %cam.id, storage = %root.display(), reason = %reason, "Recording drive not used");
                    }
                }
            }
        }
        let primary = self.global_storage_root();
        let dir = primary.join(&cam.id).join(&day);
        self.prepare_recording_dir(&primary, &dir)
    }

    /// A pool recording under way on a drive it should leave (missing, full,
    /// or placed elsewhere), or in the failover folder while a drive can be
    /// used, is pointed at its drive. Its writer follows at its next
    /// segment anyway; this is for a recording that (re)starts.
    fn route_pool_recording(&mut self, cam: &CameraConfig, path: &Path) {
        let pool = self.pool_roots();
        let from = match crate::recording::pool::root_of(&pool, path) {
            Some(root) => root.clone(),
            None => match self.failover_root() {
                Some(failover) if path.starts_with(&failover) => failover,
                // A folder outside the pool (a camera's own folder) stays.
                _ => return,
            },
        };
        let assigned = self.placement.assigned(&cam.id);
        let stays = pool.contains(&from)
            && self.pool_drive_usable(&from)
            && assigned
                .as_ref()
                .is_none_or(|to| *to == from || !self.pool_drive_usable(to));
        if stays {
            return;
        }
        match self.prepare_pool_dir(cam) {
            Ok(target) if !target.starts_with(&from) => {
                if self.recording.relocate(&cam.id, &from, target.clone()) {
                    tracing::info!(cam_id = %cam.id, to = %target.display(), "Recording continues on another recording drive");
                }
            }
            Ok(_) => {}
            Err(reason) => {
                tracing::debug!(cam_id = %cam.id, reason = %reason, "Recording not moved");
            }
        }
    }

    /// Whether `cam` can record automatically now (cached results): its own
    /// location, or for a pool camera any usable pool drive or the
    /// recording folder (with its failover).
    fn automatic_location_ready(&self, cam: &CameraConfig) -> bool {
        let root = self.automatic_storage_root(cam);
        if root == self.global_storage_root() {
            let pool = self.pool_roots();
            if pool.len() > 1 && pool.iter().any(|root| self.pool_drive_usable(root)) {
                return true;
            }
        }
        self.location_ready(&root)
    }

    /// The location `cam` writes to now: the pool drive its segment writer
    /// last used, else the location of its recording folder.
    pub fn writing_root(&self, cam: &CameraConfig) -> Option<PathBuf> {
        let path = self.recording.recording_storage_path(&cam.id)?;
        Some(
            self.placement
                .writing(&cam.id)
                .unwrap_or_else(|| self.storage_root_of(cam, path)),
        )
    }

    /// What the periodic pool check needs (`storage_guard::watch`): the
    /// drives, the pool cameras, the threshold, whether a new plan is due
    /// whatever the drives say, and the drives usable at the last plan.
    pub fn pool_check(&self) -> Option<PoolCheck> {
        let pool = self.pool_roots();
        if pool.len() < 2 {
            return None;
        }
        let cameras: Vec<String> = self
            .config
            .cameras
            .iter()
            .filter(|cam| self.records_to_pool(cam))
            .map(|cam| cam.id.clone())
            .collect();
        let assigned = self.placement.assignments();
        let today = current_local_date_stamp();
        let (due, usable_before) = match &self.pool_planned {
            Some((day, usable)) => (
                *day != today || cameras.iter().any(|id| !assigned.contains_key(id)),
                usable.clone(),
            ),
            None => (true, Vec::new()),
        };
        Some(PoolCheck {
            pool,
            cameras,
            threshold_percent: self.config.recording.disk_threshold_percent,
            due,
            usable_before,
            current: assigned,
            returning: self.pool_returning.keys().cloned().collect(),
            unclaimed: self.unclaimed_drives(),
            today,
            db: Arc::clone(&self.db),
        })
    }

    /// Apply a pool check's result: the drives as found, and a new plan
    /// when one was made. Returns the drives that can no longer be written
    /// although they are there (cameras recording to them must restart; a
    /// missing one is the storage guard's), and whether a drive can be used
    /// that could not (cameras waiting for one may record).
    pub fn apply_pool_check(&mut self, result: PoolCheckResult) -> (Vec<PathBuf>, bool) {
        // The drives changed meanwhile: the next check starts again.
        if result.pool != self.pool_roots() {
            return (Vec::new(), false);
        }
        if !result.claimed.is_empty() {
            for (root, id) in result.claimed {
                tracing::info!(storage = %root.display(), "Recording location marked");
                self.config
                    .recording
                    .storage_ids
                    .entry(root.to_string_lossy().into_owned())
                    .or_insert(id);
            }
            if let Err(error) = self.save_config() {
                tracing::warn!(%error, "Cannot save the recording drives' ids");
            }
        }
        let now = Instant::now();
        let (mut lost, mut found) = (Vec::new(), false);
        for drive in &result.drives {
            let root = &drive.root;
            let before = self.pool_drives.iter().find(|known| known.root == *root);
            let failed = !drive.ready || drive.problem.is_some();
            if let Some(reason) = &drive.problem {
                if before.is_none_or(|known| known.problem.is_none()) {
                    tracing::warn!(storage = %root.display(), reason = %reason, "Recording drive cannot be written; its cameras record on the others");
                    lost.push(root.clone());
                }
            }
            if before.is_none_or(|known| !known.usable()) && drive.usable() {
                found = true;
            }
            if failed {
                self.pool_returning.insert(root.clone(), None);
            } else if let Some(since) = self.pool_returning.get_mut(root) {
                let since = *since.get_or_insert(now);
                if now.saturating_duration_since(since) >= crate::recording::failover::RETURN_AFTER
                {
                    self.pool_returning.remove(root);
                }
            }
        }
        self.pool_drives = result.drives;
        if let Some(plan) = result.plan {
            let before = self.placement.assignments();
            let moved = plan
                .iter()
                .filter(|(id, root)| before.get(*id) != Some(*root))
                .count();
            self.placement.set_plan(plan);
            if moved > 0 {
                tracing::info!(
                    cameras = moved,
                    "Recording drives: cameras placed anew (each moves at its next segment)"
                );
            }
            self.pool_planned = Some((result.today, result.usable));
        }
        (lost, found)
    }

    /// The failover folder (`recording.failover_path`, `crate::recording::failover`),
    /// when one is set and it overlaps no recording location and not the
    /// archive. `None`: failover is off and nothing about it runs.
    pub fn failover_root(&self) -> Option<PathBuf> {
        let raw = self.config.recording.failover_path.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        let root = expand_user_path(raw);
        let overlapping = self.failover_overlap(&root, None, None);
        if let Some(reason) = &overlapping {
            tracing::debug!(failover = %root.display(), reason = %reason, "Failover folder not used");
        }
        overlapping.is_none().then_some(root)
    }

    /// Why `failover` cannot be the failover folder: it overlaps a recording
    /// location or the archive. `storage_path` / `archive` stand in for the
    /// configured ones (a settings change being checked).
    pub fn failover_overlap(
        &self,
        failover: &Path,
        storage_path: Option<&str>,
        archive: Option<&crate::config::ArchiveConfig>,
    ) -> Option<String> {
        let mut roots =
            vec![storage_path.map_or_else(|| self.global_storage_root(), expand_user_path)];
        roots.extend(self.pool_roots().into_iter().skip(1));
        roots.extend(self.config.cameras.iter().filter_map(|cam| {
            cam.recording
                .local
                .storage_path
                .as_deref()
                .filter(|path| !path.trim().is_empty())
                .map(expand_user_path)
        }));
        if let Some(root) = roots
            .iter()
            .find(|root| crate::recording::failover::overlaps(failover, root))
        {
            return Some(format!(
                "the failover folder must be outside the recording folder {}",
                root.display()
            ));
        }
        let archive = archive.unwrap_or(&self.config.recording.archive);
        let archive_root = expand_user_path(&archive.path);
        (archive.enabled
            && !archive.path.trim().is_empty()
            && crate::recording::failover::overlaps(failover, &archive_root))
        .then(|| {
            format!(
                "the failover folder must be outside the archive folder {}",
                archive_root.display()
            )
        })
    }

    /// Whether cameras recording to `root` can record now: `root` is there,
    /// or its cameras record to the failover folder and that is there. Cached
    /// results only (no file-system access).
    pub fn location_ready(&self, root: &Path) -> bool {
        self.storage.is_ready(root)
            || (self.failover.is_active(root)
                && self
                    .failover_root()
                    .is_some_and(|failover| self.storage.is_ready(&failover)))
    }

    /// The location `cam`'s recording belongs to when nothing fails: the
    /// global one when it records as one of all cameras, else its own.
    fn main_root_of(&self, cam: &CameraConfig) -> PathBuf {
        if self.recording.records_as_one_of_all(&cam.id) {
            self.global_storage_root()
        } else {
            self.camera_storage_root(cam)
        }
    }

    /// A recording already under way whose folder is on the wrong side of its
    /// location's failover (it failed over, or came back since it started)
    /// is pointed at the right folder. Nothing when failover is off.
    fn route_recording(&mut self, cam: &CameraConfig) {
        if self.records_to_pool(cam) && self.pool_roots().len() > 1 {
            if let Some(path) = self.recording.recording_storage_path(&cam.id).cloned() {
                self.route_pool_recording(cam, &path);
            }
            return;
        }
        let Some(failover) = self.failover_root() else {
            return;
        };
        let Some(path) = self.recording.recording_storage_path(&cam.id).cloned() else {
            return;
        };
        let main = self.main_root_of(cam);
        let on_failover = path.starts_with(&failover);
        if on_failover == self.failover.is_active(&main) {
            return;
        }
        let from = if on_failover {
            failover.clone()
        } else {
            self.storage_root_of(cam, &path)
        };
        let dir = main.join(&cam.id).join(current_local_date_stamp());
        match self.prepare_recording_dir(&main, &dir) {
            Ok(target) if !target.starts_with(&from) => {
                if self.recording.relocate(&cam.id, &from, target.clone()) {
                    tracing::info!(cam_id = %cam.id, to = %target.display(), "Recording continues in another folder");
                }
            }
            Ok(_) => {}
            // Left as it is: the readiness check in `restart_ingest` decides.
            Err(reason) => {
                tracing::debug!(cam_id = %cam.id, reason = %reason, "Recording not moved");
            }
        }
    }

    /// `root` could not be used and the failover folder could: its cameras
    /// record there from now on.
    fn fail_over(&mut self, root: &Path, reason: String) {
        let now_ms = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        if self.failover.activate(root, reason.clone(), now_ms) {
            tracing::warn!(
                storage = %root.display(),
                reason = %reason,
                "Recording location cannot be used; recording continues in the failover folder"
            );
        }
    }

    /// Apply a periodic failover check (`storage_guard::watch`): the
    /// locations whose cameras must restart to record in their new folder.
    pub fn apply_failover_check(
        &mut self,
        judged: Option<&crate::recording::failover::Judged>,
    ) -> Vec<PathBuf> {
        use crate::recording::failover::Switch;
        // A check that began before failover was turned off counts as off.
        let (Some(judged), Some(failover)) = (judged, self.failover_root()) else {
            // Failover is off (or its folder overlaps a location now).
            let was = self.failover.clear();
            for root in &was {
                tracing::info!(storage = %root.display(), "Failover is off; recording goes back to its location");
            }
            return was;
        };
        let now_ms = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        let switched = self
            .failover
            .observe(judged, std::time::Instant::now(), now_ms);
        switched
            .into_iter()
            .map(|(root, switch)| {
                match switch {
                    Switch::Over => tracing::warn!(
                        storage = %root.display(),
                        failover = %failover.display(),
                        reason = %self.failover.active().find(|(path, _)| **path == root).map(|(_, a)| a.reason.as_str()).unwrap_or_default(),
                        "Recording location cannot be used; recording continues in the failover folder"
                    ),
                    Switch::Back => tracing::info!(
                        storage = %root.display(),
                        "Recording location can be used again; recording goes back there"
                    ),
                }
                root
            })
            .collect()
    }

    /// Why `cam` is not recording although asked to: its recording location
    /// is missing.
    pub fn storage_blocked(&self, cam_id: &str) -> Option<&str> {
        self.storage_blocked.get(cam_id).map(String::as_str)
    }

    /// Whether `root` can be recorded to now. Its first use gives it its
    /// marker and remembers the id (`recording.storage_ids`). A location
    /// already known to be missing is not checked again here: the periodic
    /// check (`run_storage_checks`) notices when it is back.
    pub fn ensure_storage(&mut self, root: &Path) -> Result<(), String> {
        use crate::storage_guard::Readiness;
        if let Some(Readiness::Missing(reason)) = self.storage.status(root) {
            return Err(reason);
        }
        self.check_storage_now(root)
    }

    /// [`Self::ensure_storage`] without trusting an earlier "missing": checks
    /// `root` now (at most `storage_guard::CHECK_TIMEOUT`).
    pub fn check_storage_now(&mut self, root: &Path) -> Result<(), String> {
        use crate::storage_guard::{bounded, Readiness};
        let key = root.to_string_lossy().into_owned();
        let expected = self.config.recording.storage_ids.get(&key).cloned();
        let result = bounded(root, expected.as_deref(), &self.storage);
        if let (Ok(id), None) = (&result, &expected) {
            self.config.recording.storage_ids.insert(key, id.clone());
            if let Err(error) = self.save_config() {
                tracing::warn!(storage = %root.display(), %error, "Cannot save the recording location's id");
            }
            tracing::info!(storage = %root.display(), "Recording location marked");
        }
        let readiness = match &result {
            Ok(_) => Readiness::Ready,
            Err(reason) => Readiness::Missing(reason.clone()),
        };
        if self.storage.set(root, readiness) {
            if let Err(reason) = &result {
                tracing::warn!(storage = %root.display(), reason = %reason, "Recording location missing; nothing is recorded there");
            }
        }
        result.map(|_| ())
    }

    /// Create a recording folder `dir` under the location `root`, only while
    /// `root` is really there (never on an empty mount point); the folder to
    /// record into. With a failover folder (`crate::recording::failover`),
    /// the same folder under it while `root` is failed over, or when `root`
    /// cannot be prepared and the failover folder can. Without one, exactly
    /// `dir` or why not.
    pub fn prepare_recording_dir(&mut self, root: &Path, dir: &Path) -> Result<PathBuf, String> {
        let spare = self
            .failover_root()
            .and_then(|failover| Some((dir.strip_prefix(root).ok()?.to_path_buf(), failover)))
            .map(|(relative, failover)| (failover.join(relative), failover));
        let Some((spare, failover)) = spare else {
            self.prepare_dir_in(root, dir)?;
            return Ok(dir.to_path_buf());
        };
        if self.failover.is_active(root) {
            return match self.prepare_dir_in(&failover, &spare) {
                Ok(()) => Ok(spare),
                // The failover folder cannot be used: the location itself, if
                // it can be (as without a failover folder).
                Err(spare_reason) => match self.prepare_dir_in(root, dir) {
                    Ok(()) => {
                        if self.failover.deactivate(root) {
                            tracing::info!(storage = %root.display(), reason = %spare_reason, "The failover folder cannot be used; recording goes back to its location");
                        }
                        Ok(dir.to_path_buf())
                    }
                    Err(reason) => Err(format!(
                        "{reason}; the failover folder cannot be used either: {spare_reason}"
                    )),
                },
            };
        }
        match self.prepare_dir_in(root, dir) {
            Ok(()) => Ok(dir.to_path_buf()),
            Err(reason) => match self.prepare_dir_in(&failover, &spare) {
                Ok(()) => {
                    self.fail_over(root, reason);
                    Ok(spare)
                }
                Err(spare_reason) => Err(format!(
                    "{reason}; the failover folder cannot be used either: {spare_reason}"
                )),
            },
        }
    }

    fn prepare_dir_in(&mut self, root: &Path, dir: &Path) -> Result<(), String> {
        self.ensure_storage(root)?;
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("cannot create {}: {error}", dir.display()))
    }

    pub fn global_recording_output_dir(&self, cam: &CameraConfig) -> PathBuf {
        let base = expand_user_path(&self.config.recording.storage_path);
        let date_stamp = current_local_date_stamp();
        base.join(&cam.id).join(date_stamp)
    }

    /// Reevaluate automatic schedules without restarting the encoded pipeline
    /// for Continuous↔Events transitions. Explicit Start/Stop always wins.
    pub fn reconcile_recording_policies(&mut self) {
        let now = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        self.recording_intervals
            .retain_cameras(&self.config.cameras);
        for cam in self.config.cameras.clone() {
            let mode = crate::recording::policy::current_mode(&cam);
            if self.recording.has_manual_override(&cam.id) {
                self.recording_intervals.observe(&cam.id, "", false, now);
                continue;
            }
            let enabled = cam.recording.local.enabled || self.config.recording.local_all_cameras;
            // A missing location (cached; no file-system access here) is not
            // recorded to: no restart loop while it stays missing.
            let wanted = enabled
                && mode != nw_core::camera::RecordingMode::Off
                && self.automatic_location_ready(&cam);
            if wanted != self.recording.wants_recording(&cam.id) {
                if !wanted {
                    self.recording.pause_automatic(&cam.id);
                }
                self.restart_ingest(&cam);
            }
            let source = cam.motion.effective_source();
            let healthy = (source.uses_onvif()
                && self.onvif_events.status(&cam.id).is_some_and(|status| {
                    status.state == crate::onvif_events::SubscriptionState::Subscribed
                }))
                || self.plugins.detecting(&cam.id);
            let fingerprint = serde_json::to_string(&(
                &cam.recording,
                &cam.motion,
                &cam.url,
                &cam.sub_url,
                self.events.activity_generation(&cam.id),
            ))
            .unwrap_or_default();
            self.recording_intervals.observe(
                &cam.id,
                &fingerprint,
                wanted
                    && !self.events.activity_paused(&cam.id)
                    && healthy
                    && self.recording_pipeline_ready(&cam.id)
                    && mode == nw_core::camera::RecordingMode::Events,
                now,
            );
        }
    }

    pub fn event_retention_since(&self, camera_id: &str) -> Option<i64> {
        let camera = self
            .config
            .cameras
            .iter()
            .find(|camera| camera.id == camera_id)?;
        if self.recording.has_manual_override(&camera.id)
            || !self.recording.wants_recording(&camera.id)
            || !self.recording_pipeline_ready(camera_id)
            || crate::recording::policy::current_mode(camera)
                != nw_core::camera::RecordingMode::Events
        {
            return None;
        }
        let source = camera.motion.effective_source();
        let healthy = (source.uses_onvif()
            && self.onvif_events.status(camera_id).is_some_and(|status| {
                status.state == crate::onvif_events::SubscriptionState::Subscribed
            }))
            || self.plugins.detecting(camera_id);
        if !healthy {
            return None;
        }
        if self.events.activity_paused(camera_id) {
            return None;
        }
        self.recording_intervals.since(camera_id)
    }

    pub(crate) fn recording_pipeline_ready(&self, camera_id: &str) -> bool {
        self.ingest
            .get(camera_id)
            .is_some_and(|ingest| ingest.state_rx.borrow().as_str() == "recording_ready")
    }

    fn reconcile_configured_local_recording(&mut self, cam: &CameraConfig) {
        if !cam.recording.local.enabled {
            self.recording.stop_configured_local(&cam.id);
            if self.config.recording.local_all_cameras && !self.recording.wants_recording(&cam.id) {
                match self.prepare_pool_dir(cam) {
                    Ok(storage_dir) => self
                        .recording
                        .start_global_all_local(cam.id.clone(), storage_dir),
                    Err(reason) => {
                        tracing::warn!(cam_id = %cam.id, reason = %reason, "Camera streams without recording: its recording location is unavailable");
                        self.storage_blocked.insert(cam.id.clone(), reason);
                    }
                }
            }
            return;
        }

        let prepared = if own_folder(cam).is_some() {
            let storage_dir = self.local_recording_output_dir(cam);
            let root = self.camera_storage_root(cam);
            self.prepare_recording_dir(&root, &storage_dir)
        } else {
            self.prepare_pool_dir(cam)
        };
        match prepared {
            Ok(storage_dir) => self
                .recording
                .start_configured_local(cam.id.clone(), storage_dir),
            Err(reason) => {
                tracing::warn!(cam_id = %cam.id, reason = %reason, "Camera streams without recording: its recording location is unavailable");
                // An automatic recording already running there stops too
                // (a manual one is kept, and resumes when the location is back).
                self.recording.pause_automatic(&cam.id);
                self.storage_blocked.insert(cam.id.clone(), reason);
            }
        }
    }

    fn effective_camera_config(&self, cam: &CameraConfig) -> CameraConfig {
        // Default to the sub stream to keep multi-camera walls responsive; the
        // UI picks main (or any listed stream) via camera.set_stream.
        let selector = self
            .live_stream
            .get(&cam.id)
            .map(String::as_str)
            .unwrap_or(nw_core::camera::SUB_STREAM);
        let mut clone = cam.clone();
        if let Some(url) = cam.stream_url(selector) {
            clone.url = url;
        }
        clone
    }

    fn local_assignment(&mut self, cam: &CameraConfig) -> CameraAssignment {
        let generation = self
            .assignment_generations
            .entry(cam.id.clone())
            .or_insert(0);
        *generation += 1;
        let issued_at = OffsetDateTime::now_utc();
        // Standalone cameras have no control-plane renewer. Give their local,
        // still-fenced assignment a long compatibility lease so a healthy
        // legacy deployment is not stopped after the former 24-hour timeout.
        // Distributed assignments continue to use their supplied lease exactly.
        const LOCAL_STANDALONE_LEASE_DAYS: i64 = 365 * 100;
        let expires_at = issued_at + time::Duration::days(LOCAL_STANDALONE_LEASE_DAYS);
        CameraAssignment {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            assignment_id: format!("local-{}-{generation}", cam.id),
            camera_id: cam.id.clone(),
            node_id: "local-standalone".to_owned(),
            lease: Lease {
                token: format!("local-{}-{generation}", cam.id),
                issued_at_utc: rfc3339(issued_at),
                expires_at_utc: rfc3339(expires_at),
                duration_seconds: (LOCAL_STANDALONE_LEASE_DAYS as u64) * 24 * 60 * 60,
            },
            fencing_generation: *generation,
            assigned_at_utc: rfc3339(issued_at),
        }
    }
}

struct IngestHandle {
    stop_tx: watch::Sender<bool>,
    state_rx: watch::Receiver<String>,
    info_rx: watch::Receiver<StreamInfo>,
}

/// Returns false when a queued replacement was stopped or superseded.
/// Must run on a blocking thread: registry installation waits for teardown.
/// RFC 3339 text of a UTC instant (formatting a year 0-9999 cannot fail).
fn rfc3339(instant: OffsetDateTime) -> String {
    instant
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn install_local_assignment(
    registry: &dyn AssignmentRegistry,
    assignment: &CameraAssignment,
    stop_rx: &watch::Receiver<bool>,
    mut on_slow: impl FnMut(),
) -> Result<bool, AssignmentError> {
    // Attempts (each waits up to `REPLACEMENT_WAIT`) before the prior
    // owner's teardown counts as slow and is reported.
    const REPORT_AFTER_ATTEMPTS: usize = 3;
    let mut attempt = 0usize;
    loop {
        if *stop_rx.borrow() || stop_rx.has_changed().is_err() {
            return Ok(false);
        }
        attempt += 1;
        let result = registry.install(assignment.clone());
        // A newer quality change or shutdown may arrive while install waits.
        if *stop_rx.borrow() || stop_rx.has_changed().is_err() {
            return Ok(false);
        }
        match result {
            Ok(()) => return Ok(true),
            // The prior owner still tears down. Never give up while this
            // replacement is wanted: it would leave the view without a
            // decoder (it is still listed as running). It never runs before
            // the prior owner released the camera (fail closed).
            Err(AssignmentError::TeardownTimeout) => {
                if attempt == REPORT_AFTER_ATTEMPTS {
                    tracing::warn!(
                        cam_id = %assignment.camera_id,
                        attempt,
                        "Prior supervisor teardown is slow; the replacement waits for it"
                    );
                    on_slow();
                } else if attempt < REPORT_AFTER_ATTEMPTS || attempt.is_multiple_of(30) {
                    tracing::warn!(
                        cam_id = %assignment.camera_id,
                        attempt,
                        "Waiting for prior supervisor teardown acknowledgement before replacement"
                    );
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// A camera's own recording folder (`recording.local.storage_path`), when set.
pub(crate) fn own_folder(cam: &CameraConfig) -> Option<&str> {
    cam.recording
        .local
        .storage_path
        .as_deref()
        .filter(|path| !path.trim().is_empty())
}

/// The recording drives of a recording configuration (`AppState::pool_roots`).
pub fn pool_roots_of(recording: &crate::config::RecordingGlobalConfig) -> Vec<PathBuf> {
    let mut roots = vec![expand_user_path(&recording.storage_path)];
    for raw in &recording.extra_storage_paths {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let root = expand_user_path(raw);
        if roots
            .iter()
            .any(|known| crate::recording::failover::overlaps(known, &root))
        {
            continue;
        }
        roots.push(root);
    }
    roots
}

/// The input of a periodic pool check (`AppState::pool_check`).
pub struct PoolCheck {
    pub pool: Vec<PathBuf>,
    pub cameras: Vec<String>,
    pub threshold_percent: u8,
    pub due: bool,
    pub usable_before: Vec<PathBuf>,
    pub current: HashMap<String, PathBuf>,
    /// Drives that could not be used and are not back for good yet.
    pub returning: HashSet<PathBuf>,
    /// Drives without a remembered marker: written into the config file by
    /// hand, never recorded to. They get one here (else no segment writer
    /// would go there), the folder existing.
    pub unclaimed: HashSet<PathBuf>,
    pub today: String,
    pub db: Arc<Mutex<rusqlite::Connection>>,
}

/// What a pool check found (`AppState::apply_pool_check`).
pub struct PoolCheckResult {
    pub pool: Vec<PathBuf>,
    pub drives: Vec<crate::recording::pool::Drive>,
    /// Drives that got (or had) their marker in this check, with its id.
    pub claimed: Vec<(PathBuf, String)>,
    pub usable: Vec<PathBuf>,
    pub plan: Option<std::collections::BTreeMap<String, PathBuf>>,
    pub today: String,
}

/// A recording drive's space, and why it cannot be written if so. One with
/// no room for a test file is full, not broken.
type Measured = (Option<(u64, u64)>, Option<String>);

fn measure_drive(root: &Path) -> Result<Measured, String> {
    use crate::recording::failover::{free_floor, write_test};
    Ok(match write_test(root) {
        Ok(space) => (space, None),
        Err(reason) => match crate::storage_drives::space(&root.to_string_lossy()) {
            Some((total, available)) if available < free_floor(total) => {
                (Some((total, available)), None)
            }
            _ => (None, Some(reason)),
        },
    })
}

/// Give a drive named in the config file its marker. Unlike the recording
/// folder's first use this never creates the folder: one that is not there
/// is more likely an unplugged drive, and recording to a new folder in its
/// place would fill the computer's own disk.
fn claim_existing(root: &Path) -> Result<String, String> {
    if !root.is_dir() {
        return Err(format!("{} does not exist", root.display()));
    }
    crate::storage_guard::claim(root)
}

impl PoolCheck {
    /// Measure the drives (blocking: each at most
    /// `storage_guard::CHECK_TIMEOUT`) given whether each is ready, and plan
    /// when due or when the usable drives changed.
    pub fn run(
        self,
        ready: impl Fn(&Path) -> bool,
        guard: &crate::storage_guard::StorageGuard,
    ) -> PoolCheckResult {
        use crate::recording::pool::Drive;
        let mut claimed = Vec::new();
        let mut drives: Vec<Drive> = self
            .pool
            .iter()
            .map(|root| {
                let ready = ready(root);
                // Being there is not enough: a failing drive often turns
                // read-only, with its marker still readable.
                let (space, problem) = if ready {
                    // Everything that touches the drive has the time limit:
                    // one that hangs must not stop the check of the others.
                    let unclaimed = self.unclaimed.contains(root);
                    let measured = crate::storage_guard::bounded_run(root, guard, move |root| {
                        let id = unclaimed.then(|| claim_existing(root)).transpose()?;
                        Ok((id, measure_drive(root)?))
                    });
                    match measured {
                        Ok((id, measured)) => {
                            claimed.extend(id.map(|id| (root.clone(), id)));
                            measured
                        }
                        Err(reason) => (None, Some(reason)),
                    }
                } else {
                    (None, None)
                };
                Drive {
                    root: root.clone(),
                    ready,
                    problem,
                    settling: self.returning.contains(root),
                    space,
                    recorded_bytes: 0,
                    recent_bytes: 0,
                }
            })
            .collect();
        let usable: Vec<PathBuf> = crate::recording::pool::candidates(&drives)
            .into_iter()
            .map(|drive| drive.root.clone())
            .collect();
        let plan = (self.due || usable != self.usable_before).then(|| {
            let now_ms = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
            let recent_since = now_ms - crate::recording::pool::RECENT_DAYS * 86_400_000;
            let rates = match self.db.lock() {
                Ok(conn) => {
                    for drive in &mut drives {
                        let (recorded, recent) =
                            indexed_bytes_under(&conn, &drive.root, recent_since);
                        drive.recorded_bytes = recorded;
                        drive.recent_bytes = recent;
                    }
                    camera_bytes_per_day(&conn, now_ms)
                }
                Err(_) => HashMap::new(),
            };
            let cameras: Vec<(String, Option<u64>)> = self
                .cameras
                .iter()
                .map(|id| (id.clone(), rates.get(id).copied()))
                .collect();
            crate::recording::pool::plan(&drives, self.threshold_percent, &cameras, &self.current)
        });
        PoolCheckResult {
            pool: self.pool,
            drives,
            claimed,
            usable,
            plan,
            today: self.today,
        }
    }
}

/// Bytes of indexed recordings under `root`: all, and those started since
/// `since_ms`. Reads the path index (a range of paths, not a scan).
fn indexed_bytes_under(conn: &rusqlite::Connection, root: &Path, since_ms: i64) -> (u64, u64) {
    let separator = std::path::MAIN_SEPARATOR;
    let base = root.to_string_lossy();
    let base = base.trim_end_matches(separator);
    let low = format!("{base}{separator}");
    let high = format!("{base}{}", char::from(separator as u8 + 1));
    conn.query_row(
        "SELECT COALESCE(SUM(size_bytes), 0), \
                COALESCE(SUM(CASE WHEN start_ts >= ?3 THEN size_bytes ELSE 0 END), 0) \
         FROM segments WHERE path >= ?1 AND path < ?2 AND local_deleted = 0",
        rusqlite::params![low, high, since_ms],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )
    .map(|(all, recent)| (all.max(0) as u64, recent.max(0) as u64))
    .unwrap_or((0, 0))
}

/// The bytes each camera records a day, from its last day of footage. A
/// camera that started less than a day ago is scaled up to a whole one:
/// counted as it is, one that has recorded for a minute would look idle and
/// the drives would be shared out wrongly until the next plan at midnight.
fn camera_bytes_per_day(conn: &rusqlite::Connection, now_ms: i64) -> HashMap<String, u64> {
    const DAY_MS: i64 = 86_400_000;
    // One short clip is no measure of a day of a camera recording events.
    const LEAST_MS: i64 = 600_000;
    let Ok(mut statement) = conn.prepare(
        "SELECT camera_id, COALESCE(SUM(size_bytes), 0), \
                (SELECT MIN(first.start_ts) FROM segments first \
                 WHERE first.camera_id = segments.camera_id) \
         FROM segments \
         WHERE start_ts >= ?1 AND local_deleted = 0 GROUP BY camera_id",
    ) else {
        return HashMap::new();
    };
    statement
        .query_map(rusqlite::params![now_ms - DAY_MS], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?.max(0),
                row.get::<_, i64>(2)?,
            ))
        })
        .map(|rows| {
            rows.filter_map(Result::ok)
                .map(|(id, bytes, first)| {
                    let seen = now_ms.saturating_sub(first).clamp(LEAST_MS, DAY_MS);
                    let day = i128::from(bytes) * i128::from(DAY_MS) / i128::from(seen);
                    (id, u64::try_from(day).unwrap_or(u64::MAX))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn expand_user_path(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        dirs::home_dir()
            .map(|h| h.join(rest))
            .unwrap_or_else(|| PathBuf::from(path))
    } else {
        PathBuf::from(path)
    }
}

/// The time zone a `config.set` asks for: `None` when it leaves it out,
/// `Some(None)` for `""` or `null` (the system time zone), else the zone's
/// canonical name. A name that is not a valid time zone fails.
fn timezone_change(value: &serde_json::Value) -> anyhow::Result<Option<Option<String>>> {
    match value.get("timezone") {
        None => Ok(None),
        Some(serde_json::Value::Null) => Ok(Some(None)),
        Some(serde_json::Value::String(name)) => crate::local_time::validate(name)
            .map(Some)
            .map_err(|error| anyhow::anyhow!("{error}")),
        Some(_) => anyhow::bail!(
            "the time zone must be a name such as Asia/Tokyo, or empty for the system time zone"
        ),
    }
}

/// Today's local date, `YYYY-MM-DD` (a recording folder's name), in the
/// recorder's time zone (the setting, else the system's). Read
/// thread-safely (`local_time`): `now_local` fails once the process has
/// threads, and the folder was then named by the UTC date (2026-11-26).
pub(crate) fn current_local_date_stamp() -> String {
    crate::local_time::date_stamp(OffsetDateTime::now_utc())
}

#[cfg(test)]
mod tests {
    use super::AppState;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;
    use nw_core::camera::CameraConfig;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::sync::watch;

    fn test_config_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("neurowatch-{name}-{nanos}.json"))
    }

    fn app_state(config: AppConfig) -> AppState {
        AppState::new(config, test_config_path("app-state"), HwAccelKind::Software)
    }

    fn init_gstreamer() {
        let _ = gstreamer::init();
    }

    /// A camera started by hand stopped being recorded after any restart of
    /// the recorder (an update, a crash, the recorder restarting itself).
    #[test]
    fn a_camera_started_by_hand_records_again_after_a_restart() {
        let root = test_config_path("manual").with_extension("");
        let kept = root.join("state").join("manual-recordings.json");
        let cam = camera("started-by-hand");
        let mut cfg = AppConfig::default();
        cfg.recording.storage_path = root.join("rec").to_string_lossy().into_owned();
        cfg.cameras.push(cam.clone());

        let mut st = app_state(cfg.clone());
        st.keep_manual_recordings_in(kept.clone());
        assert_eq!(
            st.restore_manual_recordings(),
            0,
            "nothing started by hand yet"
        );
        st.start_manual_recording(&cam).unwrap();
        assert!(st.recording.wants_recording(&cam.id));

        // The recorder restarts: a new state from the same settings.
        let mut st = app_state(cfg.clone());
        assert!(
            !st.recording.wants_recording(&cam.id),
            "its settings do not record it"
        );
        st.keep_manual_recordings_in(kept.clone());
        assert_eq!(st.restore_manual_recordings(), 1);
        assert!(st.recording.wants_recording(&cam.id));
        assert!(st.recording.has_manual_override(&cam.id));

        // Stopped by hand: not started again by the next restart.
        st.recording.stop(&cam.id);
        st.forget_manual_recording(&cam.id);
        let mut st = app_state(cfg.clone());
        st.keep_manual_recordings_in(kept.clone());
        assert_eq!(st.restore_manual_recordings(), 0);

        // A camera removed meanwhile is forgotten, not an error.
        crate::recording::manual::remember(&kept, "removed-camera");
        let mut st = app_state(cfg);
        st.keep_manual_recordings_in(kept.clone());
        assert_eq!(st.restore_manual_recordings(), 0);
        assert!(crate::recording::manual::read(&kept).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Mount protection: a location recorded to before, whose marker is
    /// gone (an unmounted share leaves an empty mount point), gets no new
    /// folders and no recording; the camera reports `failed`; recording
    /// resumes when the marker is back.
    #[tokio::test]
    async fn a_missing_recording_location_is_never_recorded_to_and_resumes_when_back() {
        use crate::storage_guard::{Readiness, MARKER_FILE};
        init_gstreamer();
        let root = test_config_path("mount").with_extension("");
        let mut cam = camera("on-the-nas");
        cam.recording.local.enabled = true;
        let mut cfg = AppConfig::default();
        cfg.recording.storage_path = root.to_string_lossy().into_owned();
        cfg.cameras.push(cam.clone());
        let mut st = app_state(cfg);

        st.restart_ingest(&cam);
        assert!(
            st.recording.wants_recording(&cam.id),
            "first use claims the location"
        );
        assert!(root.join(MARKER_FILE).is_file());
        let id = st.config.recording.storage_ids[&root.to_string_lossy().into_owned()].clone();
        let saved = crate::config::AppConfig::load_or_default(&st.config_path).unwrap();
        assert_eq!(
            saved.recording.storage_ids.values().next(),
            Some(&id),
            "the id is saved"
        );

        // The share is unmounted: an empty folder, no marker.
        st.stop_supervisor(&cam.id);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        st.storage.set(&root, Readiness::Missing("gone".into()));
        st.reconcile_recording_policies();
        st.restart_ingest(&cam);
        assert!(st.storage_blocked(&cam.id).is_some());
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "nothing was created on the empty mount point"
        );
        // Asking again re-checks nothing (the periodic check does) and still refuses.
        assert!(st.ensure_storage(&root).is_err());

        // Mounted again: the marker is there; the next check sees it.
        std::fs::write(root.join(MARKER_FILE), format!("x\nid={id}\n")).unwrap();
        st.storage.set(&root, Readiness::Ready);
        st.reconcile_recording_policies();
        assert!(st.recording.wants_recording(&cam.id), "recording resumes");
        assert!(st.storage_blocked(&cam.id).is_none());
        st.stop_supervisor(&cam.id);
        std::fs::remove_dir_all(root).unwrap();
        let _ = std::fs::remove_file(&st.config_path);
    }

    #[tokio::test]
    async fn off_policy_pauses_automatic_ingest_recording_but_not_manual_start() {
        init_gstreamer();
        let root = test_config_path("off-policy").with_extension("");
        let mut cam = camera("policy-off");
        cam.recording.local.enabled = true;
        cam.recording.mode = nw_core::camera::RecordingMode::Off;
        let mut cfg = AppConfig::default();
        cfg.recording.storage_path = root.to_string_lossy().into_owned();
        let mut st = app_state(cfg);
        st.restart_ingest(&cam);
        st.recording.start(cam.id.clone(), root.clone());
        st.restart_ingest(&cam);
        assert!(st.recording.wants_recording(&cam.id));
        st.stop_supervisor(&cam.id);
        if root.exists() {
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    fn camera(id: &str) -> CameraConfig {
        let mut cam = CameraConfig::new("Camera", "rtsp://example.invalid/stream");
        cam.id = id.to_owned();
        cam
    }

    #[tokio::test]
    async fn spawn_supervisor_honors_persisted_local_recording_enabled() {
        init_gstreamer();
        let mut cam = camera("cam-local-enabled");
        cam.recording.local.enabled = true;

        let mut st = app_state(AppConfig::default());
        st.spawn_supervisor(&cam);

        assert!(st.recording.wants_recording(&cam.id));
        assert!(st.recording.recording_storage_path(&cam.id).is_some());

        st.stop_supervisor(&cam.id);
    }

    #[tokio::test]
    async fn recordings_follow_a_new_recording_location() {
        init_gstreamer();
        let old_base = test_config_path("old-location").with_extension("");
        let new_base = test_config_path("new-location").with_extension("");
        let own = test_config_path("own-folder").with_extension("");
        let mut follows = camera("cam-follows");
        follows.recording.local.enabled = true;
        let mut keeps = camera("cam-keeps");
        keeps.recording.local.enabled = true;
        keeps.recording.local.storage_path = Some(own.display().to_string());
        let mut cfg = AppConfig::default();
        cfg.recording.storage_path = old_base.display().to_string();
        cfg.cameras = vec![follows.clone(), keeps.clone()];
        let mut st = app_state(cfg);
        st.spawn_supervisor(&follows);
        st.spawn_supervisor(&keeps);

        st.update_config_settings(
            &serde_json::json!({"recording": {"storage_path": new_base.display().to_string()}}),
        )
        .expect("settings should save");

        let moved = st.recording.recording_storage_path(&follows.id).cloned();
        let kept = st.recording.recording_storage_path(&keeps.id).cloned();
        st.stop_all();
        let _ = std::fs::remove_file(&st.config_path);
        for dir in [&old_base, &new_base, &own] {
            let _ = std::fs::remove_dir_all(dir);
        }
        assert!(moved.is_some_and(|path| path.starts_with(&new_base)));
        assert!(kept.is_some_and(|path| path.starts_with(&own)));
    }

    #[tokio::test]
    async fn preview_frame_rates_default_to_the_old_limits_and_are_clamped() {
        use crate::config::PreviewFpsConfig;
        let older: crate::config::UiConfig =
            serde_json::from_value(serde_json::json!({"theme": "dark", "fullscreen": true}))
                .expect("a config without the setting still loads");
        assert_eq!(older.preview_fps, PreviewFpsConfig::default());
        let partial: PreviewFpsConfig = serde_json::from_value(serde_json::json!({"single": 30}))
            .expect("missing fields take their defaults");
        assert_eq!((partial.single, partial.wall), (30, 15));

        let mut st = app_state(AppConfig::default());
        let defaults = st.config.ui.preview_fps;
        assert_eq!(
            (
                defaults.single,
                defaults.wall,
                defaults.dense,
                defaults.hidden
            ),
            (25, 15, 4, 2)
        );
        st.update_config_settings(&serde_json::json!({"ui": {"preview_fps": {
            "single": 30, "wall": 30, "dense": 0, "hidden": 500,
        }}}))
        .expect("settings should save");
        let _ = std::fs::remove_file(&st.config_path);
        let fps = st.config.ui.preview_fps;
        assert_eq!((fps.single, fps.wall), (30, 30));
        assert_eq!(fps.dense, 1, "at least 1 fps");
        assert_eq!(fps.hidden, 30, "hidden pages at most 30 fps");
    }

    #[tokio::test]
    async fn the_fullscreen_status_overlay_is_on_by_default_and_can_be_turned_off() {
        let older: crate::config::UiConfig =
            serde_json::from_value(serde_json::json!({"theme": "dark", "fullscreen": true}))
                .expect("a config without the setting still loads");
        assert!(older.fullscreen_status, "older configs keep the overlay on");
        assert_eq!(older.fullscreen_status_opacity, 50);

        let mut st = app_state(AppConfig::default());
        assert!(st.config.ui.fullscreen_status);
        st.update_config_settings(&serde_json::json!({"ui": {"fullscreen_status": false}}))
            .expect("settings should save");
        assert!(!st.config.ui.fullscreen_status);
        st.update_config_settings(&serde_json::json!({"ui": {"fullscreen_status_opacity": 30}}))
            .expect("settings should save");
        assert_eq!(st.config.ui.fullscreen_status_opacity, 30);
        st.update_config_settings(&serde_json::json!({"ui": {"fullscreen_status_opacity": 400}}))
            .expect("settings should save");
        let _ = std::fs::remove_file(&st.config_path);
        assert_eq!(
            st.config.ui.fullscreen_status_opacity, 100,
            "clamped to 100%"
        );
        assert!(st.config.ui.fullscreen, "other ui settings are unchanged");
    }

    #[tokio::test]
    async fn each_tile_keeps_its_own_plugin_view() {
        use crate::config::TilePluginView;
        let older: crate::config::UiConfig =
            serde_json::from_value(serde_json::json!({"theme": "dark", "fullscreen": true}))
                .expect("a config without the setting still loads");
        assert!(older.tile_plugins.is_empty());
        let mut st = app_state(AppConfig::default());
        st.update_config_settings(&serde_json::json!({"ui": {"tile_plugins": {
            "door": {"drawings": false, "counts": true},
            "gate": {"counts": true},
        }}}))
        .expect("settings should save");
        assert_eq!(
            st.config.ui.tile_plugins["door"],
            TilePluginView {
                drawings: false,
                counts: true
            }
        );
        assert!(
            st.config.ui.tile_plugins["gate"].drawings,
            "drawings stay on unless switched off"
        );
        st.update_config_settings(&serde_json::json!({"ui": {"tile_plugins": "nonsense"}}))
            .expect("settings should save");
        assert_eq!(st.config.ui.tile_plugins.len(), 2, "bad values are ignored");
        let saved = std::fs::read_to_string(&st.config_path).expect("the config was written");
        let _ = std::fs::remove_file(&st.config_path);
        assert!(saved.contains("tile_plugins"), "survives a restart");
    }

    #[tokio::test]
    async fn the_tile_info_strip_is_on_by_default_and_can_be_switched_off() {
        let older: crate::config::UiConfig =
            serde_json::from_value(serde_json::json!({"theme": "dark", "fullscreen": true}))
                .expect("a config without the setting still loads");
        assert!(older.show_tile_info);
        let mut st = app_state(AppConfig::default());
        st.update_config_settings(&serde_json::json!({"ui": {"show_tile_info": false}}))
            .expect("settings should save");
        st.update_config_settings(&serde_json::json!({"ui": {"theme": "dark"}}))
            .expect("settings should save");
        let saved = std::fs::read_to_string(&st.config_path).expect("the config was written");
        let _ = std::fs::remove_file(&st.config_path);
        assert!(!st.config.ui.show_tile_info, "kept when a save omits it");
        let saved: AppConfig = serde_json::from_str(&saved).expect("the config reads back");
        assert!(!saved.ui.show_tile_info, "survives a restart");
    }

    #[tokio::test]
    async fn a_smartv_opened_large_is_made_of_tiles_until_chosen_otherwise() {
        use crate::config::{SmartvLarge, UiConfig};
        for ui in [
            serde_json::json!({"theme": "dark", "fullscreen": true}),
            serde_json::json!({"theme": "dark", "fullscreen": true, "smartv_large": "newer"}),
        ] {
            let read: UiConfig = serde_json::from_value(ui).expect("the config still loads");
            assert_eq!(read.smartv_large, SmartvLarge::Tiles);
        }
        let mut st = app_state(AppConfig::default());
        for ui in [
            serde_json::json!({"smartv_large": "video"}),
            serde_json::json!({"theme": "dark"}),
            serde_json::json!({"smartv_large": "nonsense"}),
        ] {
            st.update_config_settings(&serde_json::json!({ "ui": ui }))
                .expect("settings should save");
        }
        let saved = std::fs::read_to_string(&st.config_path).expect("the config was written");
        let _ = std::fs::remove_file(&st.config_path);
        assert_eq!(st.config.ui.smartv_large, SmartvLarge::Video);
        let saved: AppConfig = serde_json::from_str(&saved).expect("the config reads back");
        assert_eq!(saved.ui.smartv_large, SmartvLarge::Video);
    }

    #[tokio::test]
    async fn wall_drawings_default_to_each_cameras_choice_and_can_change() {
        use crate::config::WallDrawings;
        let older: crate::config::UiConfig =
            serde_json::from_value(serde_json::json!({"theme": "dark", "fullscreen": true}))
                .expect("a config without the setting still loads");
        assert_eq!(older.wall_drawings, WallDrawings::Chosen);
        assert!(!older.show_counts, "counts only when asked for");
        assert!(older.drawings_on_analysed, "analysed pictures by default");
        let mut st = app_state(AppConfig::default());
        st.update_config_settings(&serde_json::json!({"ui": {"wall_drawings": "all"}}))
            .expect("settings should save");
        assert_eq!(st.config.ui.wall_drawings, WallDrawings::All);
        st.update_config_settings(&serde_json::json!({"ui": {"drawings_on_analysed": false}}))
            .expect("settings should save");
        assert!(!st.config.ui.drawings_on_analysed);
        st.update_config_settings(&serde_json::json!({"ui": {"wall_drawings": "nonsense"}}))
            .expect("settings should save");
        let _ = std::fs::remove_file(&st.config_path);
        assert_eq!(
            st.config.ui.wall_drawings,
            WallDrawings::All,
            "unknown values are ignored"
        );
    }

    #[tokio::test]
    async fn spawn_supervisor_does_not_record_when_local_recording_is_disabled() {
        init_gstreamer();
        let cam = camera("cam-local-disabled");

        let mut st = app_state(AppConfig::default());
        st.spawn_supervisor(&cam);

        assert!(st.recording.recording_storage_path(&cam.id).is_none());

        st.stop_supervisor(&cam.id);
    }

    #[tokio::test]
    async fn spawn_supervisor_preserves_existing_manual_recording_state() {
        init_gstreamer();
        let mut cam = camera("cam-manual");
        cam.recording.local.enabled = true;
        let manual_path = std::env::temp_dir().join("neurowatch-manual-recording");

        let mut st = app_state(AppConfig::default());
        st.recording.start(cam.id.clone(), manual_path.clone());
        st.spawn_supervisor(&cam);

        assert_eq!(
            st.recording.recording_storage_path(&cam.id),
            Some(&manual_path)
        );

        st.stop_supervisor(&cam.id);
    }

    #[tokio::test]
    async fn spawn_supervisor_preserves_manual_stop_over_persisted_local_recording() {
        init_gstreamer();
        let mut cam = camera("cam-manual-stop");
        cam.recording.local.enabled = true;
        let manual_path = std::env::temp_dir().join("neurowatch-manual-stop-recording");

        let mut st = app_state(AppConfig::default());
        st.recording.start(cam.id.clone(), manual_path);
        st.recording.stop(&cam.id);
        st.spawn_supervisor(&cam);

        assert!(st.recording.recording_storage_path(&cam.id).is_none());

        st.stop_supervisor(&cam.id);
    }

    #[tokio::test]
    async fn spawn_supervisor_reports_failed_teardown_without_blocking_control_plane() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        init_gstreamer();
        let cam = camera("cam-slow-teardown");
        let mut st = app_state(AppConfig::default());
        let assignment = st.local_assignment(&cam);
        st.assignment_registry.install(assignment.clone()).unwrap();
        let unreleased = st
            .assignment_registry
            .acquire(&assignment, time::OffsetDateTime::now_utc())
            .expect("initial assignment should acquire");
        let registry = Arc::clone(&st.assignment_registry);
        let state = Arc::new(tokio::sync::RwLock::new(st));

        let start = Instant::now();
        let mut state_rx = {
            let mut st = state.write().await;
            st.spawn_view(&cam);
            st.supervisor_state_rx[&cam.id].clone()
        };
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "spawn must queue the replacement without waiting for prior teardown"
        );

        // This default current-thread Tokio runtime also proves the timer and
        // state readers can run while the blocking registry wait is in flight.
        tokio::time::timeout(Duration::from_millis(500), async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let st = state.read().await;
            assert_eq!(
                st.supervisor_state_rx[&cam.id].borrow().as_str(),
                "connecting"
            );
        })
        .await
        .expect("control-plane reads must stay responsive");

        tokio::time::timeout(Duration::from_secs(5), async {
            while state_rx.borrow().as_str() != "teardown_failed" {
                state_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("an unreleased prior owner must be reported after bounded retries");

        {
            use crate::stats::CameraHealthSource;
            let st = state.read().await;
            assert_eq!(st.stream_health.snapshot()[0].state, "teardown_failed");
        }
        let replacement = state.write().await.local_assignment(&cam);
        assert!(matches!(
            registry.acquire(&replacement, time::OffsetDateTime::now_utc()),
            Err(crate::assignment::AssignmentError::NotCurrent)
        ));

        // The prior owner's teardown ends late (a slow hardware decoder): the
        // replacement still starts. Before, it had given up for good and the
        // camera stayed frozen until its view was stopped and started again.
        unreleased.release();
        tokio::time::timeout(Duration::from_secs(5), async {
            while state_rx.borrow().as_str() == "teardown_failed" {
                state_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("the waiting replacement must start once the prior owner released");
        {
            use crate::stats::CameraHealthSource;
            let st = state.read().await;
            assert_ne!(st.stream_health.snapshot()[0].state, "teardown_failed");
            assert!(!st.view_ended(&cam.id), "the replacement supervisor runs");
        }
        state.write().await.stop_all();
    }

    #[tokio::test]
    async fn a_shown_view_whose_supervisor_exited_is_started_again() {
        use std::time::Duration;

        init_gstreamer();
        let cam = camera("cam-view-ended");
        let mut cfg = AppConfig::default();
        cfg.cameras.push(cam.clone());
        let mut st = app_state(cfg);
        st.set_view_demand("ui-test", [cam.id.clone()].into(), Duration::from_secs(10));
        let first = st.stop_txs[&cam.id].clone();
        // Lease renewals do not restart a running view.
        st.reconcile_views();
        assert!(first.same_channel(&st.stop_txs[&cam.id]));
        // Its supervisor exited although the wall still shows the camera.
        st.view_ended[&cam.id].store(true, std::sync::atomic::Ordering::SeqCst);
        st.reconcile_views();
        assert!(
            !first.same_channel(&st.stop_txs[&cam.id]),
            "a shown camera must get a new desktop view"
        );
        assert!(*first.borrow(), "the ended view is stopped");
        assert!(!st.view_ended(&cam.id));
        st.stop_all();
    }

    #[tokio::test]
    async fn background_replacement_installs_only_after_prior_owner_releases() {
        use std::sync::Arc;
        use std::time::Duration;

        let cam = camera("cam-delayed-replacement");
        let mut st = app_state(AppConfig::default());
        let initial = st.local_assignment(&cam);
        st.assignment_registry.install(initial.clone()).unwrap();
        let owner = st
            .assignment_registry
            .acquire(&initial, time::OffsetDateTime::now_utc())
            .unwrap();
        let replacement = st.local_assignment(&cam);
        let registry = Arc::clone(&st.assignment_registry);
        let (stop_tx, stop_rx) = watch::channel(false);
        let task_registry = Arc::clone(&registry);
        let task_assignment = replacement.clone();
        let task = tokio::task::spawn_blocking(move || {
            super::install_local_assignment(&*task_registry, &task_assignment, &stop_rx, || {})
        });

        // Wait for install to revoke the prior owner, without releasing its
        // active fence. There must still be no replacement owner at this point.
        tokio::time::timeout(Duration::from_secs(1), async {
            while owner.permits(time::OffsetDateTime::now_utc()) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background install must request prior teardown");
        assert!(!task.is_finished());
        assert!(matches!(
            registry.acquire(&replacement, time::OffsetDateTime::now_utc()),
            Err(crate::assignment::AssignmentError::NotCurrent)
        ));

        owner.release();
        assert_eq!(task.await.unwrap(), Ok(true));
        let replacement_owner = registry
            .acquire(&replacement, time::OffsetDateTime::now_utc())
            .expect("replacement can acquire only after verified teardown");
        replacement_owner.release();
        drop(stop_tx);
    }

    #[test]
    fn stopped_replacement_does_not_install_an_assignment() {
        use crate::assignment::LocalAssignmentRegistry;
        use time::OffsetDateTime;

        let cam = camera("cam-cancelled-startup");
        let mut st = app_state(AppConfig::default());
        let assignment = st.local_assignment(&cam);
        let registry = LocalAssignmentRegistry::new();
        let (stop_tx, stop_rx) = watch::channel(false);
        stop_tx.send(true).unwrap();

        assert_eq!(
            super::install_local_assignment(&registry, &assignment, &stop_rx, || {}),
            Ok(false)
        );
        assert!(registry
            .permits(&assignment, OffsetDateTime::now_utc())
            .is_err());
    }

    #[test]
    fn replacement_stopped_during_install_does_not_retry_or_start() {
        use crate::assignment::{ActiveAssignmentLease, AssignmentError, AssignmentRegistry};
        use nw_core::control_plane::CameraAssignment;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use time::OffsetDateTime;

        struct StoppedDuringInstall {
            stop_tx: watch::Sender<bool>,
            attempts: AtomicUsize,
        }
        impl AssignmentRegistry for StoppedDuringInstall {
            fn install(&self, _: CameraAssignment) -> Result<(), AssignmentError> {
                self.attempts.fetch_add(1, Ordering::Relaxed);
                self.stop_tx.send(true).unwrap();
                Err(AssignmentError::TeardownTimeout)
            }

            fn acquire(
                &self,
                _: &CameraAssignment,
                _: OffsetDateTime,
            ) -> Result<Box<dyn ActiveAssignmentLease>, AssignmentError> {
                panic!("a stopped replacement must never acquire ownership")
            }
        }

        let cam = camera("cam-superseded-startup");
        let mut st = app_state(AppConfig::default());
        let assignment = st.local_assignment(&cam);
        let (stop_tx, stop_rx) = watch::channel(false);
        let registry = StoppedDuringInstall {
            stop_tx,
            attempts: AtomicUsize::new(0),
        };

        assert_eq!(
            super::install_local_assignment(&registry, &assignment, &stop_rx, || {}),
            Ok(false)
        );
        assert_eq!(registry.attempts.load(Ordering::Relaxed), 1);
    }

    /// Deterministic recording lifecycle proof using an injectable state harness.
    ///
    /// The `watch::Sender<String>` acts as a stand-in for the real GStreamer
    /// pipeline state (the "recording branch event harness"). Injecting state
    /// transitions this way proves the AppState/RecordingSupervisor boundary
    /// without sleeping, using real network cameras, or relying on splitmuxsink
    /// timing. Each step asserts the exact expected status before advancing.
    ///
    /// Steps exercised:
    ///   1. `streaming`  — pipeline up, recording branch not yet open → `starting`
    ///   2. `recording_ready` — first segment opened (sink-open event) → `recording`
    ///   3. `error`      — pipeline failure → `failed`
    ///   4. disable + stop → `idle`; stop handle retained (fence in place)
    ///   5. repath: new storage path accepted while old fence prevents overlap
    #[test]
    fn recording_lifecycle_demonstrates_ready_failure_and_repath() {
        let cam_id = "cam-lifecycle".to_owned();
        let (stop_tx, _stop_rx) = watch::channel(false);
        let (state_tx, state_rx) = watch::channel("connecting".to_owned());
        let (_stream_info_tx, stream_info_rx) =
            watch::channel(crate::pipeline::supervisor::StreamInfo::default());

        let mut st = app_state(AppConfig::default());
        st.ingest.insert(
            cam_id.clone(),
            super::IngestHandle {
                stop_tx,
                state_rx,
                info_rx: stream_info_rx,
            },
        );
        st.recording
            .start(cam_id.clone(), std::path::PathBuf::from("/tmp/rec"));

        // 1. Pipeline reached streaming but recording branch not yet confirmed open.
        state_tx.send("streaming".to_owned()).unwrap();
        let statuses = st
            .recording
            .status_all_with_pipeline_states(&st.supervisor_states());
        assert_eq!(
            statuses.get(&cam_id).map(String::as_str),
            Some("starting"),
            "recording must report 'starting' until first segment is opened"
        );

        // 2. splitmuxsink-fragment-opened element message received by supervisor →
        //    supervisor publishes `recording_ready` (the definitive sink-open event).
        state_tx.send("recording_ready".to_owned()).unwrap();
        assert!(st.recording_pipeline_ready(&cam_id));
        let statuses = st
            .recording
            .status_all_with_pipeline_states(&st.supervisor_states());
        assert_eq!(
            statuses.get(&cam_id).map(String::as_str),
            Some("recording"),
            "recording must report 'recording' only after the sink-open event"
        );

        // 3. Pipeline failure maps to failed status.
        state_tx.send("error".to_owned()).unwrap();
        assert!(!st.recording_pipeline_ready(&cam_id));
        let statuses = st
            .recording
            .status_all_with_pipeline_states(&st.supervisor_states());
        assert_eq!(
            statuses.get(&cam_id).map(String::as_str),
            Some("failed"),
            "recording must report 'failed' on pipeline error"
        );

        // 4. The camera is fine and its video does not reach a file: not
        //    "recording", whatever the pipeline said.
        state_tx.send("recording_ready".to_owned()).unwrap();
        let progress = std::sync::Arc::clone(&st.stream_health.counters_for(&cam_id).recording);
        progress.failed("Recording is not being written");
        assert_eq!(
            st.recording_statuses().get(&cam_id).map(String::as_str),
            Some("starting"),
            "a recording that failed and is retried is not 'recording'"
        );
        assert_eq!(st.recording_failure(&cam_id), None, "still retrying");
        assert_eq!(
            st.reported_states().get(&cam_id).map(String::as_str),
            Some("streaming"),
            "the cloud is not told it records"
        );
        state_tx.send("streaming".to_owned()).unwrap();
        progress.failed("Recording is not being written");
        progress.failed("Recording is not being written");
        assert_eq!(
            st.recording_statuses().get(&cam_id).map(String::as_str),
            Some("failed"),
            "failed from the third failure in a row, with the camera streaming"
        );
        assert_eq!(
            st.recording_failure(&cam_id).as_deref(),
            Some("Recording is not being written")
        );
        // Writing again clears it.
        progress.file_closed();
        state_tx.send("recording_ready".to_owned()).unwrap();
        assert_eq!(
            st.recording_statuses().get(&cam_id).map(String::as_str),
            Some("recording")
        );

        // 5. Disable recording and stop the camera.
        st.recording.stop(&cam_id);
        st.stop_supervisor(&cam_id);
        let statuses = st
            .recording
            .status_all_with_pipeline_states(&st.supervisor_states());
        assert_eq!(
            statuses.get(&cam_id).map(String::as_str),
            Some("idle"),
            "recording must report 'idle' after recording is stopped"
        );

        // 5. Repath: new storage path accepted while the old fence is still in
        //    place (the background startup waits until the assignment registry clears).
        let new_path = std::path::PathBuf::from("/tmp/rec-new");
        st.recording.start(cam_id.clone(), new_path.clone());
        assert_eq!(
            st.recording.recording_storage_path(&cam_id),
            Some(&new_path),
            "repath must update the storage path"
        );
    }

    #[test]
    fn stop_supervisor_retains_handles_until_terminal_shutdown_state() {
        let cam_id = "cam-retain-stop-handles".to_owned();
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let (_state_tx, state_rx) = watch::channel("streaming".to_owned());
        let (_stream_info_tx, stream_info_rx) =
            watch::channel(crate::pipeline::supervisor::StreamInfo::default());
        let mut st = app_state(AppConfig::default());
        st.stop_txs.insert(cam_id.clone(), stop_tx);
        st.supervisor_state_rx.insert(cam_id.clone(), state_rx);
        st.supervisor_stream_info_rx
            .insert(cam_id.clone(), stream_info_rx);

        st.stop_supervisor(&cam_id);

        assert!(*stop_rx.borrow_and_update());
        assert!(st.stop_txs.contains_key(&cam_id));
        assert!(st.supervisor_state_rx.contains_key(&cam_id));
        assert!(st.supervisor_stream_info_rx.contains_key(&cam_id));
    }

    fn configured(cams: &[CameraConfig]) -> AppState {
        app_state(AppConfig {
            cameras: cams.to_vec(),
            ..AppConfig::default()
        })
    }

    #[tokio::test]
    async fn live_audio_follows_the_latest_listener_and_its_lease() {
        // File cameras: the listener thread ends at once (live audio needs RTSP).
        let mut a = CameraConfig::new("A", "/nonexistent/a.mkv");
        a.id = "cam-a".into();
        let mut b = CameraConfig::new("B", "/nonexistent/b.mkv");
        b.id = "cam-b".into();
        let mut st = configured(&[a, b]);
        let ttl = std::time::Duration::from_secs(10);
        assert_eq!(st.listening(), None);

        st.set_listen("ui-1", Some("cam-a".into()), ttl);
        assert_eq!(st.listening().as_deref(), Some("cam-a"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        st.set_listen("ui-2", Some("cam-b".into()), ttl);
        assert_eq!(
            st.listening().as_deref(),
            Some("cam-b"),
            "one output: the latest"
        );

        st.release_view_demand("ui-2");
        assert_eq!(st.listening().as_deref(), Some("cam-a"));
        st.set_listen("ui-1", None, ttl);
        assert_eq!(st.listening(), None, "stop listening");

        st.set_listen(
            "ui-1",
            Some("cam-a".into()),
            std::time::Duration::from_millis(1),
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        st.expire_view_demand(std::time::Instant::now());
        assert_eq!(st.listening(), None, "a UI that stops renewing goes silent");

        st.set_listen("ui-1", Some("cam-gone".into()), ttl);
        assert_eq!(st.listening(), None, "only configured cameras");

        st.set_headless(true);
        st.set_listen("ui-1", Some("cam-a".into()), ttl);
        assert_eq!(st.listening(), None, "headless has no audio output");
        st.stop_all();
    }

    #[tokio::test]
    async fn a_camera_is_decoded_only_while_a_desktop_view_shows_it() {
        init_gstreamer();
        let (a, b) = (camera("cam-view-a"), camera("cam-view-b"));
        let mut st = configured(&[a.clone(), b.clone()]);
        st.spawn_supervisor(&a);
        st.spawn_supervisor(&b);
        assert_eq!(st.active_views(), 0, "no desktop view: no decoder");
        assert_eq!(
            st.supervisor_states().len(),
            2,
            "every camera still has a status"
        );

        let shown = std::collections::HashSet::from([a.id.clone()]);
        st.set_view_demand("ui-1", shown.clone(), std::time::Duration::from_secs(10));
        assert_eq!(st.active_views(), 1);
        // A second UI showing the same camera shares its decoder.
        st.set_view_demand("ui-2", shown, std::time::Duration::from_secs(10));
        assert_eq!(st.active_views(), 1);
        st.release_view_demand("ui-1");
        assert_eq!(st.active_views(), 1, "still shown by ui-2");
        st.release_view_demand("ui-2");
        assert_eq!(st.active_views(), 0);
        st.stop_all();
    }

    #[tokio::test]
    async fn a_ui_that_stops_renewing_its_lease_releases_its_decoders() {
        init_gstreamer();
        let cam = camera("cam-view-lapse");
        let mut st = configured(std::slice::from_ref(&cam));
        st.spawn_supervisor(&cam);
        st.set_view_demand(
            "crashed-ui",
            std::collections::HashSet::from([cam.id.clone()]),
            std::time::Duration::from_millis(50),
        );
        assert_eq!(st.active_views(), 1);
        assert!(st.expire_view_demand(std::time::Instant::now()).is_empty());
        let lapsed =
            st.expire_view_demand(std::time::Instant::now() + std::time::Duration::from_secs(1));
        assert_eq!(lapsed, vec!["crashed-ui".to_owned()]);
        assert_eq!(st.active_views(), 0);
        st.stop_all();
    }

    #[tokio::test]
    async fn a_stream_switch_restarts_only_the_desktop_view() {
        init_gstreamer();
        let mut cam = camera("cam-view-switch");
        cam.sub_url = Some("rtsp://example.invalid/sub".into());
        let mut st = configured(std::slice::from_ref(&cam));
        st.spawn_supervisor(&cam);
        let ingest_before = st.ingest[&cam.id].stop_tx.clone();
        st.set_view_demand(
            "ui",
            std::collections::HashSet::from([cam.id.clone()]),
            std::time::Duration::from_secs(10),
        );
        st.set_live_stream(&cam.id, "main").unwrap();
        assert!(
            !*ingest_before.borrow(),
            "recording and status keep running"
        );
        assert!(ingest_before.same_channel(&st.ingest[&cam.id].stop_tx));
        assert_eq!(st.active_views(), 1);
        st.stop_all();
    }

    #[tokio::test]
    async fn a_switched_camera_is_marked_until_its_view_starts() {
        init_gstreamer();
        let mut cam = camera("cam-switched");
        cam.sub_url = Some("rtsp://example.invalid/sub".into());
        let mut st = configured(std::slice::from_ref(&cam));
        // Asked for before the view runs (alarm view): it still goes first.
        st.set_live_stream(&cam.id, "main").unwrap();
        assert!(st.switched.contains(&cam.id));
        st.spawn_view(&cam);
        assert!(!st.switched.contains(&cam.id));
        // The same stream again is no switch.
        st.set_live_stream(&cam.id, "main").unwrap();
        assert!(!st.switched.contains(&cam.id));
        st.stop_all();
    }

    #[tokio::test]
    async fn changing_recording_restarts_the_ingest_but_not_the_desktop_view() {
        init_gstreamer();
        let cam = camera("cam-view-record");
        let mut st = configured(std::slice::from_ref(&cam));
        st.spawn_supervisor(&cam);
        st.set_view_demand(
            "ui",
            std::collections::HashSet::from([cam.id.clone()]),
            std::time::Duration::from_secs(10),
        );
        let view_before = st.stop_txs[&cam.id].clone();
        st.recording
            .start(cam.id.clone(), std::env::temp_dir().join("nw-view-record"));
        st.restart_ingest(&cam);
        assert!(!*view_before.borrow(), "the desktop view was not restarted");
        assert!(view_before.same_channel(&st.stop_txs[&cam.id]));
        st.stop_all();
    }

    /// A USB camera is recorded only from the H.264 its shared connection
    /// encodes: on a computer without a hardware encoder its recording
    /// fails, saying why.
    #[tokio::test]
    async fn a_source_without_compressed_video_reports_recording_unsupported() {
        init_gstreamer();
        let mut cam = CameraConfig::new("USB", "/dev/video-neurowatch-test");
        cam.id = "cam-usb".into();
        cam.recording.local.enabled = true;
        let mut st = configured(std::slice::from_ref(&cam));
        st.spawn_supervisor(&cam);
        if crate::streams::local::hardware_encoder_installed() {
            assert!(!st.recording_unsupported(&cam.id));
        } else {
            assert!(st.recording_unsupported(&cam.id));
            assert_eq!(
                st.recording_failure(&cam.id).as_deref(),
                Some(crate::streams::local::NO_ENCODER)
            );
        }
        st.stop_all();
    }

    /// A Windows USB camera is recorded like a Linux one, on Windows only.
    #[tokio::test]
    async fn a_windows_usb_camera_reports_recording_unsupported() {
        init_gstreamer();
        let mut cam = CameraConfig::new("USB", crate::pipeline::capture::tests::mf_address());
        cam.id = "cam-usb-mf".into();
        cam.recording.local.enabled = true;
        let mut st = configured(std::slice::from_ref(&cam));
        st.spawn_supervisor(&cam);
        if cfg!(windows) && crate::streams::local::hardware_encoder_installed() {
            assert!(!st.recording_unsupported(&cam.id));
        } else {
            assert!(st.recording_unsupported(&cam.id));
            if !cfg!(windows) {
                assert_eq!(
                    st.recording_failure(&cam.id).as_deref(),
                    Some(crate::pipeline::capture::WINDOWS_ONLY)
                );
            }
        }
        st.stop_all();
    }

    /// With an encoder, a USB camera asked to record gets its recording,
    /// and only then is it encoded on its shared connection: once it is no
    /// longer recorded (or removed) its readers read the device as before.
    #[tokio::test]
    async fn a_usb_camera_is_recorded_where_it_can_be_encoded() {
        init_gstreamer();
        let mut cam = crate::streams::local::testing::camera();
        cam.id = "cam-usb-encoded".into();
        cam.recording.local.enabled = true;
        let mut st = configured(std::slice::from_ref(&cam));
        st.streams = std::sync::Arc::new(
            crate::streams::StreamHubs::default().with_mask_encoder("fakesink name=hub_mask_enc"),
        );
        st.spawn_supervisor(&cam);
        assert!(!st.recording_unsupported(&cam.id));
        assert_eq!(st.recording_failure(&cam.id), None);
        assert!(st.streams.encodes_capture(&cam), "recorded: encoded");
        // A desktop view shows it (where this computer allows live views).
        let view = crate::pipeline::hwaccel::live_view_block_reason()
            .is_none()
            .then(|| {
                st.spawn_view(&cam);
                st.stop_txs[&cam.id].subscribe()
            });

        cam.recording.local.enabled = false;
        st.config.cameras = vec![cam.clone()];
        st.restart_ingest(&cam);
        let encoded_unrecorded = st.streams.encodes_capture(&cam);
        if let Some(view) = view {
            let restarted = *view.borrow();
            let view = st.stop_txs[&cam.id].subscribe();
            st.restart_ingest(&cam);
            let left_alone = !*view.borrow();
            // Stopped first, so a failure below ends the test instead of
            // waiting on a view thread.
            st.stop_all();
            assert!(restarted, "the view starts again, on the device");
            assert!(left_alone, "no change: the view is left alone");
        }
        st.stop_all();
        assert!(!encoded_unrecorded, "not recorded: its device");

        cam.recording.local.enabled = true;
        st.config.cameras = vec![cam.clone()];
        st.restart_ingest(&cam);
        let encoded_again = st.streams.encodes_capture(&cam);
        st.stop_all();
        assert!(encoded_again, "recorded again");
        st.stop_supervisor(&cam.id);
        assert!(!st.streams.encodes_capture(&cam), "removed");
        st.stop_all();
    }

    /// A USB camera that is not recorded is not encoded: its view reads the
    /// device itself, exactly as before.
    #[tokio::test]
    async fn a_usb_camera_that_is_not_recorded_is_not_encoded() {
        init_gstreamer();
        let mut cam = crate::streams::local::testing::camera();
        cam.id = "cam-usb-live-only".into();
        cam.recording.local.enabled = false;
        let mut st = configured(std::slice::from_ref(&cam));
        st.streams = std::sync::Arc::new(
            crate::streams::StreamHubs::default().with_mask_encoder("fakesink name=hub_mask_enc"),
        );
        st.spawn_supervisor(&cam);
        assert!(!st.streams.encodes_capture(&cam));
        assert!(!st.recording_unsupported(&cam.id));
        assert_eq!(st.streams.open_count(), 0, "nothing opened the device");
        st.stop_all();
    }
}

#[cfg(test)]
#[path = "recording/qualification.rs"]
mod recording_qualification;

#[cfg(test)]
#[path = "recording/failover_tests.rs"]
mod failover_tests;

#[cfg(test)]
#[path = "recording/pool_tests.rs"]
mod pool_tests;
