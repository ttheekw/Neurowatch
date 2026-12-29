//! NeuroWatch Cloud: linking with an enrollment code, signed check-ins and
//! the WebSocket control plane, browser live view and playback over LiveKit,
//! portal clip export, thumbnails, diagnostics and (headless) portal-managed
//! settings. Local live view, recording and playback never depend on it.
//!
//! The runtime calls it at three points: [`Cloud::prepare`] before any camera
//! starts (it installs the [`crate::taps`] on the state), [`Cloud::start`] once
//! the local services run and before the IPC server accepts connections, and
//! [`RunningCloud::shutdown`] when the backend stops, before the cameras stop.

pub mod backup;
pub mod backup_events;
pub mod backup_sound;
pub mod cloud_handler;
pub mod encoded_replay;
pub mod event_notices;
pub mod hosted_health;
pub mod link;
pub mod live_publish;
pub mod mcp_policy;
pub mod media_publish;
pub mod permits;
pub mod playback_publish;
pub mod previews;
pub mod recorder_checks;
pub mod remote_config;
pub mod restream_config;
pub mod services;
pub mod smart_publish;
pub mod smart_streams;
pub mod snapshots;
pub mod thumbnails;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::RwLock;

use crate::app_state::{self, AppState};
use crate::discovery::DiscoveryService;
use crate::stats::PerformanceAggregator;
use crate::viewer::ViewerManager;
use crate::{ipc, playback, storage_drives};

use cloud_handler::CloudMethods;
use link::key_handover::{self, KeyHandover};
use link::{CloudError, CloudNode, CloudOptions, CloudScheduler, EndpointPolicy, SchedulerHandle};

/// The backend's running services, handed to [`Cloud::start`].
pub struct Services {
    pub state: Arc<RwLock<AppState>>,
    pub viewer_manager: Arc<ViewerManager>,
    pub stats: Arc<PerformanceAggregator>,
    /// The one camera-search service (its cache and one-search-at-a-time limit).
    pub discovery: Arc<DiscoveryService>,
    /// Clip export jobs, shared by every client.
    pub exports: Arc<crate::export::ExportService>,
    /// The audit log (`AppState::audit`): the portal's clip exports and
    /// changes to the approved devices.
    pub audit: Arc<crate::audit::AuditLog>,
    /// The recorder database (`AppState::db`): the approved device list.
    pub db: Arc<std::sync::Mutex<rusqlite::Connection>>,
    /// Analytics plugins' drawings, sent to browsers watching a camera live.
    pub overlays: Arc<crate::plugin_host::OverlayStore>,
    /// Cloud Backup's status, shared with health events and `system.status`
    /// (`AppState::backup`).
    pub backup: Arc<backup::BackupStatus>,
    pub config_path: PathBuf,
    /// No desktop UI (`--headless`).
    pub headless: bool,
}

/// NeuroWatch Cloud before it starts: the frame and keyframe taps it feeds
/// thumbnails and the inventory from.
pub struct Cloud {
    /// Which codec each camera stream turned out to be, for the cloud inventory.
    stream_codecs: Arc<live_publish::StreamCodecs>,
    /// Decoded frames for thumbnails of cameras a desktop view decodes.
    preview_hub: Arc<previews::PreviewFrameHub>,
    /// Each recording ingest's latest keyframe, for thumbnails.
    keyframes: Arc<thumbnails::KeyframeStore>,
}

impl Cloud {
    pub fn new() -> Self {
        Self {
            stream_codecs: Arc::new(live_publish::StreamCodecs::default()),
            preview_hub: Arc::new(previews::PreviewFrameHub::default()),
            keyframes: Arc::new(thumbnails::KeyframeStore::default()),
        }
    }
}

impl Default for Cloud {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::taps::FrameTap for previews::PreviewFrameHub {
    fn wants(&self, camera_id: &str) -> bool {
        previews::PreviewFrameHub::wants(self, camera_id)
    }

    fn submit_sample(&self, camera_id: &str, sample: &gstreamer::Sample) {
        previews::PreviewFrameHub::submit_sample(self, camera_id, sample)
    }
}

impl crate::taps::KeyframeSink for thumbnails::KeyframeStore {
    fn record(&self, camera_id: &str, caps: gstreamer::Caps, buffer: gstreamer::Buffer) {
        thumbnails::KeyframeStore::record(self, camera_id, caps, buffer)
    }

    fn forget(&self, camera_id: &str) {
        thumbnails::KeyframeStore::forget(self, camera_id)
    }
}

impl Cloud {
    /// Before any camera starts: feed thumbnails from desktop views'
    /// decoded frames and recordings' keyframes.
    pub fn prepare(&self, state: &mut AppState) {
        state.set_frame_tap(Arc::clone(&self.preview_hub) as _);
        state.set_keyframe_sink(Arc::clone(&self.keyframes) as _);
    }

    /// Once the local services run, before the IPC server starts.
    pub fn start(self, services: Services) -> RunningCloud {
        start(self, services)
    }
}

/// What a started cloud runs: stopped by [`RunningCloud::shutdown`].
struct Started {
    scheduler: SchedulerHandle,
    /// Cloud Backup's loop and its stop signal.
    backup: (
        tokio::sync::watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    ),
    departing_node: CloudNode,
    publisher: Arc<media_publish::PublisherSupervisor>,
}

/// Shared with a cloud started later (a handed-over key): what runs, and
/// whether the backend is stopping (then nothing more starts).
#[derive(Default)]
struct Parts {
    started: Option<Started>,
    stopping: bool,
}

/// The running cloud: what is stopped when the backend stops.
pub struct RunningCloud {
    parts: Arc<Mutex<Parts>>,
    /// Set while the cloud waits for its key (see [`link::key_handover`]).
    handover: Option<Arc<KeyHandover>>,
    rpc: Option<CloudMethods>,
}

impl RunningCloud {
    /// The `cloud.*` IPC methods; None when the cloud node could not start
    /// (and does not wait for a key).
    pub fn rpc(&self) -> Option<CloudMethods> {
        self.rpc.clone()
    }

    /// The backend is stopping: stop checking in, tell the cloud this
    /// recorder is going offline, end browser sessions.
    pub async fn shutdown(&self) {
        // A key handed over from now on starts nothing.
        if let Some(handover) = &self.handover {
            handover.close();
        }
        let started = self.parts.lock().ok().and_then(|mut parts| {
            parts.stopping = true;
            parts.started.take()
        });
        let Some(Started {
            scheduler,
            backup: (stop, task),
            departing_node,
            publisher,
        }) = started
        else {
            return;
        };
        // First, while the cameras still run: the backup says goodbye, so the
        // portal does not take a clean stop for a stolen recorder.
        let _ = stop.send(true);
        if tokio::time::timeout(std::time::Duration::from_secs(8), task)
            .await
            .is_err()
        {
            tracing::warn!("Cloud Backup did not stop in time");
        }
        scheduler.shutdown().await;
        // After the scheduler has stopped, so no later check-in can undo it.
        let node = &departing_node;
        if node.status().phase == link::LinkPhase::Linked {
            match tokio::time::timeout(std::time::Duration::from_secs(3), node.announce_departure())
                .await
            {
                Ok(Ok(())) => {
                    tracing::info!("Told NeuroWatch Cloud this recorder is going offline")
                }
                Ok(Err(error)) => tracing::warn!(%error, "Cloud departure notice failed"),
                Err(_) => tracing::warn!("Cloud departure notice timed out"),
            }
        }
        node.close_websocket().await;
        publisher.cancel_all().await;
    }
}

/// Opens the cloud node from its folder (tests replace it).
type OpenNode = fn(PathBuf, CloudOptions) -> Result<CloudNode, CloudError>;

fn start(cloud: Cloud, services: Services) -> RunningCloud {
    start_with(
        cloud,
        services,
        CloudNode::open_with_options,
        key_handover::default_proof_dir(),
    )
}

/// [`start`] with the node opener and the key handover's proof folder given.
fn start_with(
    cloud: Cloud,
    services: Services,
    open: OpenNode,
    proof_dir: Option<PathBuf>,
) -> RunningCloud {
    let cloud_dir = services
        .config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("cloud-node");
    let cloud_options = CloudOptions::from_build_and_env();
    match cloud_options.endpoint.as_deref() {
        Some(endpoint) => {
            tracing::info!(cloud_endpoint = %endpoint, "Cloud link endpoint configured")
        }
        None => tracing::info!(
            "Cloud link endpoint not configured; cloud linking is unavailable and local \
             capture, recording and playback are unaffected"
        ),
    }
    if cloud_options.policy.allow_loopback_http {
        tracing::warn!(
            env = EndpointPolicy::DEV_ENV,
            "Cloud development mode: plain-HTTP 127.0.0.1 cloud endpoints are accepted"
        );
    }
    let cloud_policy = cloud_options.policy;
    let error = match open(cloud_dir.clone(), cloud_options.clone()) {
        Ok(node) => {
            let (started, handler) = launch(node, cloud, services, cloud_policy);
            return RunningCloud {
                parts: Arc::new(Mutex::new(Parts {
                    started: Some(started),
                    stopping: false,
                })),
                handover: None,
                rpc: Some(CloudMethods::from(handler)),
            };
        }
        Err(error) => error,
    };
    tracing::error!(error = %error, "Cloud node disabled: protected local state unavailable");
    let parts = Arc::new(Mutex::new(Parts::default()));
    // Only a key this logon cannot use (Windows, started at boot), linked or
    // not: the user's own app may hand the key over once they sign in, so the
    // Cloud tab can link a recorder that started before that. Anything else,
    // an unreadable state included, stays off.
    if !matches!(error, CloudError::KeyUnavailable(_)) || link::saved_link(&cloud_dir).is_none() {
        return RunningCloud {
            parts,
            handover: None,
            rpc: None,
        };
    }
    tracing::info!(
        "NeuroWatch Cloud waits for its key: it connects when this user signs in and \
         NeuroWatch runs in their session"
    );
    let slot: Arc<std::sync::OnceLock<Arc<cloud_handler::CloudHandler>>> = Arc::default();
    let deferred = Mutex::new(Some((cloud, services)));
    let launcher: key_handover::Launch = {
        let (parts, slot, dir) = (Arc::clone(&parts), Arc::clone(&slot), cloud_dir.clone());
        Box::new(move |key| {
            // Held while the cloud starts (no await in here): a shutdown
            // either comes first (nothing starts) or stops what started.
            let mut parts = parts
                .lock()
                .map_err(|_| "cloud state lock poisoned".to_owned())?;
            if parts.stopping {
                return Err("the recorder is stopping".to_owned());
            }
            let node = match key {
                Some(key) => CloudNode::open_with_key(dir.clone(), cloud_options.clone(), key),
                None => open(dir.clone(), cloud_options.clone()),
            }
            .map_err(|error| error.to_string())?;
            let (cloud, services) = deferred
                .lock()
                .ok()
                .and_then(|mut deferred| deferred.take())
                .ok_or_else(|| "NeuroWatch Cloud has started already".to_owned())?;
            let (started, handler) = launch(node, cloud, services, cloud_policy);
            parts.started = Some(started);
            let _ = slot.set(handler);
            Ok(())
        })
    };
    let handover = Arc::new(KeyHandover::new(cloud_dir, proof_dir, launcher));
    RunningCloud {
        parts,
        handover: Some(Arc::clone(&handover)),
        rpc: Some(CloudMethods::waiting(slot, handover)),
    }
}

/// Starts everything that runs on an open cloud node.
fn launch(
    node: CloudNode,
    cloud: Cloud,
    services: Services,
    cloud_policy: EndpointPolicy,
) -> (Started, Arc<cloud_handler::CloudHandler>) {
    let Cloud {
        stream_codecs,
        preview_hub,
        keyframes,
    } = cloud;
    let Services {
        state,
        viewer_manager,
        stats: aggregator,
        discovery,
        exports: export_service,
        audit,
        db,
        overlays,
        backup: backup_status,
        config_path: _,
        headless,
    } = services;

    // The approved browsers and phones, kept in the recorder database; the
    // list is loaded (or removed after an unlink) before anything runs.
    if let Err(error) = node.attach_devices(db, Some(Arc::clone(&audit))) {
        tracing::error!(%error, "The approved device list is not available");
    }

    // Browser live view and playback, published to the cloud's SFU when a
    // linked portal asks. The node needs no media settings: each directive
    // names the SFU and carries a short-lived token the cloud minted for it.
    // Browser playback plays local recordings through the same engine as the
    // desktop playback view, publishing instead of rendering to SHM. Browser
    // live view forwards each camera's own compressed stream, without decoding.
    let media_policy = if cloud_policy.allow_loopback_http {
        nw_cloud_protocol::media_session::EndpointPolicy::DEVELOPMENT_LOOPBACK
    } else {
        nw_cloud_protocol::media_session::EndpointPolicy::PUBLIC
    };
    // What paired browsers and phones allowed the cloud to start.
    let permits = Arc::new(permits::Permits::default());
    let publisher = {
        let opener = playback_publish::RecordedPlaybackOpener::new(
            playback::handler::PlaybackHandler::new(Arc::clone(&state)),
        );
        let live_sources = live_publish::CameraLiveSourceOpener::new(
            Arc::clone(&state),
            Arc::clone(&stream_codecs),
        );
        let combined_streams = smart_publish::CombinedStreams::new(Arc::clone(&state));
        Arc::new(
            media_publish::PublisherSupervisor::new(media_policy)
                .with_clock(node.clock())
                .with_playback(Arc::new(opener))
                .with_live_sources(Arc::new(live_sources))
                .with_smart(Arc::new(combined_streams))
                .with_overlays(overlays)
                .with_permits(Arc::clone(&permits))
                .with_talk(Arc::new(CameraSpeaker {
                    state: Arc::clone(&state),
                    permits: Some(Arc::clone(&permits)),
                })),
        )
    };

    // Only the allowlisted inventory (id, name, status, recording, which
    // streams a browser can be sent, and each stream's size and rates) leaves
    // the node.
    let inventory_state = Arc::clone(&state);
    let inventory_codecs = Arc::clone(&stream_codecs);
    let inventory: link::InventorySource = Arc::new(move || {
        let state = Arc::clone(&inventory_state);
        let codecs = Arc::clone(&inventory_codecs);
        Box::pin(async move {
            let st = state.read().await;
            // Held cameras (over the free edition's limit) are reported too,
            // marked `held`, after the running ones: the portal neither
            // tickets nor charges them.
            let held = &st.config.cameras_over_limit;
            let all: Vec<_> = st.config.cameras.iter().chain(held).cloned().collect();
            let runs =
                |camera: &nw_core::camera::CameraConfig| !held.iter().any(|h| h.id == camera.id);
            let mut cameras = link::camera_inventory_with_live(
                &all,
                // "Recording" only for a camera whose video reaches its file.
                &st.reported_states(),
                |camera| {
                    runs(camera).then(|| {
                        codecs
                            .live_streams_now(&st.streams, camera, st.camera_main_codec(&camera.id))
                            .into_iter()
                            .map(|(representation, codec)| {
                                (representation.code(), codec.map(|c| c.code()))
                            })
                            .collect()
                    })
                },
                |camera| {
                    runs(camera).then(|| {
                        st.streams
                            .video_formats(camera)
                            .into_iter()
                            .map(|(stream, format)| (stream, link::StreamVideo::from(format)))
                            .collect()
                    })
                },
                |camera| st.identities.get(&camera.id),
            );
            // What a rule can name on each camera (its own event kinds, the
            // plugins that raise events on it): ids and names only.
            let reported = link::reported_camera_ids(&all);
            link::report_event_sources(
                &mut cameras,
                crate::event_sources::cameras(&st)
                    .into_iter()
                    .filter_map(|(local, sources)| Some((reported.get(&local)?.clone(), sources)))
                    .collect(),
            );
            if !held.is_empty() {
                let held_ids = held
                    .iter()
                    .filter_map(|camera| reported.get(&camera.id).cloned())
                    .collect();
                link::mark_held(&mut cameras, &held_ids);
            }
            // Which encoder a transcode of an H.265 stream would use (the
            // registry is only looked at: nothing is opened).
            link::report_transcode(
                &mut cameras,
                crate::streams::transcode::available_encoder_label(),
            );
            cameras
        })
    });
    // Only *when* each camera has recordings leaves the node, for the
    // portal's playback timeline: never paths, files or contents.
    let coverage_handler = Arc::new(playback::handler::PlaybackHandler::new(Arc::clone(&state)));
    let coverage: link::CoverageSource = Arc::new(move || {
        let handler = Arc::clone(&coverage_handler);
        Box::pin(async move {
            const WINDOW_MS: i64 = 31 * 24 * 60 * 60 * 1000;
            let since = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
                - WINDOW_MS;
            link::camera_coverage(
                handler
                    .coverage_report(since, link::MAX_COVERAGE_RANGES)
                    .await,
            )
        })
    });
    let mut scheduler = CloudScheduler::new(
        node.shared(),
        std::time::Duration::from_secs(60),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    )
    .with_inventory(inventory)
    .with_coverage(coverage);
    let preview_state = Arc::clone(&state);
    // Thumbnails never start a decoder that keeps running: a camera a
    // desktop view is already decoding gives its current frame; any other
    // its recording's latest keyframe, its own JPEG snapshot (ONVIF), or
    // one keyframe from its stream (see `thumbnails`).
    let snapshots = Arc::new(thumbnails::Thumbnails::new(Arc::clone(&keyframes)));
    let preview_source: link::PreviewSource = Arc::new(move |camera_ids| {
        let hub = Arc::clone(&preview_hub);
        let state = Arc::clone(&preview_state);
        let snapshots = Arc::clone(&snapshots);
        Box::pin(async move {
            let (states, decoding, cameras, streams) = {
                let st = state.read().await;
                (
                    st.supervisor_states(),
                    st.viewed_cameras(),
                    st.config.cameras.clone(),
                    (*st.streams).clone(),
                )
            };
            let mut jobs = tokio::task::JoinSet::new();
            for camera_id in previews::streaming_only(camera_ids, &states) {
                let hub = Arc::clone(&hub);
                let snapshots = Arc::clone(&snapshots);
                let camera = cameras
                    .iter()
                    .find(|camera| camera.id == camera_id)
                    .cloned();
                let decoded = decoding.contains(&camera_id);
                let streams = streams.clone();
                jobs.spawn(async move {
                    let jpeg_b64 = if decoded {
                        hub.capture(&camera_id, std::time::Duration::from_secs(4))
                            .await
                    } else {
                        match camera {
                            Some(camera) => snapshots.fetch(&camera, &streams).await,
                            None => None,
                        }
                    };
                    jpeg_b64.map(|jpeg_b64| link::ThumbnailImage {
                        camera_id,
                        jpeg_b64,
                    })
                });
            }
            let mut images = Vec::new();
            while let Some(result) = jobs.join_next().await {
                if let Ok(Some(image)) = result {
                    images.push(image);
                }
            }
            images
        })
    });
    scheduler = scheduler.with_preview(preview_source);
    // Live diagnostics for a watching portal page: the same figures as the
    // desktop Performance page, plus disk space. Desktop and headless alike.
    let diagnostics_state = Arc::clone(&state);
    let diagnostics_aggregator = Arc::clone(&aggregator);
    let diagnostics: link::DiagnosticsSource = Arc::new(move || {
        let state = Arc::clone(&diagnostics_state);
        let aggregator = Arc::clone(&diagnostics_aggregator);
        Box::pin(async move {
            let (hwaccel, reported_ids, storage_path, stream_connections, cleanup) = {
                let st = state.read().await;
                let pool = st.pool_roots();
                // How full each recording drive is kept (cleanup deletes the
                // oldest above it), and whether cleanup is stuck on one.
                let cleanup = (
                    st.config.recording.disk_threshold_percent,
                    pool.iter().any(|root| st.cleanup_stuck.contains(root)),
                );
                let mut streams = st.streams.diagnostics(&st.config.cameras);
                // Plugin names, paths and decoders per stream, as the desktop shows them.
                crate::streams::diagnostics::with_plugins(
                    &mut streams,
                    &st.plugins
                        .stream_consumers(&st.config.plugins, &st.config.cameras),
                );
                crate::streams::diagnostics::with_combined(&mut streams, &st.restream.uses());
                (
                    st.hwaccel,
                    link::reported_camera_ids(&st.config.cameras),
                    app_state::expand_user_path(&st.config.recording.storage_path),
                    streams,
                    cleanup,
                )
            };
            let (system, drives) = tokio::task::spawn_blocking(move || {
                (
                    link::SystemInfo::collect(),
                    storage_drives::list(true, &storage_path).unwrap_or_default(),
                )
            })
            .await
            .unwrap_or_default();
            let mut snapshot = link::diagnostics_snapshot(
                aggregator.snapshot(),
                ipc::handler::acceleration_json(hwaccel),
                &reported_ids,
                system,
                &drives,
            );
            link::with_cleanup(&mut snapshot, cleanup.0, cleanup.1);
            let streams = stream_connections
                .into_iter()
                .filter_map(|mut row| {
                    row.camera_id = reported_ids.get(&row.camera_id)?.clone();
                    Some(row)
                })
                .collect();
            crate::streams::diagnostics::attach(
                &mut snapshot,
                streams,
                link::MAX_DIAGNOSTICS_BYTES,
            );
            snapshot
        })
    });
    scheduler = scheduler.with_diagnostics(diagnostics);
    // Clips the web portal asks for: cut here from the recordings (the
    // video copied), uploaded to the presigned URL the portal gives.
    let export_lookup = Arc::new(playback::handler::PlaybackHandler::new(Arc::clone(&state)));
    let segments: link::SegmentLookup = Arc::new(move |camera_id, start_ms, end_ms| {
        let handler = Arc::clone(&export_lookup);
        Box::pin(async move { handler.segments_between(&camera_id, start_ms, end_ms).await })
    });
    // A camera with a watermark gets it on portal exports too, naming the
    // web portal as who exported (it does not say which of its users).
    let watermark_state = Arc::clone(&state);
    let watermark: link::WatermarkLookup = Arc::new(move |camera_id| {
        let state = Arc::clone(&watermark_state);
        Box::pin(async move {
            let st = state.read().await;
            crate::export::watermark::for_camera(
                &st.config,
                &camera_id,
                crate::export::watermark::PORTAL_USER,
                crate::events::now_ms(),
                crate::export::watermark::Made::Export,
            )
        })
    });
    scheduler = scheduler.with_exports(link::ExportSource {
        service: Arc::clone(&export_service),
        segments,
        audit: Some(audit),
        watermark,
        permits: Some(Arc::clone(&permits)),
    });
    {
        let publisher = Arc::clone(&publisher);
        let linked = node.shared();
        let sink: link::DirectiveSink = Arc::new(move |batch| {
            let publisher = Arc::clone(&publisher);
            // Directives arrive over this node's authenticated channel, so
            // their grants must name the node it is linked as right now.
            let linked_node_id = linked.status().node_id;
            Box::pin(async move {
                let active_session_ids = batch.active_session_ids;
                for directive in batch.directives {
                    if let Err(error) = publisher.start(directive, linked_node_id.as_deref()) {
                        tracing::warn!(error = %error, "Publish directive refused");
                    }
                }
                publisher.reconcile(&active_session_ids).await;
            })
        });
        scheduler = scheduler.with_directives(sink);
    }
    // The portal's settings, events and PTZ, desktop or headless alike; also
    // what runs a local assistant's `mcp.call`.
    let remote = {
        let remote = Arc::new(
            remote_config::RemoteConfig::new(
                ipc::handler::RpcHandler::new(
                    Arc::clone(&state),
                    Arc::clone(&viewer_manager),
                    Arc::clone(&aggregator),
                )
                .with_discovery(Arc::clone(&discovery)),
                Arc::clone(&state),
            )
            .with_served_cameras(node.served_cameras())
            .with_permits(permits),
        );
        let portal = Arc::clone(&remote);
        let handler: link::RemoteConfigHandler = Arc::new(move |method, params, actor| {
            let remote = Arc::clone(&portal);
            Box::pin(async move { remote.execute_from_portal(&method, &params, &actor).await })
        });
        // Device-list changes made in the portal while this recorder was
        // offline: the list decides who may make these requests.
        scheduler = scheduler.with_remote_config(handler).with_device_ops();
        tracing::info!(headless, "Portal settings and event channel enabled");
        remote
    };
    let scheduler_handle = scheduler.spawn();

    // Cloud Backup: the cameras the portal says have a plan, copied live.
    let (backup_stop, backup_stopped) = tokio::sync::watch::channel(false);
    // Hosted plugin services follow the portal, and stop with the backup.
    tokio::spawn(services::run_loop(
        node.shared(),
        Arc::clone(&state),
        backup_stopped.clone(),
    ));
    // Email alerts: the events an email rule asks for, as kind, camera and time.
    tokio::spawn(event_notices::run_loop(
        node.shared(),
        Arc::clone(&state),
        backup_stopped.clone(),
    ));
    tokio::spawn(hosted_health::run_loop(
        node.shared(),
        Arc::clone(&state),
        backup_stopped.clone(),
    ));
    // The combined streams, for the portal's own list of them.
    tokio::spawn(smart_streams::run_loop(
        node.shared(),
        Arc::clone(&state),
        backup_stopped.clone(),
    ));
    let backup_task = tokio::spawn(backup::run_loop(
        node.shared(),
        backup::BackupSource {
            state: Arc::clone(&state),
            outage_dir: backup::default_outage_dir(),
            status: Arc::clone(&backup_status),
        },
        backup_stopped,
    ));

    let departing_node = node.shared();
    let cloud_handler = cloud_handler::CloudHandler::new(node)
        .with_publisher(Arc::clone(&publisher))
        .with_backup_status(backup_status)
        .with_assistant(remote);
    (
        Started {
            scheduler: scheduler_handle,
            backup: (backup_stop, backup_task),
            departing_node,
            publisher,
        },
        Arc::new(cloud_handler),
    )
}

/// Live viewers talking through a camera's speaker: the recorder's talk
/// service with the viewer's decoded voice as its sound.
struct CameraSpeaker {
    state: Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
    /// `None` (tests) asks for no permission.
    permits: Option<Arc<permits::Permits>>,
}

/// A talk client id for a viewer: `web-` and their LiveKit identity, bounded.
fn speaker_client(speaker: &str) -> String {
    let id: String = speaker
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(56)
        .collect();
    format!("web-{id}")
}

impl media_publish::TalkSink for CameraSpeaker {
    fn start(
        &self,
        camera_id: String,
        speaker: String,
    ) -> media_publish::BoxFuture<'static, Result<std::sync::mpsc::Sender<Vec<i16>>, String>> {
        let state = Arc::clone(&self.state);
        let permits = self.permits.clone();
        Box::pin(async move {
            if let Some(permits) = permits {
                if !permits.wait_for_talk(&camera_id, &speaker).await {
                    return Err(permits::NOT_ALLOWED_BY_DEVICE.into());
                }
            }
            let (camera, talk) = {
                let st = state.read().await;
                let camera = st
                    .config
                    .cameras
                    .iter()
                    .find(|c| c.id == camera_id)
                    .cloned()
                    .ok_or("camera not found")?;
                (camera, Arc::clone(&st.talk))
            };
            let (samples, receiver) = std::sync::mpsc::channel();
            talk.start(
                &camera,
                &speaker_client(&speaker),
                crate::talk::TalkSource::Samples(receiver),
            )
            .await?;
            Ok(samples)
        })
    }

    fn renew(&self, speaker: &str) {
        let (state, client) = (Arc::clone(&self.state), speaker_client(speaker));
        tokio::spawn(async move {
            let _ = state.read().await.talk.renew(&client);
        });
    }

    fn stop(&self, speaker: &str) {
        let (state, client) = (Arc::clone(&self.state), speaker_client(speaker));
        tokio::spawn(async move { state.read().await.talk.stop(&client) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::test_support::{StaticCameras, StaticGpu, StaticIpc, StaticSystem};
    use nw_core::stats::{GpuStatus, IpcMetrics, ProcessMetrics};

    /// The runtime's three calls with nothing linked: the taps are installed,
    /// the cloud starts (its node in the config's folder, its loops idle: an
    /// unlinked node makes no request), answers `cloud.status`, and stops.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unlinked_cloud_starts_answers_and_stops() {
        let dir = std::env::temp_dir().join(format!("nw-cloud-start-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.json");
        let mut app = AppState::with_database(
            crate::config::AppConfig::default(),
            config_path.clone(),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        );
        let cloud = Cloud::new();
        cloud.prepare(&mut app);
        let (exports, audit, db, overlays, backup) = (
            Arc::clone(&app.exports),
            Arc::clone(&app.audit),
            Arc::clone(&app.db),
            Arc::clone(&app.plugins.overlays),
            Arc::clone(&app.backup),
        );
        let state = Arc::new(RwLock::new(app));
        let stats = Arc::new(PerformanceAggregator::new(
            Arc::new(StaticSystem(ProcessMetrics {
                cpu_percent: 0.0,
                rss_bytes: 0,
                memory_percent: 0.0,
                system_cpu_percent: None,
                system_memory_percent: None,
                network: None,
                siblings: vec![],
            })),
            Arc::new(StaticGpu(GpuStatus::unavailable("test"))),
            Arc::new(StaticIpc(IpcMetrics::default())),
            Arc::new(StaticCameras(std::sync::Mutex::new(vec![]))),
        ));
        let running = cloud.start(Services {
            state: Arc::clone(&state),
            viewer_manager: Arc::new(ViewerManager::new(
                crate::pipeline::hwaccel::HwAccelKind::Software,
                crate::viewer::capabilities::ViewerCapabilities::unavailable("test"),
            )),
            stats,
            discovery: Arc::new(DiscoveryService::new()),
            exports,
            audit,
            db,
            overlays,
            backup,
            config_path,
            headless: true,
        });
        let rpc = running.rpc().expect("the cloud node opened");
        let status = rpc
            .dispatch("cloud.status", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(status["phase"], "unlinked", "{status}");
        assert!(
            dir.join("cloud-node").is_dir(),
            "the node lives beside the config"
        );
        tokio::time::timeout(std::time::Duration::from_secs(20), running.shutdown())
            .await
            .expect("shutdown finishes");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_taps_forward_to_the_cloud_hubs() {
        use crate::taps::{FrameTap, KeyframeSink};
        gstreamer::init().unwrap();
        let cloud = Cloud::default();
        assert!(!FrameTap::wants(&*cloud.preview_hub, "cam"));
        // No thumbnail request waits: the sample is dropped quietly.
        let sample = gstreamer::Sample::builder().build();
        FrameTap::submit_sample(&*cloud.preview_hub, "cam", &sample);

        let caps = gstreamer::Caps::builder("video/x-h264").build();
        KeyframeSink::record(
            &*cloud.keyframes,
            "cam",
            caps,
            gstreamer::Buffer::from_slice(vec![1u8, 2, 3]),
        );
        assert!(cloud.keyframes.latest("cam").is_some());
        KeyframeSink::forget(&*cloud.keyframes, "cam");
        assert!(cloud.keyframes.latest("cam").is_none());
    }

    #[test]
    fn a_speaker_client_id_is_bounded_and_plain() {
        assert_eq!(speaker_client("user-1"), "web-user-1");
        assert_eq!(speaker_client("a b/c:d_e!"), "web-abcde");
        let long = "x".repeat(200);
        assert_eq!(speaker_client(&long).len(), "web-".len() + 56);
    }

    fn bare_state() -> Arc<RwLock<AppState>> {
        Arc::new(RwLock::new(AppState::with_database(
            crate::config::AppConfig::default(),
            std::env::temp_dir().join("nw-cloud-speaker-config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )))
    }

    /// A config folder for the cloud tests below and what `start_with` takes.
    fn cloud_services(dir: &std::path::Path) -> (Cloud, Services) {
        let config_path = dir.join("config.json");
        let mut app = AppState::with_database(
            crate::config::AppConfig::default(),
            config_path.clone(),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        );
        let cloud = Cloud::new();
        cloud.prepare(&mut app);
        let (exports, audit, db, overlays, backup) = (
            Arc::clone(&app.exports),
            Arc::clone(&app.audit),
            Arc::clone(&app.db),
            Arc::clone(&app.plugins.overlays),
            Arc::clone(&app.backup),
        );
        let stats = Arc::new(PerformanceAggregator::new(
            Arc::new(StaticSystem(ProcessMetrics {
                cpu_percent: 0.0,
                rss_bytes: 0,
                memory_percent: 0.0,
                system_cpu_percent: None,
                system_memory_percent: None,
                network: None,
                siblings: vec![],
            })),
            Arc::new(StaticGpu(GpuStatus::unavailable("test"))),
            Arc::new(StaticIpc(IpcMetrics::default())),
            Arc::new(StaticCameras(std::sync::Mutex::new(vec![]))),
        ));
        let services = Services {
            state: Arc::new(RwLock::new(app)),
            viewer_manager: Arc::new(ViewerManager::new(
                crate::pipeline::hwaccel::HwAccelKind::Software,
                crate::viewer::capabilities::ViewerCapabilities::unavailable("test"),
            )),
            stats,
            discovery: Arc::new(DiscoveryService::new()),
            exports,
            audit,
            db,
            overlays,
            backup,
            config_path,
            headless: true,
        };
        (cloud, services)
    }

    const LINKED_NODE: &str = "0b5e7d1c-2222-4333-8444-955566667777";
    const SEED: [u8; 32] = [5u8; 32];

    fn private(path: &std::path::Path, bytes: &[u8], mode: u32) {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        let _ = mode;
        options.open(path).unwrap().write_all(bytes).unwrap();
    }

    /// A folder whose cloud node was linked earlier: its key file (as Unix
    /// stores it) and a `linked` state, against a cloud that never answers.
    fn linked_folder(phase: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("nw-cloud-wait-{}", uuid::Uuid::new_v4()));
        let cloud_dir = dir.join("cloud-node");
        let proof_dir = dir.join("local");
        for folder in [&cloud_dir, &proof_dir] {
            std::fs::create_dir_all(folder).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        private(&cloud_dir.join("node.key"), &SEED, 0o600);
        // Its public half, as a recorder that opened the key file saved it.
        private(
            &cloud_dir.join(link::identity::FILE),
            saved_public_key(&SEED).as_bytes(),
            0o600,
        );
        let state = serde_json::json!({
            "status": {
                "phase": phase,
                "endpoint": "https://cloud.invalid",
                "tenant_id": "tenant",
                "node_id": LINKED_NODE,
                "auth_epoch": 1,
                "last_check_in": null,
            },
            "pending": null,
        });
        private(
            &cloud_dir.join("cloud-state.json"),
            state.to_string().as_bytes(),
            0o600,
        );
        (dir, proof_dir)
    }

    /// What `open_with_options` returns on Windows when DPAPI cannot decrypt
    /// the key (a recorder started at boot): simulated here.
    fn key_unavailable(_: PathBuf, _: CloudOptions) -> Result<CloudNode, CloudError> {
        Err(CloudError::KeyUnavailable("simulated".into()))
    }

    fn store_error(_: PathBuf, _: CloudOptions) -> Result<CloudNode, CloudError> {
        Err(CloudError::Store("simulated".into()))
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// `node.pub` as the recorder writes it for the key `seed`.
    fn saved_public_key(seed: &[u8; 32]) -> String {
        use base64::Engine as _;
        let public = ed25519_dalek::SigningKey::from_bytes(seed).verifying_key();
        format!(
            "{}\n",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public.as_bytes())
        )
    }

    /// The app's side of the handover (`neurowatch.cloud.key_handover`), as
    /// an app that does not save the public key.
    async fn hand_over(
        rpc: &CloudMethods,
        proof_dir: &std::path::Path,
        cloud_dir: &std::path::Path,
        id: &str,
    ) -> Result<serde_json::Value, nw_core::ipc::RpcError> {
        hand_over_with(rpc, proof_dir, cloud_dir, id, false).await
    }

    /// The app's side; with `saves`, as this version's app: where no
    /// `node.pub` exists it says so at `prove` and, once the proof is
    /// verified, creates it from the key it decrypted.
    async fn hand_over_with(
        rpc: &CloudMethods,
        proof_dir: &std::path::Path,
        cloud_dir: &std::path::Path,
        id: &str,
        saves: bool,
    ) -> Result<serde_json::Value, nw_core::ipc::RpcError> {
        let public_file = cloud_dir.join(link::identity::FILE);
        let saves = saves && !public_file.exists();
        // The link's node id as the app reads it: empty without a link.
        let node_id = link::saved_link(cloud_dir).unwrap();
        let nonce = [3u8; 32];
        private(
            &proof_dir.join(format!("{}{id}", key_handover::FILE_PREFIX)),
            hex(&nonce).as_bytes(),
            0o600,
        );
        let mut prove = serde_json::json!({"step": "prove", "id": id});
        if saves {
            prove["saves_public_key"] = serde_json::json!(true);
        }
        let proved = rpc.dispatch(key_handover::METHOD, &prove).await?;
        if proved["needed"] != true {
            return Ok(proved);
        }
        assert_eq!(
            proved["proof"].as_str(),
            key_handover::recorder_proof(&nonce, id).as_deref()
        );
        if saves {
            private(&public_file, saved_public_key(&SEED).as_bytes(), 0o600);
        }
        use sha2::Digest as _;
        let digest = hex(&sha2::Sha256::digest(
            std::fs::read(cloud_dir.join("node.key")).unwrap(),
        ));
        let seed = hex(&SEED);
        let proof = key_handover::client_proof(&nonce, id, &node_id, &digest, &seed).unwrap();
        rpc.dispatch(
            key_handover::METHOD,
            &serde_json::json!({
                "step": "key",
                "id": id,
                "node_id": node_id,
                "key_file_sha256": digest,
                "seed": seed,
                "proof": proof,
            }),
        )
        .await
    }

    /// Windows, started at boot: the key cannot be decrypted but a link is
    /// saved, so the cloud waits (other `cloud.*` methods answer as when the
    /// cloud is off); the app's handover starts it without a restart, with
    /// the key in memory only.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_linked_cloud_without_its_key_waits_and_starts_on_a_handover() {
        let (dir, proof_dir) = linked_folder("linked");
        let cloud_dir = dir.join("cloud-node");
        let key_file = std::fs::read(cloud_dir.join("node.key")).unwrap();
        let (cloud, services) = cloud_services(&dir);
        let running = start_with(cloud, services, key_unavailable, Some(proof_dir.clone()));
        let rpc = running
            .rpc()
            .expect("a cloud waiting for its key serves the handover");

        let off = rpc
            .dispatch("cloud.status", &serde_json::json!({}))
            .await
            .unwrap_err();
        assert_eq!(off.code, nw_core::ipc::RpcError::method_not_found().code);
        let query = serde_json::json!({"step": "query"});
        assert_eq!(
            rpc.dispatch(key_handover::METHOD, &query).await.unwrap(),
            serde_json::json!({"needed": true})
        );

        let accepted = hand_over(
            &rpc,
            &proof_dir,
            &cloud_dir,
            "00000000000000000000000000000001",
        )
        .await
        .unwrap();
        assert_eq!(accepted, serde_json::json!({"accepted": true}));
        let status = rpc
            .dispatch("cloud.status", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(status["phase"], "linked", "{status}");
        assert_eq!(status["node_id"], LINKED_NODE);
        assert_eq!(
            rpc.dispatch(key_handover::METHOD, &query).await.unwrap(),
            serde_json::json!({"needed": false})
        );
        // A second handover is ignored; the key file was never rewritten.
        let again = hand_over(
            &rpc,
            &proof_dir,
            &cloud_dir,
            "00000000000000000000000000000002",
        )
        .await
        .unwrap();
        assert_eq!(again, serde_json::json!({"needed": false}));
        assert_eq!(std::fs::read(cloud_dir.join("node.key")).unwrap(), key_file);
        assert_eq!(
            std::fs::read_to_string(cloud_dir.join(link::identity::FILE)).unwrap(),
            saved_public_key(&SEED)
        );

        tokio::time::timeout(std::time::Duration::from_secs(20), running.shutdown())
            .await
            .expect("shutdown stops the late-started cloud");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A key file only ever opened by an older version: no public key was
    /// saved, so the recorder cannot check a handed-over key and takes none;
    /// the cloud goes on waiting (it starts once the recorder has opened its
    /// key file itself), and the app is refused before it decrypts anything.
    /// Record from boot with a key file from an older version: the recorder
    /// never opens its key file itself, so this version's app saves the
    /// public key from the key it decrypted, and the handover goes through.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_app_that_saves_the_public_key_starts_a_cloud_that_had_none() {
        let (dir, proof_dir) = linked_folder("linked");
        let cloud_dir = dir.join("cloud-node");
        let public_file = cloud_dir.join(link::identity::FILE);
        std::fs::remove_file(&public_file).unwrap();
        let (cloud, services) = cloud_services(&dir);
        let running = start_with(cloud, services, key_unavailable, Some(proof_dir.clone()));
        let rpc = running.rpc().expect("it waits for its key");
        let accepted = hand_over_with(
            &rpc,
            &proof_dir,
            &cloud_dir,
            "00000000000000000000000000000007",
            true,
        )
        .await
        .unwrap();
        assert_eq!(accepted, serde_json::json!({"accepted": true}));
        assert_eq!(
            std::fs::read_to_string(&public_file).unwrap(),
            saved_public_key(&SEED)
        );
        let status = rpc
            .dispatch("cloud.status", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(status["phase"], "linked", "{status}");
        tokio::time::timeout(std::time::Duration::from_secs(20), running.shutdown())
            .await
            .expect("shutdown stops the late-started cloud");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_saved_public_key_the_cloud_takes_no_key_and_goes_on_waiting() {
        let (dir, proof_dir) = linked_folder("linked");
        let cloud_dir = dir.join("cloud-node");
        std::fs::remove_file(cloud_dir.join(link::identity::FILE)).unwrap();
        let (cloud, services) = cloud_services(&dir);
        let running = start_with(cloud, services, key_unavailable, Some(proof_dir.clone()));
        let rpc = running.rpc().expect("it waits for its key");
        let refused = hand_over(
            &rpc,
            &proof_dir,
            &cloud_dir,
            "00000000000000000000000000000006",
        )
        .await
        .unwrap_err();
        assert!(refused.message.contains("cannot check"), "{refused:?}");
        assert!(rpc
            .dispatch("cloud.status", &serde_json::json!({}))
            .await
            .is_err());
        assert_eq!(
            rpc.dispatch(key_handover::METHOD, &serde_json::json!({"step": "query"}))
                .await
                .unwrap(),
            serde_json::json!({"needed": true})
        );
        assert!(!cloud_dir.join(link::identity::FILE).exists());
        running.shutdown().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Windows, started at boot, never linked: the app's handover gives the
    /// Cloud tab a cloud to link from, without restarting the recorder.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cloud_that_was_never_linked_waits_for_its_key_too() {
        let (dir, proof_dir) = linked_folder("unlinked");
        let cloud_dir = dir.join("cloud-node");
        let (cloud, services) = cloud_services(&dir);
        let running = start_with(cloud, services, key_unavailable, Some(proof_dir.clone()));
        let rpc = running.rpc().expect("it waits for its key");
        let accepted = hand_over(
            &rpc,
            &proof_dir,
            &cloud_dir,
            "00000000000000000000000000000005",
        )
        .await
        .unwrap();
        assert_eq!(accepted, serde_json::json!({"accepted": true}));
        let status = rpc
            .dispatch("cloud.status", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(status["phase"], "unlinked", "{status}");
        tokio::time::timeout(std::time::Duration::from_secs(20), running.shutdown())
            .await
            .expect("shutdown stops the late-started cloud");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Installed and restarted before NeuroWatch was ever opened: the boot
    /// recorder could not even make a key. It makes one when the app asks.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_key_that_could_not_be_made_at_boot_is_made_after_the_sign_in() {
        static SIGNED_IN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn open(dir: PathBuf, options: CloudOptions) -> Result<CloudNode, CloudError> {
            if SIGNED_IN.load(std::sync::atomic::Ordering::SeqCst) {
                CloudNode::open_with_options(dir, options)
            } else {
                key_unavailable(dir, options)
            }
        }
        let (dir, proof_dir) = linked_folder("unlinked");
        let cloud_dir = dir.join("cloud-node");
        for file in ["node.key", "cloud-state.json", link::identity::FILE] {
            std::fs::remove_file(cloud_dir.join(file)).unwrap();
        }
        let (cloud, services) = cloud_services(&dir);
        let running = start_with(cloud, services, open, Some(proof_dir));
        let rpc = running.rpc().expect("it waits for the sign-in");
        let query = serde_json::json!({"step": "query"});
        assert_eq!(
            rpc.dispatch(key_handover::METHOD, &query).await.unwrap(),
            serde_json::json!({"needed": true})
        );
        assert!(!cloud_dir.join("node.key").exists());
        SIGNED_IN.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            rpc.dispatch(key_handover::METHOD, &query).await.unwrap(),
            serde_json::json!({"needed": false})
        );
        assert!(cloud_dir.join("node.key").is_file());
        // The key made after the sign-in has its public half saved with it.
        let made = link::ProtectedKeyStore::open(cloud_dir.join("node.key"))
            .and_then(|store| store.load_or_generate())
            .unwrap();
        assert_eq!(
            link::identity::read(&cloud_dir).unwrap(),
            Some(made.verifying_key())
        );
        let status = rpc
            .dispatch("cloud.status", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(status["phase"], "unlinked", "{status}");
        tokio::time::timeout(std::time::Duration::from_secs(20), running.shutdown())
            .await
            .expect("shutdown stops the late-started cloud");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Any other reason the node could not open, or a state that cannot be
    /// read: the cloud stays off exactly as before.
    #[tokio::test(flavor = "multi_thread")]
    async fn for_other_errors_or_an_unreadable_state_the_cloud_stays_off() {
        for (state, open) in [
            (None, store_error as OpenNode),
            (Some("not json"), key_unavailable as OpenNode),
        ] {
            let (dir, proof_dir) = linked_folder("linked");
            if let Some(state) = state {
                private(
                    &dir.join("cloud-node").join("cloud-state.json"),
                    state.as_bytes(),
                    0o600,
                );
            }
            let (cloud, services) = cloud_services(&dir);
            let running = start_with(cloud, services, open, Some(proof_dir));
            assert!(running.rpc().is_none(), "{state:?}");
            running.shutdown().await;
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_handover_after_shutdown_starts_nothing() {
        let (dir, proof_dir) = linked_folder("linked");
        let cloud_dir = dir.join("cloud-node");
        let (cloud, services) = cloud_services(&dir);
        let running = start_with(cloud, services, key_unavailable, Some(proof_dir.clone()));
        let rpc = running.rpc().unwrap();
        running.shutdown().await;
        let late = hand_over(
            &rpc,
            &proof_dir,
            &cloud_dir,
            "00000000000000000000000000000003",
        )
        .await
        .unwrap();
        assert_eq!(late, serde_json::json!({"needed": false}));
        assert!(rpc
            .dispatch("cloud.status", &serde_json::json!({}))
            .await
            .is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A cloud that opened with its own key never needs a handover.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cloud_with_its_key_ignores_the_handover() {
        let (dir, proof_dir) = linked_folder("unlinked");
        let cloud_dir = dir.join("cloud-node");
        let (cloud, services) = cloud_services(&dir);
        let running = start_with(
            cloud,
            services,
            CloudNode::open_with_options,
            Some(proof_dir.clone()),
        );
        let rpc = running.rpc().unwrap();
        for step in ["query", "prove", "key"] {
            assert_eq!(
                rpc.dispatch(key_handover::METHOD, &serde_json::json!({"step": step}))
                    .await
                    .unwrap(),
                serde_json::json!({"needed": false})
            );
        }
        let ignored = hand_over(
            &rpc,
            &proof_dir,
            &cloud_dir,
            "00000000000000000000000000000004",
        )
        .await
        .unwrap();
        assert_eq!(ignored, serde_json::json!({"needed": false}));
        // The app's nonce file was not read.
        assert!(proof_dir
            .join(format!(
                "{}00000000000000000000000000000004",
                key_handover::FILE_PREFIX
            ))
            .exists());
        tokio::time::timeout(std::time::Duration::from_secs(20), running.shutdown())
            .await
            .expect("shutdown finishes");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_speaker_for_an_unknown_camera_is_refused() {
        use media_publish::TalkSink;
        let speaker = CameraSpeaker {
            state: bare_state(),
            permits: None,
        };
        let refused = speaker.start("missing".into(), "viewer".into()).await;
        assert_eq!(refused.err().as_deref(), Some("camera not found"));
        // Renewing or stopping a talk that is not running changes nothing.
        speaker.renew("viewer");
        speaker.stop("viewer");
        tokio::task::yield_now().await;
    }
}
