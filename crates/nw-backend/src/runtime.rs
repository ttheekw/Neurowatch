//! Backend startup and shutdown.
//!
//! Responsibilities:
//! - Initialize GStreamer
//! - Load configuration
//! - Wire up pipeline supervisors, IPC server, shared memory
//! - Run NeuroWatch Cloud ([`crate::cloud`])
//! - Handle SIGTERM / SIGINT for graceful shutdown
//!
//! `nw-backend --supervise` runs [`crate::supervise`] instead, which runs
//! the backend as its child and starts it again after a crash.
//! `nw-backend --version` and `--help` only print ([`crate::cli`]).

use anyhow::Context as _;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};

use crate::app_state::AppState;
use crate::cloud::{Cloud, Services};
use crate::stats::gpu::{CachedGpuSource, SystemGpuProbe};
use crate::stats::ipc_metrics::IpcMetricsRecorder;
use crate::stats::system::ProcSystemCollector;
use crate::stats::{
    CameraHealthSource, GpuMetricsSource, IpcMetricsSource, PerformanceAggregator,
    SystemMetricsSource,
};
use crate::{discovery, events, ipc, pipeline, playback, recording, resource_limits, viewer};

/// Run the backend until it is stopped.
pub fn main() -> anyhow::Result<()> {
    // First: `--version` and `--help` print and exit, with nothing started.
    if crate::cli::answer(crate::cli::parse(std::env::args_os().skip(1))) {
        return Ok(());
    }
    if crate::supervise::requested() {
        std::process::exit(crate::supervise::main());
    }
    // `--verify-export <path>`: check an export and exit, no recorder started.
    if let Some(code) = crate::export::signing::command_line(config_path) {
        std::process::exit(code);
    }
    // Before any thread: glibc's malloc settings are process-wide.
    resource_limits::configure_memory();
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Failed to start the async runtime")?
        .block_on(run());
    if let Err(error) = &result {
        // Told to whoever looks (the tray, the command line), not only logged.
        crate::start_failure::note(&format!("{error:#}"));
        // A start that failed is no power loss (one small write; best effort).
        crate::run_marker::note_stopping();
    }
    result
}

/// How long reading the license file may take at startup before the Free
/// tier is kept for new cameras.
const LICENSE_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Read the license in `data_dir` on a blocking thread of its own, then use
/// it. A read that fails or takes too long leaves the Free tier for new
/// cameras; cameras that run are never affected.
fn spawn_license_load(state: Arc<RwLock<AppState>>, data_dir: PathBuf) {
    tokio::spawn(async move {
        let read =
            tokio::task::spawn_blocking(move || crate::license::LicenseState::load(&data_dir));
        match tokio::time::timeout(LICENSE_LOAD_TIMEOUT, read).await {
            Ok(Ok(license)) => {
                let limit = license.camera_limit();
                let status = license.status().as_str();
                let promoted = state.write().await.set_license(license);
                tracing::info!(limit, status, promoted, "Camera limit from the license");
            }
            Ok(Err(_)) | Err(_) => tracing::warn!(
                "The license could not be read in time; new cameras are limited to the Free tier \
                 until the next start. Cameras already added keep running"
            ),
        }
    });
}

/// The settings file: `NW_CONFIG`, else `<config dir>/neurowatch/config.json`.
fn config_path() -> PathBuf {
    PathBuf::from(std::env::var("NW_CONFIG").unwrap_or_else(|_| {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("neurowatch")
            .join("config.json")
            .to_string_lossy()
            .into_owned()
    }))
}

/// The time zone setting from the config, in force before anything reads a
/// local time (recording folders, schedules). A stored name that was not
/// valid was read as no setting; said here, now that the log is open.
fn apply_timezone(cfg: &crate::config::AppConfig) {
    if let Some(problem) = crate::config::take_refused_timezone() {
        tracing::warn!(%problem, "The time zone in the settings file is not valid; using the system time zone");
    }
    if let Err(error) = crate::local_time::set_zone(cfg.timezone.as_deref()) {
        // Checked when the config was read; never expected.
        tracing::warn!(%error, "The time zone setting could not be applied; using the system time zone");
    }
    let zone = crate::local_time::effective();
    tracing::info!(
        timezone = zone.name.as_deref().unwrap_or("(unnamed)"),
        source = ?zone.source,
        utc_offset_minutes = zone.utc_offset_minutes,
        abbreviation = %zone.abbreviation,
        "Local times follow this time zone"
    );
}

async fn run() -> anyhow::Result<()> {
    let config_path = config_path();

    let cfg = crate::config::AppConfig::load_or_default(&config_path).with_context(|| {
        format!(
            "The settings file {} could not be read",
            config_path.display()
        )
    })?;
    crate::logging::init(&cfg.debug);
    // How the previous run ended (one small file; the new note is written on
    // a thread of its own). Best effort: errors are ignored.
    crate::run_marker::note_start();
    // A panic stops the recorder (release builds abort). Its message went to
    // standard error only: into the log too, where it is looked for.
    crate::self_restart::note_start();
    let default_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(panic = %info, "The backend panicked");
        crate::start_failure::note(&info.to_string());
        default_panic(info);
    }));
    // First in the service log: which NeuroWatch this is (an update restarts
    // the service, so the log shows when the new version took over).
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        pid = std::process::id(),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        supervised = crate::supervise::supervised(),
        headless = std::env::var("NW_HEADLESS").is_ok_and(|v| v == "1"),
        "NeuroWatch backend starting"
    );
    if let Some((reason, restarts)) = crate::supervise::previous_exit() {
        tracing::warn!(
            reason = %reason,
            restarts,
            "Started again: the previous backend stopped unexpectedly"
        );
    }
    resource_limits::configure();
    apply_timezone(&cfg);

    // Initialize GStreamer — must happen before any gst:: calls
    gstreamer::init().context("Failed to initialize GStreamer")?;
    tracing::info!(
        version = %gstreamer::version_string(),
        "GStreamer initialized"
    );
    // GStreamer's own log joins the debug log, when that is on.
    crate::logging::apply(&cfg.debug);

    // Graceful shutdown channel
    let (shutdown_tx, _) = broadcast::channel::<()>(1);
    let shutdown_tx_clone = shutdown_tx.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        tracing::info!("Shutdown signal received — stopping gracefully");
        let _ = shutdown_tx_clone.send(());
    });

    tracing::info!(
        path = %config_path.display(),
        cameras = cfg.cameras.len(),
        "Config loaded"
    );

    // Probe hardware acceleration once at startup
    let hwaccel = pipeline::hwaccel::probe(cfg.video.decoder);
    tracing::info!(?hwaccel, "Hardware acceleration probed");
    if pipeline::hwaccel::waiting_for_gpu_access() {
        // Started before sign-in: GStreamer registered no hardware decoders,
        // and cannot for the life of this process. Once the graphics card can
        // be opened, stop cleanly and start again in place (`restart_in_place`).
        let restart = shutdown_tx.clone();
        tokio::spawn(async move {
            pipeline::hwaccel::gpu_accessible().await;
            tracing::info!(
                "The graphics card can be opened now; restarting the backend to decode video on it"
            );
            RESTART_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = restart.send(());
        });
    }

    // Build shared application state
    let mut initial_state = AppState::new(cfg.clone(), config_path.clone(), hwaccel);
    // `./neurowatch.sh --headless`: no desktop UI will read camera frames.
    let headless = std::env::var("NW_HEADLESS").is_ok_and(|value| value == "1");
    if headless {
        tracing::info!("Headless: no desktop UI; camera frames are converted only on demand");
    }
    initial_state.set_headless(headless);
    let cloud = Cloud::new();
    cloud.prepare(&mut initial_state);
    let state = Arc::new(RwLock::new(initial_state));
    crate::debug_monitor::spawn(Arc::clone(&state));
    // A recorder that is alive and stuck ends itself to be started again.
    crate::liveness::spawn(Arc::clone(&state));
    {
        let policy_state = Arc::clone(&state);
        let mut policy_shutdown = shutdown_tx.subscribe();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval_at(
                tokio::time::Instant::now() + std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(1),
            );
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = policy_shutdown.recv() => break,
                    _ = tick.tick() => policy_state.write().await.reconcile_recording_policies(),
                }
            }
        });
    }
    // Keep the segment index current in the background, so readers of it
    // (such as coverage reports) never wait for a scan; then delete the
    // oldest recordings beyond camera quotas or the disk threshold.
    let indexer = playback::handler::PlaybackHandler::new(Arc::clone(&state));
    let retention_state = Arc::clone(&state);
    tokio::spawn(async move {
        let mut retention = recording::retention::Retention::default();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut passes: u32 = 0;
        let mut was_stuck = false;
        loop {
            tick.tick().await;
            indexer.index_segments().await;
            // Never clean up on an index that has fallen behind a camera
            // that is recording (2026-11-26).
            indexer.catch_up().await;
            retention.run_once(&retention_state).await;
            // Cleanup deletes only what the index knows. Over the threshold
            // with nothing to delete, or once an hour anyway, the whole tree
            // is read again, so recordings the recent scan missed are found
            // (2026-11-26: a run writing into an old date folder for three
            // days was never indexed, and the disk filled).
            let stuck = retention.stuck().clone();
            let now_stuck = !stuck.is_empty();
            if (now_stuck && (!was_stuck || passes.is_multiple_of(FULL_RESCAN_WHILE_STUCK)))
                || passes.is_multiple_of(FULL_RESCAN_EVERY)
            {
                indexer.rescan_all();
            }
            if passes.is_multiple_of(FULL_RESCAN_EVERY) {
                recording::day_folders::remove_empty(&retention_state).await;
            }
            was_stuck = now_stuck;
            {
                let mut st = retention_state.write().await;
                st.cleanup_stuck = stuck;
                st.detector_silent = retention.detector_silent().clone();
            }
            // Old events: every 10 minutes is plenty.
            if passes.is_multiple_of(20) {
                events::prune_old(&retention_state).await;
                events::limit_pictures(&retention_state).await;
                // The audit log: past its retention, or over its cap.
                crate::audit::prune_old(&retention_state).await;
                // Exported clips older than the user asked to keep.
                let keep_days = retention_state.read().await.config.exports.keep_days;
                let _ = tokio::task::spawn_blocking(move || {
                    let deleted = crate::export::delete_older_than(
                        &crate::export::default_export_dir(),
                        keep_days,
                        std::time::SystemTime::now(),
                    );
                    if deleted > 0 {
                        tracing::info!(deleted, keep_days, "Old exported clips deleted");
                    }
                })
                .await;
                let db = Arc::clone(&retention_state.read().await.db);
                let history = retention_state
                    .read()
                    .await
                    .plugins
                    .overlays
                    .history
                    .clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let starts = db
                        .lock()
                        .ok()
                        .and_then(|conn| crate::plugin_host::history::recording_starts(&conn).ok());
                    if let (Some(history), Some(starts)) = (history, starts) {
                        if let Err(error) = history.prune(&starts) {
                            tracing::warn!(%error, "Could not prune drawing history");
                        }
                    }
                })
                .await;
            }
            passes = passes.wrapping_add(1);
        }
    });
    // Recording locations that go missing (an unmounted drive or share)
    // stop recording there, and resume it when they are back.
    tokio::spawn(crate::storage_guard::watch(
        Arc::clone(&state),
        shutdown_tx.subscribe(),
    ));
    // Which physical camera is behind each configured one (its MAC), for
    // NeuroWatch Cloud to notice a camera swapped at the same address.
    {
        let identities = Arc::clone(&state.read().await.identities);
        tokio::spawn(crate::camera_identity::run(
            Arc::clone(&state),
            identities,
            shutdown_tx.subscribe(),
        ));
    }
    // The daily recording proof digest, when turned on: read-only checks
    // on a low-priority task that never holds up recording or live view.
    tokio::spawn(crate::recording::proof::daily::run(
        Arc::clone(&state),
        shutdown_tx.subscribe(),
    ));
    // Each camera's security check: copies the firmware versions the
    // identity poller learned and caches camera host names' DNS answers. It
    // sends nothing to cameras (see `camera_security`).
    {
        let security = Arc::clone(&state.read().await.security);
        tokio::spawn(crate::camera_security::run(
            Arc::clone(&state),
            security,
            Some(crate::logging::state_dir().join(crate::camera_security::FILE_NAME)),
            shutdown_tx.subscribe(),
        ));
    }
    // How many days of footage are kept and will be (read only, low
    // priority, twice an hour; `storage.retention_forecast`).
    tokio::spawn(crate::recording::retention_forecast::run(
        Arc::clone(&state),
        Some(crate::logging::state_dir().join(crate::recording::retention_forecast::FILE_NAME)),
        shutdown_tx.subscribe(),
    ));
    // Older recordings move to the archive tier, when one is configured.
    tokio::spawn(crate::recording::archive::run(
        Arc::clone(&state),
        shutdown_tx.subscribe(),
    ));
    // Events: system health (camera offline, recording failed, disk low)
    // and the cameras' own events over ONVIF.
    {
        let (hub, onvif) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.onvif_events))
        };
        tokio::spawn(events::health::run(
            Arc::clone(&state),
            Arc::clone(&hub),
            shutdown_tx.subscribe(),
        ));
        // Every camera that should record is checked for video that reached
        // a file, whatever its status says.
        tokio::spawn(crate::recording::watchdog::run(
            Arc::clone(&state),
            shutdown_tx.clone(),
            shutdown_tx.subscribe(),
        ));
        // And the process itself for memory it should not hold.
        tokio::spawn(crate::resource_guard::run(
            Arc::clone(&state),
            shutdown_tx.clone(),
            shutdown_tx.subscribe(),
        ));
        tokio::spawn(onvif.run(Arc::clone(&state), hub, shutdown_tx.subscribe()));
        let (hub, plugins) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.plugins))
        };
        tokio::spawn(plugins.run(Arc::clone(&state), hub, shutdown_tx.subscribe()));
        tokio::spawn(crate::snapshot::run(
            Arc::clone(&state),
            shutdown_tx.subscribe(),
        ));
        // Camera picture health: low-priority checks of each camera's picture
        // against its reference, from streams already flowing only.
        let hub = Arc::clone(&state.read().await.events);
        tokio::spawn(crate::picture_health::run(
            Arc::clone(&state),
            hub,
            shutdown_tx.subscribe(),
        ));
        let (hub, alerts, mqtt) = {
            let st = state.read().await;
            (
                Arc::clone(&st.events),
                Arc::clone(&st.alerts),
                Arc::clone(&st.mqtt),
            )
        };
        tokio::spawn(alerts.run(
            Arc::clone(&state),
            Arc::clone(&hub),
            shutdown_tx.subscribe(),
        ));
        tokio::spawn(mqtt.run(Arc::clone(&state), hub, shutdown_tx.subscribe()));
        // RTSP restreaming: waits for its settings to switch it on; its
        // failures stay in its status.
        let restream = Arc::clone(&state.read().await.restream);
        tokio::spawn(restream.run(Arc::clone(&state), shutdown_tx.subscribe()));
        // Signed-in directory users are looked up again now and then.
        tokio::spawn(crate::accounts::directory::recheck::run(
            Arc::clone(&state),
            shutdown_tx.subscribe(),
        ));
        // Signed-in single sign-on users are checked with their provider.
        tokio::spawn(crate::accounts::oidc::recheck::run(
            Arc::clone(&state),
            shutdown_tx.subscribe(),
        ));
        // SAML sessions end on time, in the audit log.
        tokio::spawn(crate::accounts::saml::expiry::run(
            Arc::clone(&state),
            shutdown_tx.subscribe(),
        ));
    }
    // Spawn a pipeline supervisor for each configured camera
    {
        let mut st = state.write().await;
        // What was started by hand before the recorder stopped records again.
        st.keep_manual_recordings_in(crate::recording::manual::default_path());
        st.restore_manual_recordings();
        for cam in &cfg.cameras {
            st.spawn_supervisor(cam);
        }
    }
    tracing::info!(count = cfg.cameras.len(), "Pipeline supervisors spawned");
    // The license, after every configured camera has started: it only
    // decides how many cameras may be added (or held ones run again), and
    // reading it never delays or stops a camera (`crate::license`).
    spawn_license_load(
        Arc::clone(&state),
        crate::license::data_dir_for(&config_path),
    );
    // Every hour: warn after a trial ended and stop its extra cameras 14 days
    // later; once a day: a license upgraded on the website.
    tokio::spawn(crate::license::trial::run(
        Arc::clone(&state),
        shutdown_tx.subscribe(),
    ));

    // Build the native viewer runtime (probes for VideoOverlay-capable sinks).
    let viewer_caps = if pipeline::hwaccel::live_view_block_reason().is_some() {
        viewer::capabilities::ViewerCapabilities::unavailable("gstreamer_va_update_required")
    } else {
        viewer::probe_capabilities()
    };
    tracing::info!(
        available = viewer_caps.available,
        preferred_sink = ?viewer_caps.preferred_sink,
        reason = ?viewer_caps.reason,
        "Native viewer capabilities probed"
    );
    let viewer_manager = Arc::new(
        viewer::ViewerManager::new(hwaccel, viewer_caps)
            .with_stream_hubs(Arc::clone(&state.read().await.streams)),
    );
    // A desktop UI that stops renewing its view lease (closed or crashed)
    // must not leave decoders behind: drop lapsed leases, stop their views
    // and detach their native sessions.
    {
        let state = Arc::clone(&state);
        let viewer_manager = Arc::clone(&viewer_manager);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let lapsed = {
                    let mut st = state.write().await;
                    st.reconcile_always_decoders();
                    // Certificates trusted on first use, saved with their cameras.
                    st.save_certificate_pins();
                    st.expire_playback_sessions(std::time::Instant::now());
                    st.expire_view_demand(std::time::Instant::now())
                };
                for client in lapsed {
                    let detached = viewer_manager.detach_owner(&client);
                    if detached > 0 {
                        tracing::info!(
                            native_sessions = detached,
                            "Native sessions of a lapsed desktop view detached"
                        );
                    }
                }
            }
        });
    }

    // Offline network cameras found again at another IP address, in the
    // background; it never holds up starting or anything a camera does.
    tokio::spawn(crate::camera_recovery::run(
        Arc::clone(&state),
        Some(Arc::clone(&viewer_manager)),
        shutdown_tx.subscribe(),
    ));

    // What each camera can do (pan, tilt, zoom), asked in the background so
    // its controls open at once.
    tokio::spawn(crate::ptz::ahead::run(
        Arc::clone(&state),
        shutdown_tx.subscribe(),
    ));

    // Which cameras have a speaker, asked in the background so Talk is offered
    // only on those.
    tokio::spawn(crate::talk::ahead::run(
        Arc::clone(&state),
        crate::logging::state_dir().join(crate::talk::memory::FILE_NAME),
        shutdown_tx.subscribe(),
    ));

    // Build stats collectors: real system/GPU probes + shared per-camera
    // health registry + shared IPC recorder.
    let ipc_recorder = IpcMetricsRecorder::new();
    let system_source: Arc<dyn SystemMetricsSource> = Arc::new(ProcSystemCollector::new());
    let gpu_source: Arc<dyn GpuMetricsSource> = Arc::new(CachedGpuSource::spawn(
        SystemGpuProbe,
        std::time::Duration::from_secs(2),
    ));
    let ipc_source: Arc<dyn IpcMetricsSource> = Arc::new(ipc_recorder.clone());
    let camera_source: Arc<dyn CameraHealthSource> = state.read().await.stream_health.clone();
    let aggregator = Arc::new(PerformanceAggregator::new(
        system_source,
        gpu_source,
        ipc_source,
        camera_source,
    ));

    // One camera-search service for every client: they share its result
    // cache and its one-search-at-a-time limit.
    let discovery = Arc::new(discovery::DiscoveryService::new());
    let (exports, audit, db, overlays, backup) = {
        let st = state.read().await;
        (
            Arc::clone(&st.exports),
            Arc::clone(&st.audit),
            Arc::clone(&st.db),
            Arc::clone(&st.plugins.overlays),
            Arc::clone(&st.backup),
        )
    };
    let running_cloud = cloud.start(Services {
        state: Arc::clone(&state),
        viewer_manager: Arc::clone(&viewer_manager),
        stats: Arc::clone(&aggregator),
        discovery: Arc::clone(&discovery),
        exports,
        audit,
        db,
        overlays,
        backup,
        config_path: config_path.clone(),
        headless,
    });

    // Start IPC server
    let mut rpc_handler = ipc::handler::RpcHandler::new(
        Arc::clone(&state),
        Arc::clone(&viewer_manager),
        Arc::clone(&aggregator),
    )
    .with_discovery(discovery)
    .with_shutdown(shutdown_tx.clone());
    if let Some(cloud) = running_cloud.rpc() {
        rpc_handler = rpc_handler.with_cloud(cloud);
    }
    let handler = Arc::new(rpc_handler);
    let ipc_shutdown = shutdown_tx.subscribe();
    let ipc_metrics = ipc_recorder.clone();
    // Without its IPC endpoint nothing can reach or stop this backend (the UI,
    // the tray, the service manager): stop, and exit with an error so the
    // service manager sees a failed start instead of a running service.
    let ipc_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ipc_failure = Arc::clone(&ipc_failed);
    let ipc_stop = shutdown_tx.clone();
    tokio::spawn(async move {
        if let Err(e) = ipc::server::run(handler, ipc_shutdown, ipc_metrics).await {
            tracing::error!(error = %e, "IPC server failed; stopping the backend");
            crate::start_failure::note(&e.to_string());
            ipc_failure.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = ipc_stop.send(());
        }
    });

    // Still up after a moment (the control address was bound): started.
    let up = Arc::clone(&ipc_failed);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        if !up.load(std::sync::atomic::Ordering::SeqCst) {
            crate::start_failure::started();
        }
    });

    // Wait for shutdown signal
    shutdown_tx.subscribe().recv().await.ok();
    shutdown_watchdog();
    // This stop was asked for: noted off the shutdown path (the exit guard
    // above is already armed), so the next start does not read it as a
    // power loss.
    let run_marker = tokio::task::spawn_blocking(crate::run_marker::note_stopping);

    running_cloud.shutdown().await;

    // Stop all camera supervisors, giving each time to finalize its recording.
    let supervisors = {
        let mut st = state.write().await;
        st.stop_all();
        st.take_supervisor_tasks()
    };
    for task in supervisors {
        let _ = task.await;
    }
    // Recordings are finished: close any camera connection still open.
    state.read().await.streams.shutdown();
    state.read().await.events.flush();
    let audit = Arc::clone(&state.read().await.audit);
    audit.flush().await;

    // Recordings are finished; give the stop note a moment to reach the
    // drive before the process ends or replaces itself (bounded).
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run_marker).await;

    tracing::info!("Neurowatch backend stopped");
    if ipc_failed.load(std::sync::atomic::Ordering::SeqCst) {
        anyhow::bail!("the IPC server could not run; see the log above");
    }
    if RESTART_REQUESTED.load(std::sync::atomic::Ordering::SeqCst) {
        restart_in_place();
    }
    Ok(())
}

/// Set when the backend stops only to start again (`restart_in_place`).
static RESTART_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Make the next graceful stop start the backend again (`restart_in_place`),
/// e.g. to apply a changed video decoder choice. The caller then sends the
/// shutdown signal.
pub fn request_restart() {
    RESTART_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Exit status asking a service manager to start the backend again, when it
/// cannot replace itself (systemd `Restart=on-failure`, the dev supervisor,
/// [`crate::supervise`]).
const RESTART_EXIT_CODE: i32 = crate::supervise::RESTART_EXIT_CODE;

/// Replace this process with a fresh backend: same program, arguments,
/// environment and PID, so the service manager (systemd, the dev supervisor,
/// a detached start) sees no exit. Called after a graceful stop: recordings
/// are finished and the IPC socket closed. Should that fail, exit non-zero so
/// a service manager starts it again. Windows cannot replace a process: a
/// detached copy (same program, arguments, environment and log handles)
/// starts, and this one exits. Under [`crate::supervise`] it exits with
/// [`RESTART_EXIT_CODE`] and the supervisor starts it again.
/// Index passes (30 s each) between full rescans of every recording folder.
const FULL_RESCAN_EVERY: u32 = 120;
/// While cleanup is stuck over the threshold: a full rescan this often.
const FULL_RESCAN_WHILE_STUCK: u32 = 20;

fn restart_in_place() -> ! {
    if crate::supervise::supervised() {
        tracing::info!("Restarting: the supervisor starts the backend again");
        std::process::exit(RESTART_EXIT_CODE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        match std::env::current_exe() {
            Ok(program) => {
                let error = std::process::Command::new(program)
                    .args(std::env::args_os().skip(1))
                    .exec();
                tracing::error!(%error, "Could not restart the backend in place; exiting so it is started again");
            }
            Err(error) => {
                tracing::error!(%error, "Could not find the backend program to restart; exiting so it is started again")
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
        match std::env::current_exe() {
            Ok(program) => {
                let spawn = |flags: u32| {
                    std::process::Command::new(&program)
                        .args(std::env::args_os().skip(1))
                        .creation_flags(flags)
                        .spawn()
                };
                // A job that forbids breakaway: still detached.
                match spawn(flags | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(flags)) {
                    Ok(child) => {
                        tracing::info!(pid = child.id(), "Started the backend again");
                        std::process::exit(0);
                    }
                    Err(error) => {
                        tracing::error!(%error, "Could not restart the backend; exiting so it is started again")
                    }
                }
            }
            Err(error) => {
                tracing::error!(%error, "Could not find the backend program to restart; exiting so it is started again")
            }
        }
    }
    std::process::exit(RESTART_EXIT_CODE);
}

/// SIGINT (Ctrl+C) or, on Unix, SIGTERM — what the launchers send when the
/// desktop UI closes. Without the SIGTERM arm the process died on the spot:
/// recordings were not finalized and nothing heard the backend leave.
/// Longest a graceful shutdown may take. Camera supervisors run on Tokio's
/// blocking pool, and a GStreamer teardown that blocks (for example on a camera
/// that just went away) would otherwise keep the process alive forever.
const SHUTDOWN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

/// Bound the graceful shutdown that just started: a second Ctrl+C or SIGTERM
/// exits at once, and the process exits on its own after [`SHUTDOWN_DEADLINE`].
fn shutdown_watchdog() {
    tokio::spawn(async {
        wait_for_shutdown_signal().await;
        tracing::warn!("Second stop signal: exiting without waiting for cameras to stop");
        std::process::exit(130);
    });
    // A plain thread: it must keep running while the runtime itself shuts down.
    std::thread::spawn(|| {
        std::thread::sleep(SHUTDOWN_DEADLINE);
        tracing::warn!(
            seconds = SHUTDOWN_DEADLINE.as_secs(),
            "Cameras did not stop in time; exiting anyway (their last recording segment may be incomplete)"
        );
        if RESTART_REQUESTED.load(std::sync::atomic::Ordering::SeqCst) {
            restart_in_place();
        }
        std::process::exit(0);
    });
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "SIGTERM handler unavailable; only Ctrl+C stops gracefully")
            }
        }
    }
    tokio::signal::ctrl_c().await.ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The setting read from the config is in force once the recorder has
    /// started, before anything names a recording folder.
    #[test]
    fn startup_applies_the_stored_time_zone() {
        let _zone = crate::local_time::testing::change_blocking();
        let path =
            std::env::temp_dir().join(format!("nw-runtime-timezone-{}.json", uuid::Uuid::new_v4()));
        let stored = crate::config::AppConfig {
            timezone: Some("America/New_York".into()),
            ..crate::config::AppConfig::default()
        };
        stored.save(&path).unwrap();
        let cfg = crate::config::AppConfig::load_or_default(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        apply_timezone(&cfg);
        assert_eq!(
            crate::local_time::zone_setting().as_deref(),
            Some("America/New_York")
        );
        let zone = crate::local_time::effective();
        assert_eq!(zone.source, crate::local_time::ZoneSource::Setting);
        assert!([-300, -240].contains(&zone.utc_offset_minutes));

        // No setting: the system zone, as before the setting existed.
        apply_timezone(&crate::config::AppConfig::default());
        assert_eq!(crate::local_time::zone_setting(), None);
        assert_ne!(
            crate::local_time::effective().source,
            crate::local_time::ZoneSource::Setting
        );
    }
}
