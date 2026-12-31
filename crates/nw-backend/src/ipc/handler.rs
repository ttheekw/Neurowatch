//! JSON-RPC method dispatch.

use std::sync::Arc;

use nw_core::camera::{CameraConfig, WallPosition};
use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::audit::Caller;
use crate::cloud::cloud_handler::CloudMethods;
use crate::discovery::{self, DiscoveryService};
use crate::ipc::events_handler::EventsHandler;
use crate::ipc::export_handler::ExportHandler;
use crate::ipc::recording_handler::RecordingHandler;
use crate::ipc::storage_handler::StorageHandler;
use crate::ipc::viewer_handler::ViewerHandler;
use crate::pipeline;
use crate::playback::handler::PlaybackHandler;
use crate::stats::PerformanceAggregator;
use crate::viewer::ViewerManager;
use nw_core::json::ValueExt;

/// Desktop view leases: default, shortest and longest lifetimes.
const VIEW_LEASE_DEFAULT_MS: u64 = 10_000;
const VIEW_LEASE_MIN_MS: u64 = 2_000;
const VIEW_LEASE_MAX_MS: u64 = 60_000;

fn view_client_id(params: &Value) -> Result<String, RpcError> {
    params
        .at("client_id")
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params("Missing 'client_id'"))
}

pub struct RpcHandler {
    state: Arc<RwLock<AppState>>,
    recording: RecordingHandler,
    storage: StorageHandler,
    disk_use: super::disk_use_handler::DiskUseHandler,
    playback: PlaybackHandler,
    export: ExportHandler,
    alerts: super::alerts_handler::AlertsHandler,
    mqtt: super::mqtt_handler::MqttHandler,
    restream: super::restream_handler::RestreamHandler,
    plugins: super::plugins_handler::PluginsHandler,
    accounts: super::accounts_handler::AccountsHandler,
    audit: super::audit_handler::AuditHandler,
    floor_plans: super::floor_plans_handler::FloorPlansHandler,
    proof: super::proof_handler::ProofHandler,
    picture_health: super::picture_health_handler::PictureHealthHandler,
    events: EventsHandler,
    viewer: ViewerHandler,
    viewer_manager: Arc<ViewerManager>,
    stats: Arc<PerformanceAggregator>,
    /// `cloud.*` methods (see [`crate::cloud`]); None when the cloud node
    /// could not start, and in the web portal's own handler.
    cloud: Option<CloudMethods>,
    discovery: Arc<DiscoveryService>,
    first_password: super::first_password_handler::FirstPasswordHandler,
    /// Stops the whole backend (`system.shutdown`); None in tests.
    shutdown: Option<tokio::sync::broadcast::Sender<()>>,
    started: std::time::Instant,
    /// The USB cameras plugged in, in a test: never this computer's own.
    #[cfg(test)]
    local_cameras: Option<Vec<pipeline::local_cameras::LocalCamera>>,
}

/// JSON-RPC error code of a license that was refused (not valid, for
/// another machine, the portal said no or could not be reached).
pub const LICENSE_REFUSED: i32 = -32011;

const LICENSE_NOT_READY: &str = "The license storage is not ready yet; try again in a moment.";

fn license_refused(message: String) -> RpcError {
    RpcError {
        code: LICENSE_REFUSED,
        message,
        data: None,
    }
}

/// JSON-RPC error codes of the accounts gate.
pub const SIGN_IN_REQUIRED: i64 = -32001;
pub const NOT_ALLOWED: i64 = -32003;
/// A request over TCP without this user's local connection token
/// (`ipc::token`); the IPC server answers it without calling the handler.
pub const LOCAL_TOKEN_REQUIRED: i64 = -32002;

/// How long `system.shutdown` waits before stopping, so its answer is sent.
const SHUTDOWN_REPLY_GRACE: std::time::Duration = std::time::Duration::from_millis(150);

/// Who can reach a request's connection. The IPC server passes only
/// `Protected` requests: the Unix socket (owner-only, peer uid checked), or
/// TCP with this user's token (`ipc::token`; Windows uses TCP), which every
/// TCP request must carry. Cloud methods (`cloud.*`) also check it here, for
/// callers inside the recorder that pass another transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpcTransport {
    Protected,
    Tcp,
}

/// Cloud Backup in a line for the status bar and tray: `state` is "off" (no
/// camera has a plan), "ok", "starting" (troubled, not yet for
/// `cloud::backup::FAIL_AFTER`) or "failing"; failing cameras by name, with
/// why. Names and reasons only: the tray reads this without signing in.
fn backup_summary(st: &AppState) -> Value {
    let report = st.backup.report();
    backup_summary_of(&report, |id: &str| {
        st.config
            .cameras
            .iter()
            .find(|camera| camera.id == id)
            .map_or_else(|| id.to_owned(), |camera| camera.name.clone())
    })
}

/// [`backup_summary`] of a report, cameras named by `name`.
fn backup_summary_of(
    report: &crate::cloud::backup::StatusReport,
    name: impl Fn(&str) -> String,
) -> Value {
    let failing: Vec<Value> = report
        .cameras
        .iter()
        .filter(|camera| camera.failing)
        .map(|camera| json!({"id": camera.camera_id, "name": name(&camera.camera_id), "why": camera.trouble}))
        .collect();
    let state = if report.cameras.is_empty() {
        "off"
    } else if !failing.is_empty() {
        "failing"
    } else if report.cameras.iter().any(|camera| camera.trouble.is_some()) {
        "starting"
    } else {
        "ok"
    };
    // Each camera with a plan, for its tile's symbol, and what of it is
    // backed up (`continuous`, or `events` with its rolls).
    let states: serde_json::Map<String, Value> = report
        .cameras
        .iter()
        .map(|camera| {
            let state = if camera.failing {
                "failing"
            } else if camera.trouble.is_some() {
                "starting"
            } else {
                "ok"
            };
            let mut entry = serde_json::Map::new();
            entry.insert("state".into(), json!(state));
            entry.insert("why".into(), json!(camera.trouble));
            entry.insert("mode".into(), json!(camera.mode));
            if let (Some(pre), Some(post)) = (camera.pre_roll_s, camera.post_roll_s) {
                entry.insert("pre_roll_s".into(), json!(pre));
                entry.insert("post_roll_s".into(), json!(post));
            }
            (camera.camera_id.clone(), Value::Object(entry))
        })
        .collect();
    let event_clips = report
        .cameras
        .iter()
        .filter(|camera| !camera.mode.is_continuous())
        .count();
    let mut summary = serde_json::Map::new();
    summary.insert("state".into(), json!(state));
    summary.insert("cameras".into(), json!(report.cameras.len()));
    summary.insert("failing".into(), json!(failing));
    summary.insert("states".into(), Value::Object(states));
    summary.insert("event_clips".into(), json!(event_clips));
    // A trip going on (the one that ends last, or has no end), only when
    // a camera's grant names one.
    let trip = report
        .cameras
        .iter()
        .filter_map(|camera| camera.trip.as_ref())
        .max_by_key(|trip| trip.ends_at_ms.unwrap_or(i64::MAX));
    if let Some(trip) = trip {
        summary.insert(
            "trip".into(),
            json!({"name": trip.name, "ends_at_ms": trip.ends_at_ms}),
        );
    }
    Value::Object(summary)
}

#[cfg(test)]
mod backup_summary_tests {
    use super::backup_summary_of;
    use crate::cloud::backup::{CameraReport, StatusReport, TripReport};
    use nw_backup_protocol::BackupMode;
    use serde_json::json;

    fn camera(id: &str) -> CameraReport {
        CameraReport {
            camera_id: id.into(),
            stream: "main".into(),
            ..CameraReport::default()
        }
    }

    fn name(id: &str) -> String {
        format!("Camera {id}")
    }

    #[test]
    fn continuous_backup_reports_as_before_with_its_mode() {
        let report = StatusReport {
            state: "connected".into(),
            cameras: vec![camera("c1")],
            ..StatusReport::default()
        };
        let summary = backup_summary_of(&report, name);
        assert_eq!(
            summary,
            json!({
                "state": "ok", "cameras": 1, "failing": [], "event_clips": 0,
                "states": {"c1": {"state": "ok", "why": null, "mode": "continuous"}},
            })
        );
        assert!(summary.get("trip").is_none());
    }

    #[test]
    fn event_clips_and_a_trip_are_reported() {
        let clipped = |id: &str, ends_at_ms: Option<i64>| CameraReport {
            mode: BackupMode::Events,
            pre_roll_s: Some(5),
            post_roll_s: Some(15),
            trip: Some(TripReport {
                name: Some(format!("Trip {id}")),
                ends_at_ms,
            }),
            ..camera(id)
        };
        let report = StatusReport {
            state: "connected".into(),
            cameras: vec![
                clipped("c1", Some(1_000)),
                clipped("c2", Some(5_000)),
                camera("c3"),
            ],
            ..StatusReport::default()
        };
        let summary = backup_summary_of(&report, name);
        assert_eq!(summary["event_clips"], 2);
        assert_eq!(
            summary["states"]["c1"],
            json!({"state": "ok", "why": null, "mode": "events", "pre_roll_s": 5, "post_roll_s": 15})
        );
        assert_eq!(summary["states"]["c3"]["mode"], "continuous");
        assert!(summary["states"]["c3"].get("pre_roll_s").is_none());
        // The trip that ends last.
        assert_eq!(
            summary["trip"],
            json!({"name": "Trip c2", "ends_at_ms": 5_000})
        );
        // A trip without an end outlasts one with.
        let mut open_ended = report.clone();
        open_ended.cameras[0].trip = Some(TripReport {
            name: None,
            ends_at_ms: None,
        });
        assert_eq!(
            backup_summary_of(&open_ended, name)["trip"],
            json!({"name": null, "ends_at_ms": null})
        );
    }
}

/// A camera id names folders, shared-memory rings and sockets, so it is a
/// short plain token (the portal path applies the same rule).
pub(crate) fn valid_camera_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl RpcHandler {
    pub fn new(
        state: Arc<RwLock<AppState>>,
        viewer_manager: Arc<ViewerManager>,
        stats: Arc<PerformanceAggregator>,
    ) -> Self {
        let recording = RecordingHandler::new(Arc::clone(&state));
        let storage = StorageHandler::new(Arc::clone(&state));
        let disk_use = super::disk_use_handler::DiskUseHandler::new(Arc::clone(&state));
        let playback = PlaybackHandler::new(Arc::clone(&state));
        let export = ExportHandler::new(Arc::clone(&state));
        let alerts = super::alerts_handler::AlertsHandler::new(Arc::clone(&state));
        let mqtt = super::mqtt_handler::MqttHandler::new(Arc::clone(&state));
        let restream = super::restream_handler::RestreamHandler::new(Arc::clone(&state));
        let plugins = super::plugins_handler::PluginsHandler::new(Arc::clone(&state));
        let accounts = super::accounts_handler::AccountsHandler::new(Arc::clone(&state));
        let audit = super::audit_handler::AuditHandler::new(Arc::clone(&state));
        let floor_plans = super::floor_plans_handler::FloorPlansHandler::new(Arc::clone(&state));
        let proof = super::proof_handler::ProofHandler::new(Arc::clone(&state));
        let picture_health =
            super::picture_health_handler::PictureHealthHandler::new(Arc::clone(&state));
        let events = EventsHandler::new(Arc::clone(&state));
        let viewer = ViewerHandler::new(Arc::clone(&state), Arc::clone(&viewer_manager));
        Self {
            state,
            recording,
            storage,
            disk_use,
            playback,
            export,
            alerts,
            mqtt,
            restream,
            plugins,
            accounts,
            audit,
            floor_plans,
            proof,
            picture_health,
            events,
            viewer,
            viewer_manager,
            stats,
            cloud: None,
            discovery: Arc::new(DiscoveryService::new()),
            first_password: Default::default(),
            shutdown: None,
            started: std::time::Instant::now(),
            #[cfg(test)]
            local_cameras: None,
        }
    }

    /// With `cameras` as the USB cameras plugged into this computer.
    #[cfg(test)]
    pub(crate) fn with_local_cameras(
        mut self,
        cameras: Vec<pipeline::local_cameras::LocalCamera>,
    ) -> Self {
        self.local_cameras = Some(cameras);
        self
    }

    /// Let `system.shutdown` stop the backend through its shutdown channel
    /// (the same path as SIGTERM / Ctrl+C).
    pub fn with_shutdown(mut self, shutdown: tokio::sync::broadcast::Sender<()>) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    /// Share one discovery service (its search cache and one-search limit)
    /// between the local IPC handler and the web portal's handler.
    pub fn with_discovery(mut self, discovery: Arc<DiscoveryService>) -> Self {
        self.discovery = discovery;
        self
    }

    /// With `plugins` serving `plugins.*` (tests: NeuroWatch's own plugins
    /// looked for on a stand-in computer, never this one's).
    #[cfg(test)]
    pub(crate) fn with_plugins(mut self, plugins: super::plugins_handler::PluginsHandler) -> Self {
        self.plugins = plugins;
        self
    }

    /// Serve the `cloud.*` methods (local socket only).
    pub fn with_cloud(mut self, cloud: impl Into<CloudMethods>) -> Self {
        self.cloud = Some(cloud.into());
        self
    }

    pub async fn dispatch(&self, req: &Value) -> Value {
        self.dispatch_from(req, IpcTransport::Protected).await
    }

    /// A request from inside the recorder (`system` in the audit log).
    pub async fn dispatch_from(&self, req: &Value, transport: IpcTransport) -> Value {
        self.dispatch_as(req, transport, &Caller::system()).await
    }

    /// A request made by `caller`, who is named in the audit log.
    pub async fn dispatch_as(
        &self,
        req: &Value,
        transport: IpcTransport,
        caller: &Caller,
    ) -> Value {
        let method = req.at("method").as_str().unwrap_or("");
        let params = &req.at("params");
        let id = &req.at("id");

        tracing::debug!(method = %method, "IPC command received");

        // None for methods that are not audited (no lock taken).
        let pending = crate::audit::hook::before(method, params, &self.state).await;
        let result = match method {
            "system.capabilities" => self.system_capabilities().await,
            "system.status" => self.system_status().await,
            "system.shutdown" => self.system_shutdown(),
            "camera.list" => self.camera_list().await,
            "camera.add" => self.camera_add(params).await,
            "camera.remove" => self.camera_remove(params).await,
            "camera.update" => self.camera_update(params).await,
            "camera.status_all" => self.camera_status_all().await,
            "camera.codec_all" => self.camera_codec_all().await,
            "camera.stream_info_all" => self.camera_stream_info_all().await,
            "camera.test" => self.camera_test(params).await,
            "camera.local_devices" => self.camera_local_devices().await,
            "camera.set_quality" => self.camera_set_quality(params).await,
            "camera.set_stream" => self.camera_set_stream(params).await,
            "camera.certificate.status" => self.camera_certificate_status(params).await,
            "camera.certificate.reset" => self.camera_certificate_reset(params).await,
            "camera.certificate.accept" => self.camera_certificate_accept(params).await,
            "camera.security.report" => self.camera_security_report(params).await,
            "camera.security.report_all" => self.camera_security_report_all().await,
            "camera.security.refresh" => self.camera_security_refresh(params).await,
            "view.update" => self.view_update(params).await,
            "view.release" => self.view_release(params).await,
            "config.get" => self.config_get().await,
            "config.set" => self.config_set(params).await,
            "config.save" => self.config_save().await,
            "camera.set_positions" => self.camera_set_positions(params).await,
            "stats.get_performance" => self.stats_get_performance().await,
            "stats.stream_health" => self.stats_stream_health().await,
            "license.status" => self.license_status().await,
            "license.machine_id" => self.license_machine_id().await,
            "license.activate_online" => self.license_activate_online(params).await,
            "license.import_token" => self.license_import_token(params).await,
            "license.remove" => self.license_remove().await,
            "license.check" => self.license_check().await,
            m if m.starts_with("camera.setup.") => self.setup_dispatch(m, params).await,
            m if m.starts_with("camera.discovery.") => {
                self.discovery_dispatch(m, params, caller).await
            }
            m if m.starts_with("camera.first_password.") => {
                let from_portal = params.at("_portal").as_bool().unwrap_or(false);
                let local = local_desktop(caller, from_portal);
                self.first_password.dispatch(m, params, local).await
            }
            m if m.starts_with("camera.relocate.") => self.relocate_dispatch(m, params).await,
            m if m.starts_with("ptz.") => {
                async {
                    let id = params
                        .at("camera_id")
                        .as_str()
                        .ok_or_else(|| RpcError::invalid_params("Missing camera_id"))?;
                    let (camera, ptz, hub) = {
                        let st = self.state.read().await;
                        let camera = st
                            .config
                            .cameras
                            .iter()
                            .find(|cam| cam.id == id)
                            .cloned()
                            .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
                        (camera, Arc::clone(&st.ptz), Arc::clone(&st.events))
                    };
                    ptz.execute(&camera, hub, m, params)
                        .await
                        .map_err(|error| RpcError::invalid_params(error.to_string()))
                }
                .await
            }
            m if m.starts_with("recording.proof.") => self.proof.dispatch(m, params).await,
            m if m.starts_with("recording.") => self.recording.dispatch(m, params).await,
            m if m.starts_with("storage.") => self.storage.dispatch(m, params).await,
            m if m.starts_with("disk_use.") => self.disk_use.dispatch(m, params).await,
            m if m.starts_with("playback.") => self.playback.dispatch(m, params).await,
            m if m.starts_with("export.") => self.export.dispatch(m, params).await,
            m if m.starts_with("alerts.") => self.alerts.dispatch(m, params).await,
            m if m.starts_with("mqtt.") => self.mqtt.dispatch(m, params).await,
            m if m.starts_with("restream.") => self.restream.dispatch(m, params).await,
            m if m.starts_with("plugins.") => self.plugins.dispatch_as(m, params, caller).await,
            m if m.starts_with("talk.") => self.talk_dispatch(m, params).await,
            m if m.starts_with("auth.") || m.starts_with("accounts.") => {
                self.accounts.dispatch_as(m, params, caller).await
            }
            m if m.starts_with("viewer.") => self.viewer.dispatch(m, params).await,
            m if m.starts_with("audit.") => self.audit.dispatch(m, params, caller).await,
            m if m.starts_with("floor_plans.") => self.floor_plans.dispatch(m, params).await,
            m if m.starts_with("picture_health.") => self.picture_health.dispatch(m, params).await,
            m if m.starts_with("motion.") || m.starts_with("events.") => {
                self.events.dispatch(m, params).await
            }
            "camera.onvif.detect" | "snapshot.capture" => {
                self.events.dispatch(method, params).await
            }
            // Cloud methods, and a local assistant server's requests (run
            // under the assistant's device-list policy), are for local
            // callers on the protected socket only.
            m if m.starts_with("cloud.") || m == crate::cloud::cloud_handler::MCP_CALL => {
                match &self.cloud {
                    Some(cloud) if transport == IpcTransport::Protected => {
                        cloud.dispatch(m, params).await
                    }
                    _ => Err(RpcError::method_not_found()),
                }
            }
            _ => Err(RpcError::method_not_found()),
        };
        if let Some(pending) = pending {
            crate::audit::hook::after(pending, caller, &result, &self.state).await;
        }

        match result {
            Ok(val) => json!({"jsonrpc":"2.0","id":id,"result":val}),
            Err(ref e) => {
                tracing::warn!(method = %method, code = e.code, error = %e.message, "IPC error response sent");
                let mut error = json!({"code": e.code, "message": e.message});
                if let Some(data) = &e.data {
                    error.set("data", data.clone());
                }
                json!({"jsonrpc":"2.0","id":id,"error":error})
            }
        }
    }

    /// A request from the IPC server: with local accounts on, only for a
    /// signed-in user whose role and cameras allow it, with other cameras
    /// left out of what it returns (see [`crate::accounts::access`]). Saved
    /// camera passwords are never returned, to anyone
    /// ([`crate::camera_credentials::redact_reply`]).
    pub async fn dispatch_gated(&self, req: Value, transport: IpcTransport) -> Value {
        self.dispatch_gated_from(req, transport, None).await
    }

    /// [`Self::dispatch_gated`] for a request from `peer` (a TCP client's
    /// address; None for the Unix socket), named in the audit log.
    pub async fn dispatch_gated_from(
        &self,
        mut req: Value,
        transport: IpcTransport,
        peer: Option<std::net::SocketAddr>,
    ) -> Value {
        use crate::accounts::access;
        let method = req.at("method").as_str().unwrap_or("").to_owned();
        if let Some(params) = req.get_mut("params").and_then(Value::as_object_mut) {
            params.remove("_nw_web_viewer");
        }
        name_watermark_user(&method, req.get_mut("params"), None);
        let id = req.at("id").clone();
        let refuse = |code: i64, message: String| json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}});
        // Status reads need no sign-in (the tray shows them), but a signed-in
        // camera-limited user sees only their own cameras in them.
        let mut status_viewer = None;
        let session = {
            let st = self.state.read().await;
            if st.config.accounts.enabled && access::open(&method) {
                status_viewer = req
                    .at("session")
                    .as_str()
                    .and_then(|token| st.sessions.session(&st.config.accounts, token));
                None
            } else if !st.config.accounts.enabled {
                None
            } else {
                match req
                    .at("session")
                    .as_str()
                    .and_then(|token| st.sessions.session(&st.config.accounts, token))
                {
                    Some(session) => Some(session),
                    None => return refuse(SIGN_IN_REQUIRED, "Sign in to use NeuroWatch".into()),
                }
            }
        };
        if (method == "plugins.pages" || method.starts_with("plugins.web."))
            && !req.at("params").is_object()
        {
            return refuse(-32602, "Plugin page parameters must be an object".into());
        }
        let Some(session) = session else {
            let caller = Caller::ipc(status_viewer.as_ref(), peer);
            let mut response = self.dispatch_as(&req, transport, &caller).await;
            if let Some(result) = response.get_mut("result") {
                crate::camera_credentials::redact_reply(&method, result);
            }
            if let (Some(viewer), Some(result)) = (status_viewer, response.get_mut("result")) {
                if let Ok(filtered) = access::filter_result(&viewer, &method, result.take()) {
                    *result = filtered;
                }
            }
            return response;
        };
        if session.role < access::required_role(&method) {
            tracing::info!(username = %session.username, method = %method, "Refused: role");
            return refuse(
                NOT_ALLOWED,
                format!("Your account ({}) may not do this", session.role.label()),
            );
        }
        if let Err(message) = access::check_cameras(
            &session,
            &method,
            req.get_mut("params").unwrap_or(&mut Value::Null),
        ) {
            return refuse(NOT_ALLOWED, message);
        }
        if matches!(method.as_str(), "talk.stop" | "talk.renew") && !session.cameras.is_empty() {
            // The session being stopped or renewed belongs to a camera: a
            // limited user may touch only talks on their own cameras.
            let talk = Arc::clone(&self.state.read().await.talk);
            let client = req.at("params").at("client_id").as_str().unwrap_or("");
            if let Some((camera_id, talker)) = talk.status() {
                if talker == client && !session.sees(&camera_id) {
                    return refuse(NOT_ALLOWED, format!("you may not use camera '{camera_id}'"));
                }
            }
        }
        if let Err(error) = self
            .events
            .authorize_ids(&session, &method, req.at("params"))
            .await
        {
            return refuse(i64::from(error.code), error.message);
        }
        if let Err(error) = self
            .export
            .authorize_job(&session, &method, req.at("params"))
            .await
        {
            return refuse(i64::from(error.code), error.message);
        }
        name_watermark_user(&method, req.get_mut("params"), Some(&session.username));
        if method == "plugins.pages" || method.starts_with("plugins.web.") {
            let viewer = json!(crate::plugin_host::web::Viewer {
                user: format!("local:{}", session.username),
                role: match session.role {
                    crate::accounts::Role::Admin => "admin",
                    crate::accounts::Role::Operator => "operator",
                    crate::accounts::Role::Viewer => "viewer",
                }
                .into(),
                cameras: session.cameras.clone(),
                session: req.at("session").as_str().map(str::to_owned),
            });
            if let Some(params) = req.get_mut("params") {
                params.set("_nw_web_viewer", viewer);
            }
        }
        let caller = Caller::ipc(Some(&session), peer);
        let mut response = self.dispatch_as(&req, transport, &caller).await;
        if let Some(result) = response.get_mut("result") {
            // Administrators too: no local answer carries a saved password.
            crate::camera_credentials::redact_reply(&method, result);
            match access::filter_result(&session, &method, result.take()) {
                Ok(filtered) => *result = filtered,
                Err(message) => return refuse(NOT_ALLOWED, message),
            }
        }
        response
    }

    /// Find my camera again (`crate::camera_recovery`):
    ///   camera.relocate.list    — {} → {pending, moved, revision}
    ///   camera.relocate.apply   — {camera_id, new_ip} → the move made
    ///   camera.relocate.dismiss — {camera_id, new_ip} → {ok}
    ///   camera.relocate.find    — {camera_id} → {status, camera_id, message,
    ///                              new_ip?, matched_by?}
    async fn relocate_dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        use nw_core::camera_move::{METHOD_APPLY, METHOD_DISMISS, METHOD_FIND, METHOD_LIST};
        let relocation = Arc::clone(&self.state.read().await.relocation);
        let camera_id = || {
            params
                .at("camera_id")
                .as_str()
                .filter(|id| valid_camera_id(id))
                .map(str::to_owned)
                .ok_or_else(|| RpcError::invalid_params("Missing 'camera_id'"))
        };
        let new_ip = || {
            params
                .at("new_ip")
                .as_str()
                .and_then(|ip| ip.trim().parse::<std::net::Ipv4Addr>().ok())
                .ok_or_else(|| RpcError::invalid_params("'new_ip' must be an IPv4 address"))
        };
        match method {
            METHOD_LIST => to_value(&relocation.list()),
            METHOD_APPLY => {
                let (id, ip) = (camera_id()?, new_ip()?);
                let applied = relocation
                    .apply(&self.state, Some(&self.viewer_manager), &id, ip)
                    .await
                    .map_err(RpcError::invalid_params)?;
                to_value(&applied)
            }
            METHOD_DISMISS => {
                let (id, ip) = (camera_id()?, new_ip()?);
                relocation.dismiss(&id, ip);
                Ok(json!({ "ok": true }))
            }
            METHOD_FIND => {
                let id = camera_id()?;
                let found = relocation
                    .find(&self.state, Some(&self.viewer_manager), &id)
                    .await
                    .map_err(RpcError::invalid_params)?;
                to_value(&found)
            }
            _ => Err(RpcError::method_not_found()),
        }
    }

    /// Two-way audio (`crate::talk`):
    ///   talk.start  — {camera_id, client_id, source?: "microphone" | "tone"} → {codec}
    ///   talk.renew  — {client_id} → {} (within `talk::LEASE` while the button is held)
    ///   talk.stop   — {client_id} → {}
    ///   talk.status — {} → {camera_id, client_id} or null
    ///   talk.probe  — {camera_id} → {codec} when the camera has a usable speaker;
    ///                 with `known: true` the camera is not asked, and the answer is
    ///                 what is remembered: {speaker: "yes" | "no" | "unknown", format, way, codec}
    ///   talk.choose — {camera_id, format?: "automatic" | "pcmu" | "pcma" | "aac",
    ///                 way?: "automatic" | "video" | "doorbell"} → as `known`
    ///
    /// `codec` is the sound format sent to the camera's speaker: "G.711 µ-law",
    /// "G.711 A-law" or "AAC".
    async fn talk_dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let talk = Arc::clone(&self.state.read().await.talk);
        let client = || {
            params
                .at("client_id")
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .ok_or_else(|| RpcError::invalid_params("Missing 'client_id'"))
        };
        match method {
            "talk.start" => {
                let client_id = client()?;
                let source = match params.at("source").as_str().unwrap_or("microphone") {
                    "microphone" => crate::talk::TalkSource::Microphone,
                    "tone" => crate::talk::TalkSource::Tone,
                    _ => return Err(RpcError::invalid_params("'source' is microphone or tone")),
                };
                let (camera, headless) = {
                    let st = self.state.read().await;
                    let id = params
                        .at("camera_id")
                        .as_str()
                        .ok_or_else(|| RpcError::invalid_params("Missing 'camera_id'"))?;
                    let camera = st
                        .config
                        .cameras
                        .iter()
                        .find(|c| c.id == id)
                        .cloned()
                        .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
                    (camera, st.headless())
                };
                if headless && matches!(source, crate::talk::TalkSource::Microphone) {
                    return Err(RpcError::invalid_params(
                        "this recorder runs without a desktop, so it has no microphone",
                    ));
                }
                let codec = talk
                    .start(&camera, client_id, source)
                    .await
                    .map_err(RpcError::invalid_params)?;
                Ok(json!({ "codec": codec }))
            }
            "talk.probe" | "talk.choose" => {
                let camera = {
                    let st = self.state.read().await;
                    let id = params
                        .at("camera_id")
                        .as_str()
                        .ok_or_else(|| RpcError::invalid_params("Missing 'camera_id'"))?;
                    st.config
                        .cameras
                        .iter()
                        .find(|c| c.id == id)
                        .cloned()
                        .ok_or_else(|| RpcError::invalid_params("Camera not found"))?
                };
                if method == "talk.choose" {
                    let format = serde_json::from_value(params.at("format").clone());
                    let way = serde_json::from_value(params.at("way").clone());
                    let (Ok(format), Ok(way)) = (format, way) else {
                        return Err(RpcError::invalid_params("unknown 'format' or 'way'"));
                    };
                    let known = talk.choose(&camera, format, way).await;
                    return to_value(&known.map_err(RpcError::invalid_params)?);
                }
                if params.at("known").as_bool() == Some(true) {
                    return to_value(&talk.known(&camera));
                }
                let codec = talk
                    .check(&camera)
                    .await
                    .map_err(RpcError::invalid_params)?;
                Ok(json!({ "codec": codec }))
            }
            "talk.renew" => {
                talk.renew(client()?).map_err(RpcError::invalid_params)?;
                Ok(json!({}))
            }
            "talk.stop" => {
                talk.stop(client()?);
                Ok(json!({}))
            }
            "talk.status" => Ok(match talk.status() {
                Some((camera_id, client_id)) => {
                    json!({"camera_id": camera_id, "client_id": client_id})
                }
                None => Value::Null,
            }),
            _ => Err(RpcError::method_not_found()),
        }
    }

    async fn system_capabilities(&self) -> Result<Value, RpcError> {
        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "features": ["v1", "v2"],
        }))
    }

    async fn system_status(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        let (license_kind, license_days_remaining, license_is_expired) =
            st.license.kind_and_days_at(crate::license::now_epoch());
        Ok(json!({
            "status": "running",
            "cameras": st.config.cameras.len(),
            "site_name": st.config.site_name,
            // The zone the recorder's local times follow (`config.get`).
            "timezone_effective": crate::local_time::effective(),
            "video_acceleration": acceleration_json(st.hwaccel),
            "pid": std::process::id(),
            // `nw-backend --supervise` (`supervise.rs`), when it runs this one.
            "supervisor_pid": crate::supervise::supervisor_pid(),
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_sec": self.started.elapsed().as_secs(),
            // Started again this often in the last ten minutes (0: it simply
            // runs): a recorder that keeps stopping says so.
            "recent_restarts": crate::self_restart::recent_restarts(),
            "headless": st.headless(),
            // The camera limit comes from the license, at run time
            // (`license.status` has the details).
            "edition": st.license.edition(),
            "camera_limit": st.license.camera_limit(),
            "license_status": st.license.status().as_str(),
            "license_tier": st.license.tier(),
            "license_warning": st.license.warning(),
            // As `license.status` reports them, for the app menu's status.
            "license_kind": license_kind,
            "license_days_remaining": license_days_remaining,
            "license_is_expired": license_is_expired,
            // Cameras an ended trial will stop, and when (`null`: none). A
            // number only: this is read without signing in.
            "license_trial_stop": st
                .license
                .trial_pending(&st.config.cameras, crate::license::now_epoch())
                .map(|pending| json!({
                    "cameras": pending.cameras.len(),
                    "stops_at": crate::license::token::rfc3339(pending.stops_at),
                })),
            "pricing_url": crate::license::PRICING_URL,
            "cameras_over_limit": st
                .config
                .cameras_over_limit
                .iter()
                .map(|c| json!({ "id": c.id, "name": c.name }))
                .collect::<Vec<_>>(),
            "downloads_url": crate::edition::DOWNLOADS_URL,
            // Enabled analytics plugins that stopped answering (names only:
            // the tray reads this without signing in).
            "plugins_offline": st
                .plugins
                .offline(&st.config.plugins.servers, crate::plugin_host::OFFLINE_AFTER),
            // Cloud Backup at a glance (the status bar's and the tray's symbol).
            "backup": backup_summary(&st),
            // H.265 streams being converted for browsers that cannot play
            // them (from, to, decoder, encoder, viewers); empty when none.
            "transcodes": st.streams.transcodes(),
        }))
    }

    /// Stop the backend gracefully, as SIGTERM would: the service manager
    /// (tray, `neurowatch service stop`) uses it on every platform. This
    /// user's callers only (the Unix socket, or TCP with this user's token),
    /// like every other method.
    fn system_shutdown(&self) -> Result<Value, RpcError> {
        let shutdown = self
            .shutdown
            .clone()
            .ok_or_else(|| RpcError::internal("Shutdown is not available"))?;
        tracing::info!("Shutdown requested over IPC");
        tokio::spawn(async move {
            tokio::time::sleep(SHUTDOWN_REPLY_GRACE).await;
            let _ = shutdown.send(());
        });
        Ok(json!({ "stopping": true }))
    }

    async fn camera_list(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        serde_json::to_value(&st.config.cameras).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn camera_add(&self, params: &Value) -> Result<Value, RpcError> {
        if let Some(motion) = params.get("motion") {
            crate::onvif_events::validate_settings(motion).map_err(RpcError::invalid_params)?;
        }
        let mut cam: CameraConfig = serde_json::from_value(params.clone())
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        // A new camera records unless the request says it should not
        // (2026-12-02): a client that leaves the choice out never adds a
        // camera that silently keeps no footage.
        if params.at("recording").at("local").get("enabled").is_none() {
            cam.recording.local.enabled = true;
        }
        crate::recording::policy::validate_settings(&cam.recording)
            .map_err(RpcError::invalid_params)?;
        validate_always_decode(&cam).map_err(RpcError::invalid_params)?;
        // A pin given with a new camera (a restored config) in the saved form.
        if let Some(pinned) = cam.tls.pinned_sha256.take() {
            cam.tls.pinned_sha256 = Some(
                crate::camera_tls::normalize_fingerprint(&pinned).ok_or_else(|| {
                    RpcError::invalid_params("'tls.pinned_sha256' must be a SHA-256 fingerprint")
                })?,
            );
        }
        self.add_camera(cam).await
    }

    /// The one path that adds a camera, for `camera.add` and
    /// `camera.discovery.add`: id and duplicate checks happen
    /// under the config write lock, before any side effect.
    async fn add_camera(&self, mut cam: CameraConfig) -> Result<Value, RpcError> {
        crate::camera_credentials::validate_new_camera(&cam).map_err(RpcError::invalid_params)?;
        cam.normalize_stream_ids();
        // What a network search said identifies the camera, in the saved form.
        cam.hardware = cam
            .hardware
            .take()
            .and_then(crate::camera_recovery::cleaned_hardware);
        if !valid_camera_id(&cam.id) {
            return Err(RpcError::invalid_params(
                "camera id must be 1 to 64 letters, digits, '-' or '_'",
            ));
        }
        validate_privacy_masks(&cam).map_err(RpcError::invalid_params)?;
        let mut st = self.state.write().await;
        if st
            .config
            .cameras
            .iter()
            .chain(&st.config.cameras_over_limit)
            .any(|c| c.id == cam.id)
        {
            return Err(RpcError::invalid_params("Camera ID already exists"));
        }
        // Only adding is limited: cameras already configured beyond the
        // limit (grandfathered) keep running.
        let limit = st.license.camera_limit();
        if st.config.cameras.len() >= limit {
            tracing::info!(
                limit,
                cameras = st.config.cameras.len(),
                "Camera add refused: camera limit of this license"
            );
            return Err(crate::edition::limit_reached(limit));
        }
        if let Some(existing) = discovery::matchers::duplicate_of(&st.config.cameras, &cam) {
            tracing::info!(cam_id = %existing.id, "Camera add rejected: same stream already added");
            return Err(RpcError::invalid_params(format!(
                "This camera is already added as “{}”.",
                existing.name
            )));
        }
        tracing::info!(cam_id = %cam.id, name = %cam.name, "Camera added");
        // Nothing of an earlier camera with this id carries over.
        crate::camera_tls::forget(&cam.id);
        st.spawn_supervisor(&cam);
        st.config.cameras.push(cam.clone());
        st.save_config()
            .map_err(|e| RpcError::internal(e.to_string()))?;
        serde_json::to_value(&cam).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn camera_remove(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .at("id")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?
            .to_string();
        let mut st = self.state.write().await;
        if let Some(held) = st.config.cameras_over_limit.iter().position(|c| c.id == id) {
            // Over the camera limit: never started, so nothing to stop.
            tracing::info!(cam_id = %id, "Camera removed (over the camera limit)");
            crate::camera_tls::forget(&id);
            st.config.cameras_over_limit.remove(held);
            st.config
                .plugins
                .camera_removed(&id, crate::plugin_host::unix_now());
            st.save_config()
                .map_err(|e| RpcError::internal(e.to_string()))?;
            return Ok(json!({ "removed": true }));
        }
        let idx = st
            .config
            .cameras
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
        tracing::info!(cam_id = %id, "Camera removed");
        crate::camera_tls::forget(&id);
        st.stop_supervisor(&id);
        st.clear_live_stream(&id);
        st.stream_health.forget(&id);
        st.picture_health
            .request(crate::picture_health::Request::Forget(id.clone()));
        st.forget_manual_recording(&id);
        st.placement.forget(&id);
        st.config.cameras.remove(idx);
        st.config
            .plugins
            .camera_removed(&id, crate::plugin_host::unix_now());
        // A camera held over the limit takes the freed place.
        st.promote_held_cameras();
        st.save_config()
            .map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(json!({ "removed": true }))
    }

    async fn camera_status_all(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        let map: serde_json::Map<String, Value> = st
            .supervisor_states()
            .into_iter()
            .map(|(id, s)| (id, Value::String(s)))
            .collect();
        Ok(Value::Object(map))
    }

    async fn camera_codec_all(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        let map: serde_json::Map<String, Value> = st
            .supervisor_codecs()
            .into_iter()
            .map(|(id, c)| (id, Value::String(c)))
            .collect();
        Ok(Value::Object(map))
    }

    /// Codec and decoded resolution per camera; `width`/`height` are null
    /// until negotiated.
    async fn camera_stream_info_all(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        let map: serde_json::Map<String, Value> = st
            .supervisor_stream_infos()
            .into_iter()
            .map(|(id, info)| {
                let (width, height) = info.resolution.unzip();
                (
                    id,
                    json!({
                        "codec": info.codec,
                        "width": width,
                        "height": height,
                        "audio": info.audio,
                    }),
                )
            })
            .collect();
        Ok(Value::Object(map))
    }

    async fn camera_test(&self, params: &Value) -> Result<Value, RpcError> {
        let url = params
            .at("url")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'url'"))?;
        let preview = params.at("preview").as_bool().unwrap_or(false);
        let password_b64 = params
            .at("password_b64")
            .as_str()
            .filter(|password| !password.is_empty());

        // A saved camera tested without a new password (`camera_id`): its
        // saved login, for its saved address only (clients never see it).
        if let (Some(id), None) = (params.at("camera_id").as_str(), password_b64) {
            let camera = self.saved_camera(id).await?;
            let (url, username, password_b64) = crate::camera_credentials::login_for_test(
                &camera,
                url,
                params.at("username").as_str(),
            )
            .map_err(RpcError::invalid_params)?;
            return self
                .test_stream(&url, username.as_deref(), password_b64.as_deref(), preview)
                .await;
        }

        // A saved camera tested with a new password: the address's hidden
        // credential parameters (`?token=REDACTED`) still mean its saved ones.
        let url = match params.at("camera_id").as_str() {
            Some(id) => {
                let camera = self.saved_camera(id).await?;
                crate::camera_credentials::url_for_test(&camera, url)
                    .map_err(RpcError::invalid_params)?
            }
            None => {
                crate::camera_credentials::validate_new_address(url)
                    .map_err(RpcError::invalid_params)?;
                url.to_owned()
            }
        };
        // Inject optional separately-supplied credentials into the URL so that
        // users who fill in the username/password fields get a real connection test.
        // Only a desktop dialog that shows the picture asks for `preview`; any
        // other test reads the stream's format without decoding.
        self.test_stream(&url, params.at("username").as_str(), password_b64, preview)
            .await
    }

    /// A saved camera, by id (also one held over the camera limit).
    async fn saved_camera(&self, id: &str) -> Result<CameraConfig, RpcError> {
        let st = self.state.read().await;
        st.config
            .cameras
            .iter()
            .chain(&st.config.cameras_over_limit)
            .find(|camera| camera.id == id)
            .cloned()
            .ok_or_else(|| RpcError::invalid_params("Camera not found"))
    }

    /// The login for asking the device at `host` for its streams: the one
    /// given (`username`, `password_b64`), else, for a saved camera named by
    /// `camera_id` and checked at one of its own addresses, its saved one.
    /// The web portal never names a saved camera here.
    async fn device_login(
        &self,
        params: &Value,
        host: &str,
        from_portal: bool,
    ) -> Result<Option<discovery::onvif::Credentials>, RpcError> {
        let username = params
            .at("username")
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let allow_password_text = params.at("allow_password_text").as_bool() == Some(true);
        let password_given = params
            .at("password_b64")
            .as_str()
            .is_some_and(|password| !password.is_empty());
        if let (Some(id), false, false) =
            (params.at("camera_id").as_str(), password_given, from_portal)
        {
            let camera = self.saved_camera(id).await?;
            let login = crate::camera_credentials::login_for_device(&camera, host, username)
                .map_err(RpcError::invalid_params)?;
            return Ok(
                login.map(|(username, password)| discovery::onvif::Credentials {
                    username,
                    password,
                    allow_password_text,
                }),
            );
        }
        Ok(username.map(|username| discovery::onvif::Credentials {
            username: username.to_owned(),
            password: decode_password(params.at("password_b64").as_str()),
            allow_password_text,
        }))
    }

    /// The USB cameras plugged into this computer, for the Camera dialog.
    /// Not under `camera.discovery.`, which the web portal may call: the
    /// portal reaches the node's own devices only through `camera.usb.*`
    /// (`crate::cloud::remote_config`), while the recorder allows it.
    async fn camera_local_devices(&self) -> Result<Value, RpcError> {
        #[cfg(test)]
        if let Some(devices) = &self.local_cameras {
            let st = self.state.read().await;
            return Ok(local_devices_json(devices, &st.config.cameras));
        }
        let devices = pipeline::local_cameras::list_local_cameras()
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?;
        let st = self.state.read().await;
        Ok(local_devices_json(&devices, &st.config.cameras))
    }

    /// Connect to a stream once and report its format; with `preview`, also a
    /// decoded picture for a desktop dialog to show.
    async fn test_stream(
        &self,
        url: &str,
        username: Option<&str>,
        password_b64: Option<&str>,
        preview: bool,
    ) -> Result<Value, RpcError> {
        let effective_url =
            crate::pipeline::builder::url_with_credentials_str(url, username, password_b64);

        let st = self.state.read().await;
        let hwaccel = st.hwaccel;
        drop(st);

        if preview {
            if let Some(reason) = pipeline::hwaccel::live_view_block_reason() {
                return Ok(json!({
                    "ok": false,
                    "error": reason,
                }));
            }
        }
        let probe = if preview {
            pipeline::probe_url(&effective_url, hwaccel).await
        } else {
            pipeline::probe_encoded(&effective_url).await
        };
        match probe {
            Ok(res) => {
                tracing::info!(
                    width = res.width,
                    height = res.height,
                    fps = res.fps,
                    "Camera test succeeded"
                );
                Ok(json!({
                    "ok": true,
                    "width": res.width,
                    "height": res.height,
                    "fps": res.fps,
                    "codec": res.codec,
                    "thumbnail_b64": res.thumbnail_b64,
                }))
            }
            Err(ref e) => {
                let error = pipeline::sanitize_credentials(&e.to_string());
                tracing::warn!(error = %error, "Camera test failed");
                Ok(json!({
                    "ok": false,
                    "error": test_failure_message(error),
                }))
            }
        }
    }

    async fn camera_update(&self, params: &Value) -> Result<Value, RpcError> {
        if let Some(motion) = params.get("motion") {
            crate::onvif_events::validate_settings(motion).map_err(RpcError::invalid_params)?;
        }
        let mut cam: CameraConfig = serde_json::from_value(params.clone())
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        cam.normalize_stream_ids();
        let mut st = self.state.write().await;
        let idx = st
            .config
            .cameras
            .iter()
            .position(|c| c.id == cam.id)
            .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
        // Settings a client does not edit here (`motion.configure`, the ONVIF
        // service found later) stay unless the request carries them.
        if params.get("motion").is_none() {
            if let Some(old) = st.config.cameras.get(idx) {
                cam.motion = old.motion.clone();
            }
        }
        // Clients that do not know the export watermark never change it.
        if params.get("watermark").is_none() {
            if let Some(old) = st.config.cameras.get(idx) {
                cam.watermark = old.watermark;
            }
        }
        if let Some(old) = st.config.cameras.get(idx) {
            // The hardware identity is the recorder's own (learned while the
            // camera streamed): never changed by an edit.
            cam.hardware = old.hardware.clone();
            // Renaming a camera that shows another one's picture accepts it as
            // it is: its hardware is learned anew.
            if cam.name != old.name && st.identities.is_exchanged(&cam.id) {
                cam.hardware = None;
            }
            // Clients that do not know the choice keep it.
            if params.get("auto_follow_ip").is_none() {
                cam.auto_follow_ip = old.auto_follow_ip;
            }
        }
        let old = st
            .config
            .cameras
            .get(idx)
            .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
        // Clients never see the saved password: one left out is kept, and
        // cleared with the username; an address's hidden credential
        // parameters keep their saved values for the same address
        // (`camera_credentials::keep_stored_login`).
        crate::camera_credentials::keep_stored_login(&mut cam, old, params)
            .map_err(RpcError::invalid_params)?;
        // The wall layout (`camera.set_positions`) places cameras; editing one
        // never moves it (the camera dialog sends none, which put the edited
        // camera last on the wall).
        if params.get("wall_position").is_none_or(Value::is_null) {
            cam.wall_position = old.wall_position.clone();
        }
        // Old clients must not erase modes/rules/padding they do not know.
        let mut recording =
            serde_json::to_value(&old.recording).map_err(|e| RpcError::internal(e.to_string()))?;
        if let Some(changes) = params.get("recording").and_then(Value::as_object) {
            for (key, value) in changes {
                if key == "local" && value.is_object() {
                    for (key, value) in value.as_object().into_iter().flatten() {
                        if let Some(local) = recording
                            .as_object_mut()
                            .map(|fields| fields.entry("local").or_insert(Value::Null))
                        {
                            local.set(key, value.clone());
                        }
                    }
                } else {
                    recording.set(key, value.clone());
                }
            }
        }
        cam.recording = serde_json::from_value(recording)
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        crate::recording::policy::validate_settings(&cam.recording)
            .map_err(RpcError::invalid_params)?;
        let same_host =
            crate::onvif_events::url_host(&old.url) == crate::onvif_events::url_host(&cam.url);
        if params.get("onvif").is_none() && same_host {
            cam.onvif = old.onvif.clone();
        } else if let (Some(endpoint), Some(saved)) = (cam.onvif.as_mut(), old.onvif.as_ref()) {
            // Clients that do not know the setting (older desktops, portals)
            // send an `onvif` object without it: they keep the user's choice.
            if params.at("onvif").get("allow_password_text").is_none() {
                endpoint.allow_password_text = saved.allow_password_text;
            }
        }
        // A saved password kept by an edit goes only to the addresses it was
        // saved for: a camera moved to another host needs it entered again.
        let keeps_saved_password = cam
            .password_b64
            .as_deref()
            .is_some_and(|password| !password.is_empty())
            && cam.password_b64 == old.password_b64;
        if keeps_saved_password
            && crate::camera_credentials::moves_stored_credentials(
                &to_value(old)?,
                &to_value(&cam)?,
                params,
            )
        {
            return Err(RpcError::invalid_params(
                "To use a new camera address, enter the camera's username and password again",
            ));
        }
        // Clients that do not know it (older desktops and portals) keep it.
        if params.get("always_decode").is_none() {
            cam.always_decode = old.always_decode.clone();
        }
        validate_always_decode(&cam).map_err(RpcError::invalid_params)?;
        // A client that does not know privacy masks never removes them.
        if params.get("privacy_masks").is_none() {
            cam.privacy_masks = old.privacy_masks.clone();
        }
        validate_privacy_masks(&cam).map_err(RpcError::invalid_params)?;
        let masks_changed = cam.privacy_masks != old.privacy_masks;
        if masks_changed {
            tracing::info!(cam_id = %cam.id, masks = cam.privacy_masks.len(), "Privacy masks changed");
        }
        // The certificate pin changes only on first use and through
        // `camera.certificate.reset` / `.accept`, never with an edit (a dialog
        // opened before the first connection would erase it); a camera moved
        // to another address starts without one (`camera_tls::sync` drops a
        // first-use pin not saved yet when it takes the new address, in the
        // same step). Clients that do not know the skip option keep it.
        let same_endpoint =
            crate::camera_tls::endpoint(&old.url) == crate::camera_tls::endpoint(&cam.url);
        cam.tls.pinned_sha256 = if same_endpoint {
            old.tls.pinned_sha256.clone()
        } else {
            None
        };
        if params.at("tls").get("skip_check").is_none() {
            cam.tls.skip_check = old.tls.skip_check;
        }
        let mut pipeline_config = cam.clone();
        pipeline_config.recording.mode = old.recording.mode;
        pipeline_config
            .recording
            .weekly_rules
            .clone_from(&old.recording.weekly_rules);
        pipeline_config.recording.event_pre_sec = old.recording.event_pre_sec;
        pipeline_config.recording.event_post_sec = old.recording.event_post_sec;
        pipeline_config.recording.non_event_keep_hours = old.recording.non_event_keep_hours;
        // Motion settings are picked up by motion detection's own check every
        // second, and the wall position is the UI's: neither needs the
        // camera's connection and recording restarted.
        pipeline_config.motion = old.motion.clone();
        pipeline_config.wall_position = old.wall_position.clone();
        // Always-on decoding follows within a second (`reconcile_always_decoders`):
        // the camera's connection and recording go on.
        pipeline_config.always_decode = old.always_decode.clone();
        // Following the camera's address is the search's business, never the
        // connection's.
        pipeline_config.auto_follow_ip = old.auto_follow_ip;
        if pipeline_config == *old {
            // A policy-only edit needs the scheduler, not a new connection.
            // Persist first so a failed Save leaves memory and ingest alone.
            let mut next = st.config.clone();
            if let Some(slot) = next.cameras.get_mut(idx) {
                *slot = cam.clone();
            }
            next.save(&st.config_path)
                .map_err(|e| RpcError::internal(e.to_string()))?;
            st.config = next;
            crate::camera_tls::sync(&cam);
            st.reconcile_recording_policies();
            return serde_json::to_value(&cam).map_err(|e| RpcError::internal(e.to_string()));
        }
        tracing::info!(cam_id = %cam.id, name = %cam.name, "Camera updated");
        st.stop_supervisor(&cam.id);
        st.clear_live_stream(&cam.id);
        if let Some(slot) = st.config.cameras.get_mut(idx) {
            *slot = cam.clone();
        }
        st.spawn_supervisor(&cam);
        if masks_changed {
            // A native view that reads the camera on a connection of its own
            // would go on showing it as before: the desktop attaches again.
            self.viewer_manager.detach_camera(&cam.id);
        }
        st.save_config()
            .map_err(|e| RpcError::internal(e.to_string()))?;
        serde_json::to_value(&cam).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// `{"id"}` → the camera's certificate trust now: `pinned_sha256` (or
    /// null), `rejected_sha256` (the certificate last refused because it is
    /// not the pinned one, or null) and `skip_check`.
    async fn camera_certificate_status(&self, params: &Value) -> Result<Value, RpcError> {
        let id = required_camera_id(params)?;
        let st = self.state.read().await;
        if !st
            .config
            .cameras
            .iter()
            .chain(&st.config.cameras_over_limit)
            .any(|c| c.id == id)
        {
            return Err(RpcError::invalid_params("Camera not found"));
        }
        to_value(&crate::camera_tls::status(&id))
    }

    /// `{"id"}`: the camera's security check (`camera_security`), built from
    /// what the recorder already knows: no network I/O, answered at once.
    async fn camera_security_report(&self, params: &Value) -> Result<Value, RpcError> {
        let id = required_camera_id(params)?;
        let (camera, security) = {
            let st = self.state.read().await;
            let camera = st
                .config
                .cameras
                .iter()
                .chain(&st.config.cameras_over_limit)
                .find(|c| c.id == id)
                .cloned()
                .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
            (camera, Arc::clone(&st.security))
        };
        to_value(&security.report(&camera, crate::events::now_ms()))
    }

    /// `{}`: every camera's security check, by camera id.
    async fn camera_security_report_all(&self) -> Result<Value, RpcError> {
        let (cameras, security) = {
            let st = self.state.read().await;
            (st.config.cameras.clone(), Arc::clone(&st.security))
        };
        to_value(&security.reports(&cameras, crate::events::now_ms()))
    }

    /// `{"id"?}`: start a re-check of one camera or all in the background;
    /// answers `{"started", "retry_after_secs"}` at once.
    async fn camera_security_refresh(&self, params: &Value) -> Result<Value, RpcError> {
        let only = params.at("id").as_str().map(str::to_owned);
        let security = {
            let st = self.state.read().await;
            if let Some(id) = &only {
                if !st.config.cameras.iter().any(|c| &c.id == id) {
                    return Err(RpcError::invalid_params("Camera not found"));
                }
            }
            Arc::clone(&st.security)
        };
        to_value(&security.refresh(Arc::clone(&self.state), only))
    }

    /// `{"id"}`: forget the pinned certificate; the camera reconnects and
    /// pins the one it presents then.
    async fn camera_certificate_reset(&self, params: &Value) -> Result<Value, RpcError> {
        let id = required_camera_id(params)?;
        let mut st = self.state.write().await;
        set_certificate_pin(&mut st, &id, None)
    }

    /// `{"id", "sha256"}`: pin the certificate the camera was last refused
    /// for (`camera.certificate.status`'s `rejected_sha256`), and reconnect.
    /// Only that one: a fingerprint the camera no longer presents is refused.
    async fn camera_certificate_accept(&self, params: &Value) -> Result<Value, RpcError> {
        let id = required_camera_id(params)?;
        let sha256 = params
            .at("sha256")
            .as_str()
            .and_then(crate::camera_tls::normalize_fingerprint)
            .ok_or_else(|| RpcError::invalid_params("'sha256' must be a SHA-256 fingerprint"))?;
        let mut st = self.state.write().await;
        set_certificate_pin(&mut st, &id, Some(sha256))
    }

    /// Legacy main/sub switch; `camera.set_stream` also selects listed streams.
    async fn camera_set_quality(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .at("id")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?;
        let selector = if params.at("sub").as_bool().unwrap_or(false) {
            nw_core::camera::SUB_STREAM
        } else {
            nw_core::camera::MAIN_STREAM
        };

        let mut st = self.state.write().await;
        st.set_live_stream(id, selector)
            .map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(json!({ "ok": true }))
    }

    /// Live-view stream for one camera: `{"id", "stream"}` where `stream` is
    /// `"main"`, `"sub"` or a stream id from the camera's `streams`.
    async fn camera_set_stream(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .at("id")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?;
        let stream = params
            .at("stream")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'stream'"))?;

        let mut st = self.state.write().await;
        let known = st
            .config
            .cameras
            .iter()
            .find(|c| c.id == id)
            .ok_or_else(|| RpcError::invalid_params("Camera not found"))?
            .stream_url(stream)
            .is_some();
        if !known {
            return Err(RpcError::invalid_params("Unknown stream"));
        }
        st.set_live_stream(id, stream)
            .map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(json!({ "ok": true }))
    }

    /// A desktop UI's view lease: `{"client_id", "camera_ids", "ttl_ms"?,
    /// "audio_camera_id"?}`. Exactly these cameras are decoded for it until
    /// the lease lapses (default 10 s, renewed by calling again); `[]` shows
    /// none. `audio_camera_id` (or null / absent: none) is the camera to hear
    /// live on this computer's audio output, for as long as the lease.
    async fn view_update(&self, params: &Value) -> Result<Value, RpcError> {
        let client_id = view_client_id(params)?;
        let cameras = params
            .at("camera_ids")
            .as_array()
            .ok_or_else(|| RpcError::invalid_params("Missing 'camera_ids'"))?
            .iter()
            .map(|id| id.as_str().map(str::to_owned))
            .collect::<Option<std::collections::HashSet<_>>>()
            .ok_or_else(|| RpcError::invalid_params("'camera_ids' must be strings"))?;
        let ttl = std::time::Duration::from_millis(
            params
                .at("ttl_ms")
                .as_u64()
                .unwrap_or(VIEW_LEASE_DEFAULT_MS)
                .clamp(VIEW_LEASE_MIN_MS, VIEW_LEASE_MAX_MS),
        );
        let listen = match &params.at("audio_camera_id") {
            Value::Null => None,
            Value::String(id) if !id.is_empty() => Some(id.clone()),
            _ => {
                return Err(RpcError::invalid_params(
                    "'audio_camera_id' must be a string",
                ))
            }
        };
        let mut st = self.state.write().await;
        st.set_view_demand(&client_id, cameras, ttl);
        st.set_listen(&client_id, listen, ttl);
        Ok(json!({ "decoding": st.active_views(), "listening": st.listening() }))
    }

    /// The desktop UI shows no cameras any more: release its lease and any
    /// native sessions it attached.
    async fn view_release(&self, params: &Value) -> Result<Value, RpcError> {
        let client_id = view_client_id(params)?;
        self.state.write().await.release_view_demand(&client_id);
        let detached = self.viewer_manager.detach_owner(&client_id);
        Ok(json!({ "released": true, "native_sessions": detached }))
    }

    async fn config_get(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        let cfg = &st.config;
        Ok(json!({
            "site_name": cfg.site_name,
            // The setting ("": the system time zone) and, read-only, the zone
            // local times follow now: what clients show and convert with.
            "timezone": cfg.timezone.clone().unwrap_or_default(),
            "timezone_effective": crate::local_time::effective(),
            "wall": {
                "rows": cfg.wall.rows,
                "cols": cfg.wall.cols,
                "auto_fit": cfg.wall.auto_fit,
                "page_interval_sec": cfg.wall.page_interval_sec,
            },
            "ui": {
                "theme": cfg.ui.theme,
                "fullscreen": cfg.ui.fullscreen,
                "fullscreen_status": cfg.ui.fullscreen_status,
                "fullscreen_status_opacity": cfg.ui.fullscreen_status_opacity,
                "preview_fps": cfg.ui.preview_fps,
                "wall_drawings": cfg.ui.wall_drawings,
                "show_counts": cfg.ui.show_counts,
                "show_tile_info": cfg.ui.show_tile_info,
                "smartv_large": cfg.ui.smartv_large,
                "tile_plugins": cfg.ui.tile_plugins,
                "drawings_on_analysed": cfg.ui.drawings_on_analysed,
            },
            "recording": {
                "storage_path": cfg.recording.storage_path,
                "segment_minutes": cfg.recording.segment_minutes,
                "pre_buffer_sec": cfg.recording.pre_buffer_sec,
                "local_all_cameras": cfg.recording.local_all_cameras,
                "disk_threshold_percent": cfg.recording.disk_threshold_percent,
                "archive": cfg.recording.archive,
                "failover_path": cfg.recording.failover_path.clone().unwrap_or_default(),
                "extra_storage_paths": cfg.recording.extra_storage_paths,
                "retention_target": {
                    "days": cfg.recording.retention_target.days,
                    "cameras": cfg.recording.retention_target.cameras,
                },
            },
            "debug": {
                "gst_log": cfg.debug.gst_log,
                "extended": cfg.debug.extended,
                "log_path": crate::logging::debug_log_path(),
            },
            "video": {
                "decoder": cfg.video.decoder.id(),
            },
            "events": {
                "retention_days": cfg.events.retention_days,
                "push_port": cfg.events.push_port,
                "draw_box": cfg.events.draw_box,
                "crop_to_object": cfg.events.crop_to_object,
            },
            "exports": {
                "keep_days": cfg.exports.keep_days,
                "watermark": cfg.exports.watermark,
            },
            "web_portal": {
                "add_usb_cameras": cfg.web_portal.add_usb_cameras,
            },
            "audit": {
                "retention_days": cfg.audit.retention_days,
            },
            "desktop": cfg.desktop,
        }))
    }

    async fn config_set(&self, params: &Value) -> Result<Value, RpcError> {
        let (restart, debug) = {
            let mut st = self.state.write().await;
            let before = st.config.video.decoder;
            st.update_config_settings(params)
                .map_err(|e| RpcError::internal(e.to_string()))?;
            (
                crate::pipeline::hwaccel::needs_restart(before, st.config.video.decoder),
                st.config.debug.clone(),
            )
        };
        // Extended debug logging switches at once.
        crate::logging::apply(&debug);
        tracing::debug!("Config saved via config.set");
        if !restart {
            return Ok(json!({ "ok": true }));
        }
        // The decoder choice changes GStreamer's process-wide registry, which
        // cannot be undone: stop gracefully and start again in place, after
        // this answer is sent. Without a shutdown channel (the web portal's
        // handler), it applies at the next start.
        let Some(shutdown) = self.shutdown.clone() else {
            return Ok(json!({ "ok": true, "restart_required": true }));
        };
        tracing::info!("Video decoder choice changed; restarting the backend to apply it");
        crate::runtime::request_restart();
        tokio::spawn(async move {
            tokio::time::sleep(SHUTDOWN_REPLY_GRACE).await;
            let _ = shutdown.send(());
        });
        Ok(json!({ "ok": true, "restarting": true }))
    }

    async fn license_status(&self) -> Result<Value, RpcError> {
        Ok(self.state.read().await.license_status())
    }

    /// Ask the license portal now whether this license changed (an upgrade);
    /// `license.status` with `updated`.
    async fn license_check(&self) -> Result<Value, RpcError> {
        let portal = crate::license::activate::DEFAULT_PORTAL_URL;
        let updated = crate::license::checkin::check(&self.state, portal)
            .await
            .map_err(license_refused)?;
        let mut status = self.state.read().await.license_status();
        status.set("updated", json!(updated));
        Ok(status)
    }

    async fn license_machine_id(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        let machine = st
            .license
            .machine_id()
            .ok_or_else(|| license_refused(LICENSE_NOT_READY.into()))?;
        Ok(json!({ "machine_id": machine.display(), "canonical": machine.canonical() }))
    }

    /// Exchange an activation key for a license with the license portal.
    /// The request runs on its own task within a strict timeout, without the
    /// recorder's state held: cameras carry on whatever the network does.
    async fn license_activate_online(&self, params: &Value) -> Result<Value, RpcError> {
        use crate::license::activate;
        let key = activate::clean_key(params.at("key").as_str().unwrap_or_default())
            .map_err(RpcError::invalid_params)?;
        let portal_url = params
            .at("portal_url")
            .as_str()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(activate::DEFAULT_PORTAL_URL)
            .to_owned();
        activate::endpoint(&portal_url).map_err(RpcError::invalid_params)?;
        let machine_id = {
            let st = self.state.read().await;
            st.license.machine_id().map(|machine| machine.display())
        }
        .ok_or_else(|| license_refused(LICENSE_NOT_READY.into()))?;
        let request = activate::Request {
            key,
            machine_id,
            portal_url,
        };
        let token = activate::fetch_token(request, activate::ACTIVATION_TIMEOUT)
            .await
            .map_err(license_refused)?;
        self.install_license(&token).await
    }

    /// Install a license token pasted or read from a `.nwlic` file.
    async fn license_import_token(&self, params: &Value) -> Result<Value, RpcError> {
        let token = params
            .at("token")
            .as_str()
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| RpcError::invalid_params("Paste a license, or choose a .nwlic file."))?
            .to_owned();
        self.install_license(&token).await
    }

    async fn install_license(&self, token: &str) -> Result<Value, RpcError> {
        let mut st = self.state.write().await;
        // Held cameras run again within the new limit.
        st.use_license(token).map_err(license_refused)?;
        Ok(st.license_status())
    }

    /// Delete the license. New cameras are limited to the Free tier again;
    /// no camera is stopped by this (an ended trial still counts).
    async fn license_remove(&self) -> Result<Value, RpcError> {
        let mut st = self.state.write().await;
        st.license.remove().map_err(license_refused)?;
        Ok(st.license_status())
    }

    /// Force an atomic re-save of the current in-memory config to disk.
    /// Auto-save already runs on every mutation; this exposes an explicit
    /// "flush" the UI can invoke (e.g. Ctrl+S) without changing any values.
    async fn config_save(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        st.save_config()
            .map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(json!({ "ok": true }))
    }

    async fn stats_get_performance(&self) -> Result<Value, RpcError> {
        let snap = self.stats.snapshot();
        let (hwaccel, views, mut streams, plugin_consumers, combined) = {
            let st = self.state.read().await;
            (
                st.hwaccel,
                st.active_views(),
                st.streams.diagnostics(&st.config.cameras),
                st.plugins
                    .stream_consumers(&st.config.plugins, &st.config.cameras),
                st.restream.uses(),
            )
        };
        let mut value =
            serde_json::to_value(snap).map_err(|e| RpcError::internal(e.to_string()))?;
        value.set("video_acceleration", acceleration_json(hwaccel));
        // Additive runtime details, like desktop_decoders below. Keep the
        // shared snapshot's existing Rust construction contract compatible
        // with external extensions as well as older JSON consumers.
        // Analytics processes own their decoding; only desktop views decode here.
        value.set(
            "desktop_decoders",
            json!(views + self.viewer_manager.session_count()),
        );
        crate::streams::diagnostics::with_plugins(&mut streams, &plugin_consumers);
        crate::streams::diagnostics::with_combined(&mut streams, &combined);
        value.set(
            "stream_connections",
            serde_json::to_value(streams).map_err(|e| RpcError::internal(e.to_string()))?,
        );
        // Per binding (with the camera's local id) for the desktop; the rows carry them per stream.
        value.set(
            "plugin_stream_consumers",
            serde_json::to_value(plugin_consumers)
                .map_err(|e| RpcError::internal(e.to_string()))?,
        );
        // Disk maintenance (Windows defragmentation, Linux RAID checks,
        // scrubs, trims, indexing) that can reach a recording drive, running
        // or scheduled: a cached finding, absent when there is none.
        if let Some(status) = crate::disk_optimization::status_json() {
            value.set("disk_optimization", status);
        }
        Ok(value)
    }

    /// `stats.stream_health`: each camera's stream health check, from what its
    /// open connections already measured. A request of its own, for the pages
    /// that show it: `stats.get_performance` is read every few seconds by the
    /// window and the tray. Worked out off the state lock.
    async fn stats_stream_health(&self) -> Result<Value, RpcError> {
        let (hubs, cameras, viewed, record_all) = {
            let st = self.state.read().await;
            (
                Arc::clone(&st.streams),
                st.config.cameras.clone(),
                st.viewed_cameras().len(),
                st.config.recording.local_all_cameras,
            )
        };
        let rows = hubs.diagnostics(&cameras);
        let health = hubs.health(&cameras, &rows, viewed, record_all);
        Ok(json!({ "stream_health": health }))
    }

    async fn camera_set_positions(&self, params: &Value) -> Result<Value, RpcError> {
        let entries = params
            .as_array()
            .ok_or_else(|| RpcError::invalid_params("Expected array"))?;
        let mut st = self.state.write().await;
        for entry in entries {
            let id = entry
                .at("id")
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("Missing 'id' in entry"))?;
            if let Some(cam) = st.config.cameras.iter_mut().find(|c| c.id == id) {
                let wp = &entry.at("wall_position");
                if wp.is_object() {
                    let field = |key: &str, default: u32| {
                        wp[key]
                            .as_u64()
                            .and_then(|v| u32::try_from(v).ok())
                            .unwrap_or(default)
                    };
                    let span = |key: &str| field(key, 1).clamp(1, WallPosition::MAX_SPAN);
                    cam.wall_position = Some(WallPosition {
                        page: field("page", 0),
                        row: field("row", 0),
                        col: field("col", 0),
                        row_span: span("row_span"),
                        col_span: span("col_span"),
                    });
                }
            }
        }
        st.save_config()
            .map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(json!({ "ok": true }))
    }
}

/// `camera.discovery.*`: search the network for cameras and add one.
///
/// `_portal: true` marks a request from the web portal (set by
/// `remote_config`): searches stay inside private networks and stream URLs
/// are left out of answers.
///
/// `camera.discovery.ip_fix*` (changing a wrong-subnet camera's address)
/// is for this recorder's own desktop only: never the web portal (which
/// does not forward it either), an assistant or another computer. Like every
/// unlisted method it needs an administrator when sign-in is on
/// (`accounts::access`).
impl RpcHandler {
    async fn discovery_dispatch(
        &self,
        method: &str,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        let from_portal = params.at("_portal").as_bool().unwrap_or(false);
        if method.starts_with("camera.discovery.ip_fix") && !local_desktop(caller, from_portal) {
            tracing::info!(method = %method, source = %caller.source, "Refused: camera address change from outside this recorder's desktop");
            return Err(RpcError {
                code: NOT_ALLOWED as i32,
                message: discovery::ip_fix::LOCAL_ONLY.into(),
                data: None,
            });
        }
        let text = |key: &str| {
            params[key]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        let required = |key: &str| {
            text(key).ok_or_else(|| RpcError::invalid_params(format!("Missing '{key}'")))
        };
        let failed = |e: discovery::DiscoveryError| RpcError::invalid_params(e.0);
        match method {
            "camera.discovery.interfaces" => Ok(json!({
                "protocol_version": nw_core::camera_discovery::DISCOVERY_PROTOCOL_VERSION,
                "interfaces": discovery::net::interfaces(),
            })),
            "camera.discovery.start" => {
                let scope = match text("scope").unwrap_or("current") {
                    "current" => discovery::Scope::Current,
                    "interface" => discovery::Scope::Interface(required("interface")?.to_owned()),
                    "cidr" => discovery::Scope::Cidr(required("cidr")?.to_owned()),
                    _ => {
                        return Err(RpcError::invalid_params(
                            "scope must be current, interface or cidr",
                        ))
                    }
                };
                let started = self.discovery.start(scope, from_portal).map_err(failed)?;
                to_value(&started)
            }
            "camera.discovery.results" => {
                let cameras = self.state.read().await.config.cameras.clone();
                let results = self
                    .discovery
                    .results(required("scan_id")?, &cameras)
                    .map_err(failed)?;
                to_value(&results)
            }
            "camera.discovery.cancel" => {
                self.discovery
                    .cancel(required("scan_id")?)
                    .map_err(failed)?;
                Ok(json!({ "cancelled": true }))
            }
            "camera.discovery.lookup" => {
                let port = match params.get("port") {
                    None | Some(Value::Null) => None,
                    Some(port) => Some(
                        port.as_u64()
                            .and_then(|p| u16::try_from(p).ok())
                            .filter(|p| *p > 0)
                            .ok_or_else(|| RpcError::invalid_params("port must be 1 to 65535"))?,
                    ),
                };
                let cameras = self.state.read().await.config.cameras.clone();
                let candidate = self
                    .discovery
                    .lookup(required("address")?, port, from_portal, &cameras)
                    .await
                    .map_err(failed)?;
                Ok(json!({ "candidate": candidate }))
            }
            "camera.discovery.profiles" => {
                let candidate_id = required("candidate_id")?;
                let address = self
                    .discovery
                    .candidate_address(candidate_id)
                    .map_err(failed)?;
                let credentials = self.device_login(params, &address, from_portal).await?;
                let cameras = self.state.read().await.config.cameras.clone();
                let (candidate, streams, main, sub) = self
                    .discovery
                    .profiles(candidate_id, credentials, !from_portal, &cameras)
                    .await
                    .map_err(failed)?;
                Ok(json!({
                    "candidate": candidate,
                    "streams": streams,
                    "main_stream_id": main,
                    "sub_stream_id": sub,
                }))
            }
            "camera.discovery.test" => {
                let (url, username, password_b64) = self
                    .discovery
                    .stream_for_test(required("candidate_id")?, required("stream_id")?)
                    .map_err(failed)?;
                // Reachable from the web portal: never decodes.
                self.test_stream(&url, username.as_deref(), password_b64.as_deref(), false)
                    .await
            }
            // Finding a typed-in camera's streams (the job keeps the
            // credentials; replies never carry them). From the web portal,
            // only at an address inside a private network.
            "camera.discovery.detect" => {
                let port = optional_port(params)?;
                let address = required("address")?;
                let credentials = self.device_login(params, address, from_portal).await?;
                let cameras = self.state.read().await.config.cameras.clone();
                let request = discovery::detect::DetectRequest {
                    address: address.to_owned(),
                    port,
                    credentials,
                    from_portal,
                };
                let status = self
                    .discovery
                    .detect_start(request, &cameras)
                    .await
                    .map_err(failed)?;
                to_value(&status)
            }
            "camera.discovery.detect_status" => {
                let cameras = self.state.read().await.config.cameras.clone();
                let status = self
                    .discovery
                    .detect_status(required("detect_id")?, &cameras)
                    .map_err(failed)?;
                to_value(&status)
            }
            "camera.discovery.detect_cancel" => {
                self.discovery
                    .detect_cancel(required("detect_id")?)
                    .map_err(failed)?;
                Ok(json!({ "cancelled": true }))
            }
            "camera.discovery.ip_fix_plan" => {
                let cameras = self.state.read().await.config.cameras.clone();
                let plan = self
                    .discovery
                    .ip_fix_plan(required("candidate_id")?, &cameras)
                    .await
                    .map_err(failed)?;
                to_value(&plan)
            }
            "camera.discovery.ip_fix" => {
                let address = |key: &str| -> Result<Option<std::net::Ipv4Addr>, RpcError> {
                    text(key)
                        .map(|a| {
                            a.parse().map_err(|_| {
                                RpcError::invalid_params(format!("'{key}' is not an IPv4 address"))
                            })
                        })
                        .transpose()
                };
                let mode = match text("mode").unwrap_or("static") {
                    "static" => nw_core::camera_discovery::IpFixMode::Static,
                    "dhcp" => nw_core::camera_discovery::IpFixMode::Dhcp,
                    _ => return Err(RpcError::invalid_params("mode must be static or dhcp")),
                };
                let request = discovery::ip_fix::IpFixRequest {
                    candidate_id: required("candidate_id")?.to_owned(),
                    confirm_mac: required("confirm_mac")?.to_owned(),
                    mode,
                    address: address("address")?,
                    subnet_mask: address("subnet_mask")?,
                    gateway: address("gateway")?,
                    credentials: discovery::onvif::Credentials {
                        username: text("username").unwrap_or("admin").to_owned(),
                        password: decode_password(params.at("password_b64").as_str()),
                        allow_password_text: false,
                    },
                };
                let cameras = self.state.read().await.config.cameras.clone();
                let status = self
                    .discovery
                    .ip_fix_start(request, &cameras)
                    .map_err(failed)?;
                to_value(&status)
            }
            "camera.discovery.ip_fix_status" => {
                let status = self
                    .discovery
                    .ip_fix_status(required("fix_id")?)
                    .map_err(failed)?;
                to_value(&status)
            }
            "camera.discovery.ip_fix_cancel" => {
                self.discovery
                    .ip_fix_cancel(required("fix_id")?)
                    .map_err(failed)?;
                Ok(json!({ "cancelled": true }))
            }
            "camera.discovery.add" => {
                let candidate_id = required("candidate_id")?;
                let mut camera = self
                    .discovery
                    .build_camera(
                        candidate_id,
                        required("main_stream_id")?,
                        text("sub_stream_id"),
                        text("name"),
                    )
                    .map_err(failed)?;
                camera.recording.local.enabled = params.at("record").as_bool().unwrap_or(true);
                let added = self.add_camera(camera).await?;
                self.discovery.forget_credentials(candidate_id);
                Ok(added)
            }
            _ => Err(RpcError::method_not_found()),
        }
    }
}

/// `camera.setup.*`: turn a camera's local RTSP (and ONVIF) on with its own
/// sign-in (Reolink, EZVIZ), after the operator confirmed it in the Add
/// Camera dialog. A background job like `camera.discovery.detect`: `start`
/// returns at once, `status` is polled, `cancel` stops it.
///
/// Desktop only: not under `camera.discovery.` (which the web portal may
/// call), so neither the portal nor an assistant relays it, and a request
/// marked as the portal's is refused here too. An administrator's (the rule
/// for unlisted methods). `start` needs `confirmed: true`: nothing on a
/// camera is changed without the operator's say-so.
impl RpcHandler {
    async fn setup_dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        if params.at("_portal").as_bool().unwrap_or(false) {
            return Err(RpcError::invalid_params(
                "Turning a camera's RTSP on is only possible from the desktop app.",
            ));
        }
        let required = |key: &str| {
            params[key]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| RpcError::invalid_params(format!("Missing '{key}'")))
        };
        let failed = |e: discovery::DiscoveryError| RpcError::invalid_params(e.0);
        match method {
            "camera.setup.start" => {
                if params.at("confirmed").as_bool() != Some(true) {
                    return Err(RpcError::invalid_params(
                        "Turning RTSP on changes the camera's settings: confirm it first.",
                    ));
                }
                let kind = discovery::setup::SetupKind::from_id(required("brand")?)
                    .ok_or_else(|| RpcError::invalid_params("brand must be reolink or ezviz"))?;
                let address = required("address")?;
                let credentials = self.device_login(params, address, false).await?;
                let request = discovery::setup::SetupRequest {
                    address: address.to_owned(),
                    kind,
                    credentials,
                    allow_http: params.at("allow_password_text").as_bool() == Some(true),
                };
                let status = self.discovery.setup_start(request).await.map_err(failed)?;
                to_value(&status)
            }
            "camera.setup.status" => {
                let status = self
                    .discovery
                    .setup_status(required("setup_id")?)
                    .map_err(failed)?;
                to_value(&status)
            }
            "camera.setup.cancel" => {
                self.discovery
                    .setup_cancel(required("setup_id")?)
                    .map_err(failed)?;
                Ok(json!({ "cancelled": true }))
            }
            _ => Err(RpcError::method_not_found()),
        }
    }
}

/// A request made on this recorder's own desktop: not the web portal, not an
/// assistant, not another computer (its audit source is empty only for this
/// computer).
fn local_desktop(caller: &Caller, from_portal: bool) -> bool {
    !from_portal
        && caller.source.is_empty()
        && caller.label.is_none()
        && !caller.actor.starts_with("portal")
}

/// An optional `port` parameter: absent or null, else 1 to 65535.
fn optional_port(params: &Value) -> Result<Option<u16>, RpcError> {
    match params.get("port") {
        None | Some(Value::Null) => Ok(None),
        Some(port) => port
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params("port must be 1 to 65535")),
    }
}

/// `camera.local_devices`' answer: each device, with the id of the camera
/// already reading it (its main, sub or any listed stream), if any.
fn local_devices_json(
    devices: &[pipeline::local_cameras::LocalCamera],
    cameras: &[CameraConfig],
) -> Value {
    use pipeline::capture::capture_device;
    let devices: Vec<Value> = devices
        .iter()
        .map(|device| {
            let added = capture_device(&device.url).and_then(|wanted| {
                cameras.iter().find(|camera| {
                    std::iter::once(camera.url.as_str())
                        .chain(camera.sub_url.as_deref())
                        .chain(camera.streams.iter().map(|stream| stream.url.as_str()))
                        .filter_map(capture_device)
                        .any(|used| used.same_device(&wanted))
                })
            });
            json!({
                "name": device.name,
                "url": device.url,
                "api": device.api,
                "camera_id": added.map(|camera| camera.id.clone()),
            })
        })
        .collect();
    json!({ "devices": devices })
}

/// What a failed camera test tells the operator: a refused password in plain
/// words (GStreamer says "Unauthorized: ../gst/rtsp/gstrtspsrc.c(7071): …").
fn test_failure_message(error: String) -> String {
    let lower = error.to_ascii_lowercase();
    if crate::camera_tls::certificate_changed(&error) {
        crate::camera_tls::CERTIFICATE_CHANGED_MESSAGE.into()
    } else if pipeline::supervisor::refused_credentials(&error) {
        "The camera refused the username or password. Check them and try again.".into()
    } else if lower.contains("failed to connect")
        || lower.contains("could not open resource for reading and writing")
        || lower.contains("connection refused")
    {
        "Nothing answered at that address. Check the camera's address and port, and that it is switched on and on this network.".into()
    } else {
        error
    }
}

/// Save `pinned` as the camera's certificate pin (`None`: reset it) and
/// reconnect the camera. A pin is taken only if it is the certificate the
/// camera was last refused for, checked in the same step as it is pinned.
fn set_certificate_pin(
    st: &mut AppState,
    id: &str,
    pinned: Option<String>,
) -> Result<Value, RpcError> {
    let config = &mut st.config;
    let camera = config
        .cameras
        .iter_mut()
        .chain(config.cameras_over_limit.iter_mut())
        .find(|c| c.id == id)
        .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
    match &pinned {
        Some(sha256) => {
            if !crate::camera_tls::accept_rejected(id, sha256) {
                return Err(RpcError::invalid_params(
                    "The camera is not presenting this certificate now. Close the camera settings, open them again and review the certificate shown.",
                ));
            }
            tracing::info!(cam_id = %id, sha256 = %sha256, "Camera certificate accepted and pinned");
        }
        None => {
            tracing::info!(cam_id = %id, "Camera certificate pin reset");
            crate::camera_tls::reset(id);
        }
    }
    camera.tls.pinned_sha256 = pinned;
    let camera = camera.clone();
    st.save_config()
        .map_err(|e| RpcError::internal(e.to_string()))?;
    // A running camera connects again at once, with the new trust.
    if st.config.cameras.iter().any(|c| c.id == id) {
        st.stop_supervisor(&camera.id);
        st.clear_live_stream(&camera.id);
        st.spawn_supervisor(&camera);
    }
    to_value(&crate::camera_tls::status(id))
}

fn required_camera_id(params: &Value) -> Result<String, RpcError> {
    params
        .at("id")
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|e| RpcError::internal(e.to_string()))
}

fn decode_password(password_b64: Option<&str>) -> String {
    use base64::Engine as _;
    password_b64
        .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

pub fn acceleration_json(kind: crate::pipeline::hwaccel::HwAccelKind) -> Value {
    use crate::pipeline::hwaccel;
    let mut value = acceleration_value(
        kind,
        hwaccel::live_view_block_reason(),
        hwaccel::waiting_for_gpu_access(),
        hwaccel::missing_driver(),
    );
    add_decoder_choice(&mut value);
    value
}

/// `video_acceleration` from what the probe found: the decoder in use and,
/// when that is the CPU although a graphics card is there, why (`reason`,
/// with a stable `reason_code`). A missing driver also names the card and
/// the packages that bring the driver (additive: older UIs show `reason`).
fn acceleration_value(
    kind: crate::pipeline::hwaccel::HwAccelKind,
    live_view_blocked: Option<&str>,
    gpu_pending: bool,
    missing_driver: Option<&crate::pipeline::decoder_driver::MissingDriver>,
) -> Value {
    if let Some(reason) = live_view_blocked {
        return json!({
            "kind": "blocked",
            "label": "Live view blocked — update GStreamer",
            "hardware": false,
            "available": false,
            "reason": reason,
        });
    }
    let mut value = json!({
        "kind": kind.wire_kind(),
        "label": kind.to_string(),
        "hardware": kind.is_hardware(),
        "available": true,
    });
    if kind.is_hardware() {
        return value;
    }
    if gpu_pending {
        value.set(
            "reason",
            json!(crate::pipeline::hwaccel::GPU_NOT_ACCESSIBLE),
        );
        value.set("reason_code", json!("GPU_NOT_ACCESSIBLE"));
    } else if let Some(missing) = missing_driver {
        value.set("reason", json!(missing.reason));
        value.set("reason_code", json!(missing.reason_code));
        value.set("cause", json!(missing.cause.id()));
        value.set(
            "gpu",
            json!({
                "vendor": missing.vendor.name(),
                "kernel_driver": missing.kernel_driver,
                "render_node": missing.render_node.display().to_string(),
                "va_driver": missing.va_driver,
            }),
        );
        value.set(
            "suggested_packages",
            json!({
                "deb": missing.packages.deb,
                "rpm": missing.packages.rpm,
                "arch": missing.packages.arch,
            }),
        );
    }
    value
}

/// The decoder choice (`video.decoder`) this backend applied when it started
/// and the hardware decoders Settings can offer (additive fields).
fn add_decoder_choice(value: &mut Value) {
    use crate::pipeline::hwaccel;
    value.set(
        "decoder_preference",
        json!(hwaccel::applied_preference().unwrap_or_default().id()),
    );
    value.set(
        "available_decoders",
        hwaccel::available_decoders()
            .iter()
            .map(|family| json!({ "id": family.preference().id(), "label": family.label() }))
            .collect(),
    );
    if let Some(warning) = hwaccel::preference_warning() {
        value.set("decoder_preference_warning", json!(warning));
    }
}

/// `always_decode`: streams of this camera, each once, at most one per stream.
/// The user a request's export or snapshot watermark names
/// ([`crate::export::watermark::USER_PARAM`]): what a client sent there is
/// always removed; `user`, the signed-in user, is set for the requests that
/// make a watermarked file or picture.
fn name_watermark_user(method: &str, params: Option<&mut Value>, user: Option<&str>) {
    let Some(params) = params.and_then(Value::as_object_mut) else {
        return;
    };
    params.remove(crate::export::watermark::USER_PARAM);
    if let Some(user) = user.filter(|_| {
        matches!(
            method,
            "export.start" | "export.pack_start" | "snapshot.capture"
        )
    }) {
        params.insert(crate::export::watermark::USER_PARAM.to_owned(), json!(user));
    }
}

fn validate_always_decode(camera: &CameraConfig) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    if camera.always_decode.len() > 16 {
        return Err("Choose at most 16 streams to decode all the time".into());
    }
    for selector in &camera.always_decode {
        if selector.is_empty() || selector.len() > 64 || camera.stream_url(selector).is_none() {
            return Err(format!("\"{selector}\" is not a stream of this camera"));
        }
        if !seen.insert(selector) {
            return Err(format!("\"{selector}\" is listed twice"));
        }
    }
    Ok(())
}

/// `privacy_masks`: valid shapes ([`nw_core::privacy::validate_privacy_masks`]),
/// and only on a camera whose every stream goes through a shared connection,
/// the one place masks are applied (a local device does not).
fn validate_privacy_masks(camera: &CameraConfig) -> Result<(), String> {
    nw_core::privacy::validate_privacy_masks(&camera.privacy_masks)?;
    if !camera.is_masked() {
        return Ok(());
    }
    let unmaskable = camera.stream_options().into_iter().any(|stream| {
        let mut source = camera.clone();
        source.url = stream.url;
        !crate::streams::shareable(&source)
    });
    if unmaskable {
        return Err(
            "Privacy masks need a network camera stream (RTSP, RTMP, HTTP MJPEG) or a video file; \
             this camera's source cannot be masked"
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    include!("access_tests.rs");
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::{json, Value};
    use tokio::sync::RwLock;

    use crate::app_state::AppState;
    use crate::config::AppConfig;
    use crate::ipc::handler::{name_watermark_user, IpcTransport, RpcHandler};
    use crate::pipeline::hwaccel::HwAccelKind;
    use crate::stats::test_support::{StaticCameras, StaticGpu, StaticIpc, StaticSystem};
    use crate::stats::{
        CameraHealthSource, GpuMetricsSource, IpcMetricsSource, PerformanceAggregator,
        SystemMetricsSource,
    };
    use crate::viewer::capabilities::ViewerCapabilities;
    use crate::viewer::ViewerManager;
    use nw_core::stats::{
        Bottleneck, BottleneckKind, GpuStatus, IpcMetrics, PerCameraHealth, ProcessMetrics,
        Severity,
    };
    use std::sync::Mutex;

    fn test_viewer_manager() -> std::sync::Arc<ViewerManager> {
        std::sync::Arc::new(ViewerManager::new(
            HwAccelKind::Software,
            ViewerCapabilities::unavailable("no_overlay_sink"),
        ))
    }

    fn test_aggregator() -> std::sync::Arc<PerformanceAggregator> {
        let sys: Arc<dyn SystemMetricsSource> = Arc::new(StaticSystem(ProcessMetrics {
            cpu_percent: 5.0,
            rss_bytes: 1024,
            memory_percent: 2.0,
            system_cpu_percent: Some(10.0),
            system_memory_percent: Some(20.0),
            network: None,
            siblings: vec![],
        }));
        let gpu: Arc<dyn GpuMetricsSource> = Arc::new(StaticGpu(GpuStatus::unavailable("test")));
        let ipc: Arc<dyn IpcMetricsSource> = Arc::new(StaticIpc(IpcMetrics::default()));
        let cams: Arc<dyn CameraHealthSource> = Arc::new(StaticCameras(Mutex::new(vec![])));
        Arc::new(PerformanceAggregator::new(sys, gpu, ipc, cams))
    }

    fn _unused_lint_silencers() {
        // Reference bottleneck types so unused imports lint stays quiet even
        // when handler test coverage grows without touching each variant.
        let _ = (
            Bottleneck::ok(""),
            BottleneckKind::None,
            PerCameraHealth {
                camera_id: "".into(),
                ingest_fps: None,
                renderer_fps: None,
                decoder_fps: 0.0,
                renderer_drops: 0,
                decoder_drops: 0,
                end_to_end_latency_ms: None,
                state: "".into(),
            },
            Severity::Ok,
        );
    }

    fn test_config_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("neurowatch-handler-{name}-{nanos}.json"))
    }

    async fn dispatch(handler: &RpcHandler, method: &str, params: Value) -> Value {
        handler
            .dispatch(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params,
            }))
            .await
    }

    #[tokio::test]
    async fn config_save_flushes_current_state_to_disk() {
        let _ = gstreamer::init();
        let cfg_path = test_config_path("save-flush");
        // Guarantee a clean slate — no file at the target path.
        let _ = std::fs::remove_file(&cfg_path);
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            cfg_path.clone(),
            HwAccelKind::Software,
        )));
        {
            let mut st = state.write().await;
            st.config.site_name = "forced-flush-site".to_owned();
        }
        let handler = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator());

        let response = dispatch(&handler, "config.save", json!({})).await;
        state.write().await.stop_all();

        assert!(
            response.get("error").is_none(),
            "config.save must be a real handler, got {response}"
        );
        assert_eq!(response["result"], json!({ "ok": true }));
        let on_disk = std::fs::read_to_string(&cfg_path).expect("config file written");
        assert!(
            on_disk.contains("forced-flush-site"),
            "in-memory config should be persisted, got {on_disk}"
        );
        let _ = std::fs::remove_file(&cfg_path);
    }

    #[tokio::test]
    async fn config_save_returns_error_when_target_path_is_unwritable() {
        let _ = gstreamer::init();
        // Make the "config file" a directory so the atomic-save rename fails.
        let cfg_path = test_config_path("save-unwritable");
        std::fs::create_dir_all(&cfg_path).expect("create dir stand-in for config path");
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            cfg_path.clone(),
            HwAccelKind::Software,
        )));
        let handler = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator());

        let response = dispatch(&handler, "config.save", json!({})).await;
        state.write().await.stop_all();
        let _ = std::fs::remove_dir_all(&cfg_path);

        let err = response
            .get("error")
            .expect("unwritable path must surface an IPC error");
        assert_eq!(err["code"], json!(-32603));
    }

    #[tokio::test]
    async fn stats_get_performance_returns_wire_shape() {
        let _ = gstreamer::init();
        let cfg_path = test_config_path("stats-shape");
        let _ = std::fs::remove_file(&cfg_path);
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            cfg_path.clone(),
            HwAccelKind::Software,
        )));
        let handler = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator());

        let response = dispatch(&handler, "stats.get_performance", json!({})).await;
        state.write().await.stop_all();
        let _ = std::fs::remove_file(&cfg_path);

        assert!(
            response.get("error").is_none(),
            "stats.get_performance must be a real handler, got {response}"
        );
        let result = &response["result"];
        for key in [
            "captured_at_utc",
            "process",
            "gpu",
            "ipc",
            "cameras",
            "bottleneck",
        ] {
            assert!(
                result.get(key).is_some(),
                "response missing '{key}': {response}"
            );
        }
        assert_eq!(result["gpu"]["status"], json!("unavailable"));
        assert!(result["gpu"]["reason"].is_string());
        assert_eq!(result["video_acceleration"]["kind"], json!("software"));
        assert_eq!(result["video_acceleration"]["hardware"], json!(false));
        assert_eq!(result["bottleneck"]["severity"], json!("ok"));
        assert!(
            result.get("stream_health").is_none(),
            "asked for apart, not every two seconds: {response}"
        );
        assert!(result["stream_connections"].is_array(), "{response}");
        assert!(result.get("motion_decoders").is_none());
        assert!(result.get("motion").is_none());
    }

    #[tokio::test]
    async fn system_status_reports_selected_video_acceleration() {
        let _ = gstreamer::init();
        let cfg_path = test_config_path("status-acceleration");
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            cfg_path.clone(),
            HwAccelKind::VaApi,
        )));
        let handler = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator());

        let response = dispatch(&handler, "system.status", json!({})).await;
        state.write().await.stop_all();
        let _ = std::fs::remove_file(&cfg_path);

        assert_eq!(response["result"]["video_acceleration"]["kind"], "vaapi");
        assert_eq!(response["result"]["video_acceleration"]["label"], "VA-API");
        assert_eq!(response["result"]["video_acceleration"]["hardware"], true);
        // The decoder choice: never probed in unit tests, so automatic.
        assert_eq!(
            response["result"]["video_acceleration"]["decoder_preference"],
            "auto"
        );
        assert!(response["result"]["video_acceleration"]["available_decoders"].is_array());
        assert_eq!(response["result"]["pid"], std::process::id());
        assert!(
            response["result"]["supervisor_pid"].is_null(),
            "not supervised"
        );
        assert!(response["result"]["version"].is_string());
        assert!(response["result"]["uptime_sec"].is_u64());
        assert_eq!(response["result"]["headless"], false);
        assert_eq!(
            response["result"]["transcodes"],
            serde_json::json!([]),
            "no browser is being served a converted stream"
        );
    }

    #[tokio::test]
    async fn system_shutdown_stops_the_backend_after_answering() {
        let _ = gstreamer::init();
        let cfg_path = test_config_path("system-shutdown");
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            cfg_path.clone(),
            HwAccelKind::Software,
        )));
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel(1);
        let unwired = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator());
        let refused = dispatch(&unwired, "system.shutdown", json!({})).await;
        let handler = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator())
            .with_shutdown(shutdown_tx);

        let response = dispatch(&handler, "system.shutdown", json!({})).await;
        assert_eq!(response["result"]["stopping"], true);
        assert!(
            shutdown_rx.try_recv().is_err(),
            "the answer goes out before the backend stops"
        );
        let stopped =
            tokio::time::timeout(std::time::Duration::from_secs(2), shutdown_rx.recv()).await;
        state.write().await.stop_all();
        let _ = std::fs::remove_file(&cfg_path);

        assert!(stopped.is_ok(), "the shutdown channel fired");
        assert!(refused.get("error").is_some(), "no channel, no shutdown");
    }

    #[tokio::test]
    async fn stats_response_never_leaks_urls_or_credentials() {
        let _ = gstreamer::init();
        let cfg_path = test_config_path("stats-safety");
        let _ = std::fs::remove_file(&cfg_path);
        let mut cfg = AppConfig::default();
        // Insert a camera whose URL / credentials must NEVER appear in stats.
        let mut cam = nw_core::camera::CameraConfig::new(
            "test-cam",
            "rtsp://secret:super@example.invalid/stream",
        );
        cam.id = "cam-leak-check".into();
        cfg.cameras.push(cam);
        let state = Arc::new(RwLock::new(AppState::new(
            cfg,
            cfg_path.clone(),
            HwAccelKind::Software,
        )));
        let handler = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator());
        let response = dispatch(&handler, "stats.get_performance", json!({})).await;
        let checks = dispatch(&handler, "stats.stream_health", json!({})).await;
        state.write().await.stop_all();
        let _ = std::fs::remove_file(&cfg_path);
        let health = &checks["result"]["stream_health"];
        assert_eq!(health[0]["camera_id"], json!("cam-leak-check"));
        assert_eq!(health[0]["status"], json!("unknown"));
        assert_eq!(health[0]["suggestions"], json!([]), "nothing measured yet");
        let serialized = format!("{response}{checks}");
        for forbidden in ["rtsp://", "example.invalid", "secret", "super"] {
            assert!(
                !serialized.contains(forbidden),
                "stats response leaked '{forbidden}': {serialized}"
            );
        }
    }

    /// Build a handler over a temp config path. Supervisors are never spawned
    /// by construction, so no RTSP/GStreamer pipelines start.
    fn handler_with_config(
        name: &str,
        cfg: AppConfig,
    ) -> (Arc<RwLock<AppState>>, RpcHandler, std::path::PathBuf) {
        let _ = gstreamer::init();
        let cfg_path = test_config_path(name);
        let _ = std::fs::remove_file(&cfg_path);
        let state = Arc::new(RwLock::new(AppState::new(
            cfg,
            cfg_path.clone(),
            HwAccelKind::Software,
        )));
        let handler = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator());
        (state, handler, cfg_path)
    }

    async fn teardown(state: &Arc<RwLock<AppState>>, cfg_path: &std::path::Path) {
        state.write().await.stop_all();
        let _ = std::fs::remove_file(cfg_path);
    }

    #[tokio::test]
    async fn with_accounts_on_requests_need_a_session_a_role_and_their_cameras() {
        use super::{NOT_ALLOWED, SIGN_IN_REQUIRED};
        use crate::accounts::{AccountsConfig, LocalUser, PasswordHash, Role};
        let mut cfg = config_with_camera("cam-1", "rtsp://127.0.0.1:1/a");
        let mut other = nw_core::camera::CameraConfig::new("cam-2", "rtsp://127.0.0.1:1/b");
        other.id = "cam-2".into();
        cfg.cameras.push(other);
        let user = |name: &str, role: Role, cameras: Vec<String>| LocalUser {
            username: name.into(),
            role,
            cameras,
            password: PasswordHash::new("password-1").unwrap(),
            two_step: None,
        };
        cfg.accounts = AccountsConfig {
            enabled: true,
            users: vec![
                user("root", Role::Admin, vec![]),
                user("guard", Role::Viewer, vec!["cam-1".into()]),
            ],
            ..Default::default()
        };
        let (state, handler, cfg_path) = handler_with_config("accounts-gate", cfg);
        let call = |method: &str, params: Value, session: Option<&str>| {
            let mut request =
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            if let Some(session) = session {
                request["session"] = json!(session);
            }
            handler.dispatch_gated(request, IpcTransport::Protected)
        };
        let anonymous = call("camera.list", json!({}), None).await;
        assert_eq!(anonymous["error"]["code"], SIGN_IN_REQUIRED);
        assert_eq!(
            call("system.status", json!({}), None).await["result"]["status"],
            "running"
        );
        let wrong = call(
            "auth.login",
            json!({"username": "guard", "password": "nope-nope"}),
            None,
        )
        .await;
        assert!(wrong["error"]["message"]
            .as_str()
            .unwrap()
            .contains("wrong"));
        let login = call(
            "auth.login",
            json!({"username": "guard", "password": "password-1"}),
            None,
        )
        .await;
        let guard = login["result"]["token"].as_str().unwrap().to_owned();
        assert_eq!(login["result"]["user"]["role"], "viewer");
        let cameras = call("camera.list", json!({}), Some(&guard)).await;
        let ids: Vec<_> = cameras["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].clone())
            .collect();
        assert_eq!(
            ids,
            vec![json!("cam-1")],
            "a camera-limited user sees their cameras only"
        );
        let refused = call("config.set", json!({"site_name": "X"}), Some(&guard)).await;
        assert_eq!(refused["error"]["code"], NOT_ALLOWED);
        // The security check names weak passwords: admins only.
        let security = call("camera.security.report_all", json!({}), Some(&guard)).await;
        assert_eq!(security["error"]["code"], NOT_ALLOWED);
        let other_camera = call(
            "playback.open",
            json!({"camera_id": "cam-2", "ts_ms": 0}),
            Some(&guard),
        )
        .await;
        assert_eq!(other_camera["error"]["code"], NOT_ALLOWED);
        let status = call("auth.status", json!({"token": guard}), None).await;
        assert_eq!(status["result"]["user"]["username"], "guard");

        let root = call(
            "auth.login",
            json!({"username": "root", "password": "password-1"}),
            None,
        )
        .await;
        let root = root["result"]["token"].as_str().unwrap().to_owned();
        let accounts = call("accounts.get", json!({}), Some(&root)).await;
        assert!(!accounts.to_string().contains("salt") && !accounts.to_string().contains("hash"));
        let demoted = call(
            "accounts.set_user",
            json!({"username": "root", "role": "viewer"}),
            Some(&root),
        )
        .await;
        assert!(
            demoted["error"]["message"]
                .as_str()
                .unwrap()
                .contains("admin"),
            "the last admin stays"
        );
        let added = call(
            "accounts.set_user",
            json!({"username": "op", "role": "operator", "password": "password-2"}),
            Some(&root),
        )
        .await;
        assert_eq!(added["result"]["users"].as_array().unwrap().len(), 3);
        assert!(
            call(
                "accounts.set_user",
                json!({"username": "nopass", "role": "viewer"}),
                Some(&root)
            )
            .await["error"]
                .is_object(),
            "a new user needs a password"
        );
        // Privacy masks are changed by administrators only, over IPC too.
        let op = call(
            "auth.login",
            json!({"username": "op", "password": "password-2"}),
            None,
        )
        .await;
        let op = op["result"]["token"].as_str().unwrap().to_owned();
        let unmask = json!({"id": "cam-1", "name": "cam-1", "url": "rtsp://127.0.0.1:1/a",
                            "privacy_masks": []});
        for token in [&guard, &op] {
            let refused = call("camera.update", unmask.clone(), Some(token)).await;
            assert_eq!(refused["error"]["code"], NOT_ALLOWED, "{refused}");
        }
        // Removing the guard ends their session.
        call(
            "accounts.remove_user",
            json!({"username": "guard"}),
            Some(&root),
        )
        .await;
        assert_eq!(
            call("camera.list", json!({}), Some(&guard)).await["error"]["code"],
            SIGN_IN_REQUIRED
        );
        // Turned off, everything is open again.
        call(
            "accounts.set_enabled",
            json!({"enabled": false}),
            Some(&root),
        )
        .await;
        assert!(call("camera.list", json!({}), None).await["result"].is_array());
        teardown(&state, &cfg_path).await;
    }

    fn config_with_camera(id: &str, url: &str) -> AppConfig {
        let mut cfg = AppConfig::default();
        let mut cam = nw_core::camera::CameraConfig::new(id, url);
        cam.id = id.into();
        cfg.cameras.push(cam);
        cfg
    }

    fn error_code(response: &Value) -> i64 {
        response["error"]["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("expected error response, got {response}"))
    }

    #[tokio::test]
    async fn system_capabilities_reports_version_and_features() {
        let (state, handler, cfg_path) = handler_with_config("caps", AppConfig::default());

        let response = dispatch(&handler, "system.capabilities", json!({})).await;
        teardown(&state, &cfg_path).await;

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert_eq!(
            response["result"]["version"],
            json!(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(response["result"]["features"], json!(["v1", "v2"]));
    }

    fn config_with_cameras(count: usize) -> AppConfig {
        let mut cfg = AppConfig::default();
        for n in 0..count {
            let id = format!("cam-{n:02}");
            let mut cam =
                nw_core::camera::CameraConfig::new(&id, format!("rtsp://example.invalid/{n}"));
            cam.id = id;
            cfg.cameras.push(cam);
        }
        cfg
    }

    fn new_camera_params(id: &str) -> Value {
        let mut cam =
            nw_core::camera::CameraConfig::new(id, format!("rtsp://example.invalid/{id}"));
        cam.id = id.into();
        serde_json::to_value(&cam).expect("serialize camera")
    }

    #[tokio::test]
    async fn camera_add_refuses_hidden_values_in_every_address_field() {
        let (state, handler, cfg_path) =
            handler_with_config("new-hidden-address", AppConfig::default());
        let hidden = "rtsp://example.invalid/live?channel=1;token=REDACTED";
        for field in [
            "url",
            "sub_url",
            "streams",
            "device_url",
            "events_url",
            "ptz_url",
        ] {
            let mut request = new_camera_params("new");
            match field {
                "streams" => request[field] = json!([{"id":"s", "name":"Extra", "url":hidden}]),
                "device_url" | "events_url" | "ptz_url" => {
                    request["onvif"] = json!({"device_url":"http://example.invalid/device"});
                    request["onvif"][field] = json!(hidden);
                }
                _ => request[field] = json!(hidden),
            }
            let reply = dispatch(&handler, "camera.add", request).await;
            assert_eq!(
                reply["error"]["message"],
                crate::camera_credentials::HIDDEN_VALUE_NOT_SAVED,
                "{field}: {reply}"
            );
        }
        let tested = dispatch(&handler, "camera.test", json!({"url":hidden})).await;
        assert_eq!(
            tested["error"]["message"],
            crate::camera_credentials::HIDDEN_VALUE_NOT_SAVED
        );
        assert!(state.read().await.config.cameras.is_empty());
        let mut request = new_camera_params("new");
        request["url"] = json!("rtsp://127.0.0.1:1/live?channel=REDACTED;token=typed");
        let added = dispatch(&handler, "camera.add", request).await;
        assert!(added["result"].is_object(), "{added}");
        assert_eq!(
            state.read().await.config.cameras[0].url,
            "rtsp://127.0.0.1:1/live?channel=REDACTED;token=typed"
        );
        teardown(&state, &cfg_path).await;
    }

    #[tokio::test]
    async fn camera_add_refuses_ids_that_are_not_plain_tokens() {
        let (state, handler, cfg_path) = handler_with_config("bad-id", AppConfig::default());
        for bad in ["../../etc", "a/b", "", "has space", &"x".repeat(65)] {
            let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://10.0.0.5/live");
            camera.id = bad.to_string();
            let reply = dispatch(
                &handler,
                "camera.add",
                serde_json::to_value(&camera).unwrap(),
            )
            .await;
            assert!(reply.get("error").is_some(), "{bad}: {reply}");
        }
        let count = state.read().await.config.cameras.len();
        teardown(&state, &cfg_path).await;
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn a_new_camera_records_unless_the_request_says_not_to() {
        // 2026-12-02: a camera added without a recording choice kept no
        // footage, found only when the footage was needed.
        let (state, handler, cfg_path) = handler_with_config("add-records", AppConfig::default());
        let request = |id: &str, url: &str, recording: Option<Value>| {
            let mut camera = nw_core::camera::CameraConfig::new(id, url);
            camera.id = id.to_owned();
            let mut value = serde_json::to_value(&camera).unwrap();
            match recording {
                Some(recording) => value["recording"] = recording,
                None => {
                    value.as_object_mut().unwrap().remove("recording");
                }
            }
            value
        };
        let unsaid = request("cam-a", "rtsp://10.0.0.5/live", None);
        let partial = request(
            "cam-b",
            "rtsp://10.0.0.6/live",
            Some(json!({"mode": "continuous"})),
        );
        let declined = request(
            "cam-c",
            "rtsp://10.0.0.7/live",
            Some(json!({"local": {"enabled": false}})),
        );
        for request in [unsaid, partial, declined] {
            let reply = dispatch(&handler, "camera.add", request).await;
            assert!(reply.get("error").is_none(), "{reply}");
        }
        let recorded: Vec<(String, bool)> = state
            .read()
            .await
            .config
            .cameras
            .iter()
            .map(|camera| (camera.id.clone(), camera.recording.local.enabled))
            .collect();
        teardown(&state, &cfg_path).await;
        assert_eq!(
            recorded,
            [
                ("cam-a".to_owned(), true),
                ("cam-b".to_owned(), true),
                ("cam-c".to_owned(), false)
            ]
        );
    }

    #[tokio::test]
    async fn camera_add_refuses_the_same_stream_twice_whatever_the_credentials() {
        let (state, handler, cfg_path) = handler_with_config("dup-add", AppConfig::default());
        let mut first = nw_core::camera::CameraConfig::new("Gate", "rtsp://admin:a@10.0.0.5/live");
        first.id = "cam-a".into();
        let mut again = nw_core::camera::CameraConfig::new("Gate 2", "rtsp://10.0.0.5:554/live");
        again.id = "cam-b".into();
        let added = dispatch(
            &handler,
            "camera.add",
            serde_json::to_value(&first).unwrap(),
        )
        .await;
        let duplicate = dispatch(
            &handler,
            "camera.add",
            serde_json::to_value(&again).unwrap(),
        )
        .await;
        let count = state.read().await.config.cameras.len();
        teardown(&state, &cfg_path).await;

        assert!(added.get("result").is_some(), "{added}");
        assert_eq!(
            duplicate["error"]["message"],
            "This camera is already added as “Gate”."
        );
        assert_eq!(count, 1);
    }

    /// A handler whose discovery detects on `rtsp_ports` of loopback.
    fn detect_handler(
        name: &str,
        cfg: AppConfig,
        rtsp_ports: Vec<u16>,
    ) -> (Arc<RwLock<AppState>>, RpcHandler, std::path::PathBuf) {
        let (state, handler, cfg_path) = handler_with_config(name, cfg);
        let discovery = Arc::new(crate::discovery::DiscoveryService::for_detect_test(
            rtsp_ports,
        ));
        (state, handler.with_discovery(discovery), cfg_path)
    }

    async fn detect_until_done(handler: &RpcHandler, detect_id: &str) -> Value {
        for _ in 0..500 {
            let status = dispatch(
                handler,
                "camera.discovery.detect_status",
                json!({"detect_id": detect_id}),
            )
            .await;
            if status["result"]["status"] != "running" {
                return status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("detection did not finish");
    }

    #[tokio::test]
    async fn detect_methods_start_poll_and_cancel_over_ipc() {
        use crate::discovery::detect::tests::{mock_rtsp, sdp, MockSpec, PASS, USER};
        use base64::Engine as _;
        let mock = mock_rtsp(MockSpec {
            routes: vec![
                ("/Streaming/Channels/101", sdp(1920, 1080)),
                ("/Streaming/Channels/102", sdp(640, 360)),
            ],
            ..MockSpec::default()
        })
        .await;
        let (state, handler, cfg_path) =
            detect_handler("detect-ipc", AppConfig::default(), vec![mock.port()]);
        let password_b64 = base64::engine::general_purpose::STANDARD.encode(PASS);
        let started = dispatch(
            &handler,
            "camera.discovery.detect",
            json!({"address": "127.0.0.1", "username": USER, "password_b64": password_b64}),
        )
        .await;
        let detect_id = started["result"]["detect_id"].as_str().unwrap().to_owned();
        assert_eq!(started["result"]["status"], "running", "{started}");
        let done = detect_until_done(&handler, &detect_id).await;
        let cancelled = dispatch(
            &handler,
            "camera.discovery.detect_cancel",
            json!({"detect_id": detect_id}),
        )
        .await;
        let bad_port = dispatch(
            &handler,
            "camera.discovery.detect",
            json!({"address": "127.0.0.1", "port": 70000}),
        )
        .await;
        let missing = dispatch(&handler, "camera.discovery.detect_status", json!({})).await;
        let expired = dispatch(
            &handler,
            "camera.discovery.detect_status",
            json!({"detect_id": "gone"}),
        )
        .await;
        // The found streams can be tested like a search result's.
        let candidate_id = done["result"]["candidate"]["candidate_id"]
            .as_str()
            .unwrap()
            .to_owned();
        teardown(&state, &cfg_path).await;

        let result = &done["result"];
        assert_eq!(result["status"], "done");
        assert_eq!(result["outcome"], "found", "{done}");
        assert_eq!(result["method"], "rtsp");
        assert_eq!(result["stage"], "finished");
        assert_eq!(result["main_stream_id"], "s1");
        assert_eq!(result["sub_stream_id"], "s2");
        assert_eq!(
            result["streams"][0]["url"],
            format!("rtsp://127.0.0.1:{}/Streaming/Channels/101", mock.port())
        );
        assert_eq!(result["streams"][1]["width"], 640);
        assert!(!candidate_id.is_empty());
        assert_eq!(cancelled["result"]["cancelled"], true);
        assert_eq!(bad_port["error"]["message"], "port must be 1 to 65535");
        assert_eq!(missing["error"]["message"], "Missing 'detect_id'");
        assert!(expired["error"]["message"]
            .as_str()
            .unwrap()
            .contains("expired"));
    }

    /// From the portal, a camera's streams are looked for only inside a
    /// private network, however the address is written.
    #[tokio::test]
    async fn detect_from_the_portal_stays_inside_private_networks() {
        let (state, handler, cfg_path) = handler_with_config("detect-portal", AppConfig::default());
        let mut refused = Vec::new();
        for address in [
            "8.8.8.8",
            "127.0.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "a@192.0.2.1",
        ] {
            refused.push(
                dispatch(
                    &handler,
                    "camera.discovery.detect",
                    json!({"address": address, "_portal": true}),
                )
                .await,
            );
        }
        teardown(&state, &cfg_path).await;
        for answer in refused {
            assert!(answer["error"]["message"].is_string(), "{answer}");
            assert!(answer.get("result").is_none_or(Value::is_null), "{answer}");
        }
    }

    #[tokio::test]
    async fn detect_methods_are_for_administrators_only() {
        use super::NOT_ALLOWED;
        use crate::accounts::{
            access::required_role, AccountsConfig, LocalUser, PasswordHash, Role,
        };
        let user = |name: &str, role: Role| LocalUser {
            username: name.into(),
            role,
            cameras: vec![],
            password: PasswordHash::new("password-1").unwrap(),
            two_step: None,
        };
        let cfg = AppConfig {
            accounts: AccountsConfig {
                enabled: true,
                users: vec![
                    user("root", Role::Admin),
                    user("guard", Role::Viewer),
                    user("op", Role::Operator),
                ],
                ..Default::default()
            },
            ..AppConfig::default()
        };
        let (state, handler, cfg_path) = handler_with_config("detect-roles", cfg);
        let call = |method: &str, params: Value, session: Option<String>| {
            let mut request =
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            if let Some(session) = session {
                request["session"] = json!(session);
            }
            handler.dispatch_gated(request, IpcTransport::Protected)
        };
        let mut refused = Vec::new();
        for name in ["guard", "op"] {
            let login = call(
                "auth.login",
                json!({"username": name, "password": "password-1"}),
                None,
            )
            .await;
            let token = login["result"]["token"].as_str().unwrap().to_owned();
            for method in [
                "camera.discovery.detect",
                "camera.discovery.detect_status",
                "camera.discovery.detect_cancel",
            ] {
                refused.push(
                    call(
                        method,
                        json!({"address": "127.0.0.1", "detect_id": "x"}),
                        Some(token.clone()),
                    )
                    .await,
                );
            }
        }
        teardown(&state, &cfg_path).await;
        for answer in refused {
            assert_eq!(answer["error"]["code"], NOT_ALLOWED, "{answer}");
        }
        for method in [
            "camera.discovery.detect",
            "camera.discovery.detect_status",
            "camera.discovery.detect_cancel",
        ] {
            assert_eq!(required_role(method), Role::Admin);
        }
    }

    #[tokio::test]
    async fn detect_replies_and_errors_carry_no_password() {
        use crate::discovery::detect::tests::{mock_rtsp, sdp, MockSpec, PASS, USER};
        use base64::Engine as _;
        let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        let mock = mock_rtsp(MockSpec {
            routes: vec![("/Streaming/Channels/101", sdp(1920, 1080))],
            ..MockSpec::default()
        })
        .await;
        let (state, handler, cfg_path) =
            detect_handler("detect-secrets", AppConfig::default(), vec![mock.port()]);
        let mut replies = Vec::new();
        for password in [PASS, "Wr0ng-pw!"] {
            let started = dispatch(
                &handler,
                "camera.discovery.detect",
                json!({"address": "127.0.0.1", "username": USER, "password_b64": b64(password)}),
            )
            .await;
            let id = started["result"]["detect_id"].as_str().unwrap().to_owned();
            replies.push((password, started));
            replies.push((password, detect_until_done(&handler, &id).await));
        }
        replies.push((
            PASS,
            dispatch(
                &handler,
                "camera.discovery.detect",
                json!({"address": format!("{USER}:{PASS}@127.0.0.1"), "username": USER, "password_b64": b64(PASS)}),
            )
            .await,
        ));
        teardown(&state, &cfg_path).await;
        assert_eq!(replies[3].1["result"]["outcome"], "credentials_rejected");
        assert!(replies[4].1.get("error").is_some());
        for (password, reply) in replies {
            let text = reply.to_string();
            for secret in [
                password.to_owned(),
                b64(password),
                b64(&format!("{USER}:{password}")),
            ] {
                assert!(!text.contains(&secret), "{text}");
            }
        }
    }

    /// Turning a camera's RTSP on changes its settings: it needs an explicit
    /// confirmation, a known brand and a user name, is refused from the web
    /// portal, and is for administrators (the unlisted-method rule).
    #[tokio::test]
    async fn setup_needs_confirmation_and_stays_on_the_desktop() {
        use crate::accounts::{access::required_role, Role};
        use base64::Engine as _;
        let (state, handler, cfg_path) = detect_handler("setup-ipc", AppConfig::default(), vec![]);
        let password_b64 = base64::engine::general_purpose::STANDARD.encode("S3cr3t-pw!");
        let base = json!({
            "address": "127.0.0.1", "brand": "reolink", "username": "admin",
            "password_b64": password_b64,
        });
        let with = |extra: Value| {
            let mut params = base.clone();
            for (key, value) in extra.as_object().cloned().unwrap_or_default() {
                params[key] = value;
            }
            params
        };
        let unconfirmed = dispatch(&handler, "camera.setup.start", base.clone()).await;
        let portal = dispatch(
            &handler,
            "camera.setup.start",
            with(json!({"confirmed": true, "_portal": true})),
        )
        .await;
        let unknown = dispatch(
            &handler,
            "camera.setup.start",
            with(json!({"confirmed": true, "brand": "acme"})),
        )
        .await;
        let started = dispatch(
            &handler,
            "camera.setup.start",
            with(json!({"confirmed": true})),
        )
        .await;
        let setup_id = started["result"]["setup_id"].as_str().unwrap().to_owned();
        let status = dispatch(
            &handler,
            "camera.setup.status",
            json!({"setup_id": setup_id}),
        )
        .await;
        let cancelled = dispatch(
            &handler,
            "camera.setup.cancel",
            json!({"setup_id": setup_id}),
        )
        .await;
        let missing = dispatch(&handler, "camera.setup.status", json!({})).await;
        teardown(&state, &cfg_path).await;

        assert!(unconfirmed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("confirm"));
        assert!(portal["error"]["message"]
            .as_str()
            .unwrap()
            .contains("desktop"));
        assert_eq!(
            unknown["error"]["message"],
            "brand must be reolink or ezviz"
        );
        assert_eq!(started["result"]["brand"], "reolink", "{started}");
        assert_eq!(status["result"]["setup_id"], setup_id.as_str(), "{status}");
        assert_eq!(cancelled["result"]["cancelled"], true);
        assert_eq!(missing["error"]["message"], "Missing 'setup_id'");
        for reply in [&unconfirmed, &portal, &unknown, &started, &status] {
            let text = reply.to_string();
            assert!(
                !text.contains("S3cr3t-pw!") && !text.contains(&password_b64),
                "{text}"
            );
        }
        for method in [
            "camera.setup.start",
            "camera.setup.status",
            "camera.setup.cancel",
        ] {
            assert_eq!(required_role(method), Role::Admin, "{method}");
        }
    }

    /// A request as the IPC server passes it on (accounts gate included).
    async fn gated(
        handler: &RpcHandler,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Value {
        let mut request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        if let Some(session) = session {
            request["session"] = json!(session);
        }
        handler
            .dispatch_gated(request, IpcTransport::Protected)
            .await
    }

    fn saved_login(id: &str, url: &str) -> AppConfig {
        let mut cfg = config_with_camera(id, url);
        cfg.cameras[0].username = Some("admin".into());
        cfg.cameras[0].password_b64 = Some("c2VjcmV0".into());
        cfg
    }

    #[tokio::test]
    async fn security_local_camera_replies_never_carry_saved_passwords() {
        use crate::accounts::{AccountsConfig, LocalUser, PasswordHash, Role};
        let (state, handler, cfg_path) = handler_with_config("local-redact", AppConfig::default());
        let secret_free = |reply: &Value| {
            let text = reply.to_string();
            assert!(reply.get("error").is_none(), "{text}");
            assert!(
                !text.contains("c2VjcmV0") && !text.contains("sub-secret"),
                "{text}"
            );
            assert!(!text.contains("password_b64"), "{text}");
        };
        let added = gated(
            &handler,
            "camera.add",
            json!({"id": "gate", "name": "Gate", "url": "rtsp://127.0.0.1:1/main",
                   "sub_url": "rtsp://sub-user:sub-secret@127.0.0.1:1/sub",
                   "username": "admin", "password_b64": "c2VjcmV0", "transport": "tcp",
                   "notes": "", "wall_position": null}),
            None,
        )
        .await;
        secret_free(&added);
        assert_eq!(added["result"]["has_password"], true);
        assert_eq!(added["result"]["username"], "admin");
        assert_eq!(added["result"]["sub_url"], "rtsp://127.0.0.1:1/sub");
        let listed = gated(&handler, "camera.list", json!({}), None).await;
        secret_free(&listed);
        assert_eq!(listed["result"][0]["has_password"], true);
        let mut edit = listed["result"][0].clone();
        edit["name"] = json!("Front gate");
        let updated = gated(&handler, "camera.update", edit, None).await;
        secret_free(&updated);
        assert_eq!(updated["result"]["has_password"], true);
        {
            let st = state.read().await;
            let stored = &st.config.cameras[0];
            assert_eq!(stored.password_b64.as_deref(), Some("c2VjcmV0"));
            assert_eq!(
                stored.sub_url.as_deref(),
                Some("rtsp://sub-user:sub-secret@127.0.0.1:1/sub")
            );
        }

        // With accounts on: administrators see no password either, and
        // other users see neither it nor the username.
        let user = |name: &str, role: Role| LocalUser {
            username: name.into(),
            role,
            cameras: vec![],
            password: PasswordHash::new("password-1").unwrap(),
            two_step: None,
        };
        state.write().await.config.accounts = AccountsConfig {
            enabled: true,
            users: vec![user("root", Role::Admin), user("guard", Role::Viewer)],
            ..Default::default()
        };
        let mut shown = Vec::new();
        for name in ["root", "guard"] {
            let login = gated(
                &handler,
                "auth.login",
                json!({"username": name, "password": "password-1"}),
                None,
            )
            .await;
            let token = login["result"]["token"].as_str().unwrap().to_owned();
            let listed = gated(&handler, "camera.list", json!({}), Some(&token)).await;
            secret_free(&listed);
            shown.push(listed["result"][0].clone());
        }
        teardown(&state, &cfg_path).await;
        assert_eq!(shown[0]["username"], "admin");
        assert_eq!(shown[0]["has_password"], true);
        assert!(shown[1].get("username").is_none());
    }

    #[tokio::test]
    async fn a_local_edit_keeps_the_saved_password_and_clears_it_with_the_username() {
        let (state, handler, cfg_path) =
            handler_with_config("local-keep", saved_login("cam", "rtsp://127.0.0.1:1/a"));
        let listed = gated(&handler, "camera.list", json!({}), None).await["result"][0].clone();
        let stored = || async { state.read().await.config.cameras[0].clone() };
        let mut passwords = Vec::new();
        for change in [
            json!({"name": "Renamed"}),
            json!({"password_b64": ""}),
            json!({"password_b64": null}),
            json!({"username": "operator"}),
            json!({"password_b64": "bmV3"}),
            json!({"username": ""}),
        ] {
            let mut edit = listed.clone();
            edit.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            let reply = gated(&handler, "camera.update", edit, None).await;
            assert!(reply["result"].is_object(), "{reply}");
            passwords.push(stored().await.password_b64);
        }
        // A client that leaves the username out keeps it (and the password).
        let mut kept = listed.clone();
        kept.as_object_mut().unwrap().remove("username");
        kept["password_b64"] = json!("bmV3");
        gated(&handler, "camera.update", kept.clone(), None).await;
        kept.as_object_mut().unwrap().remove("password_b64");
        let reply = gated(&handler, "camera.update", kept, None).await;
        let last = stored().await;
        teardown(&state, &cfg_path).await;

        let secret = Some("c2VjcmV0".to_owned());
        assert_eq!(
            passwords,
            vec![
                secret.clone(),
                secret.clone(),
                secret.clone(),
                secret,
                Some("bmV3".into()),
                None
            ]
        );
        assert_eq!(reply["result"]["has_password"], true, "{reply}");
        assert!(
            last.username.as_deref().unwrap_or_default().is_empty(),
            "cleared before, and left out now"
        );
        assert_eq!(last.password_b64.as_deref(), Some("bmV3"));
    }

    #[tokio::test]
    async fn security_a_local_edit_never_sends_the_saved_login_to_another_host() {
        let (state, handler, cfg_path) =
            handler_with_config("local-moved", saved_login("cam", "rtsp://127.0.0.1:1/main"));
        let listed = gated(&handler, "camera.list", json!({}), None).await["result"][0].clone();
        let edit = |change: Value| {
            let mut edit = listed.clone();
            edit.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            edit
        };
        let mut refused = Vec::new();
        for change in [
            json!({"url": "rtsp://127.0.0.2:1/main"}),
            json!({"url": "rtsp://127.0.0.1:2/main"}),
            json!({"sub_url": "rtsp://127.0.0.2:1/sub"}),
            json!({"onvif": {"device_url": "http://127.0.0.2/onvif/device_service"}}),
            json!({"url": "rtsp://127.0.0.2:1/main", "username": "admin"}),
            json!({"url": "rtsp://127.0.0.2:1/main", "password_b64": ""}),
        ] {
            refused.push(gated(&handler, "camera.update", edit(change), None).await);
        }
        let unchanged = state.read().await.config.cameras[0].clone();
        let same_host = gated(
            &handler,
            "camera.update",
            edit(json!({"url": "rtsp://127.0.0.1:1/other"})),
            None,
        )
        .await;
        let retyped = gated(
            &handler,
            "camera.update",
            edit(json!({"url": "rtsp://127.0.0.2:1/main", "password_b64": "bmV3"})),
            None,
        )
        .await;
        let moved = state.read().await.config.cameras[0].clone();
        let cleared = gated(
            &handler,
            "camera.update",
            edit(json!({"url": "rtsp://127.0.0.3:1/main", "username": ""})),
            None,
        )
        .await;
        teardown(&state, &cfg_path).await;

        for reply in refused {
            assert!(
                reply["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("enter the camera's username and password again")),
                "{reply}"
            );
        }
        assert_eq!(unchanged.url, "rtsp://127.0.0.1:1/main");
        assert_eq!(unchanged.password_b64.as_deref(), Some("c2VjcmV0"));
        assert!(same_host["result"].is_object(), "{same_host}");
        assert!(retyped["result"].is_object(), "{retyped}");
        assert_eq!(moved.url, "rtsp://127.0.0.2:1/main");
        assert_eq!(moved.password_b64.as_deref(), Some("bmV3"));
        assert!(
            cleared["result"].is_object(),
            "nothing saved goes along: {cleared}"
        );
    }

    #[tokio::test]
    async fn a_local_edit_keeps_a_login_saved_in_the_url_for_its_own_address() {
        // Older cameras keep their login in the stream URL, which clients
        // now get without it.
        let mut cfg = config_with_camera("old", "rtsp://admin:se%40cret@127.0.0.1:554/main");
        cfg.cameras[0].sub_url = Some("rtsp://admin:se%40cret@127.0.0.1/sub".into());
        let (state, handler, cfg_path) = handler_with_config("local-url-login", cfg);
        let listed = gated(&handler, "camera.list", json!({}), None).await["result"][0].clone();
        assert_eq!(listed["url"], "rtsp://127.0.0.1:554/main");
        assert_eq!(listed["has_password"], true);
        let mut edit = listed.clone();
        edit["url"] = json!("rtsp://127.0.0.1/live");
        edit["streams"] = json!([{"id": "1", "url": "rtsp://127.0.0.1/live"},
                                 {"id": "2", "url": "rtsp://127.0.0.1/sub"},
                                 {"id": "3", "url": "rtsp://127.0.0.9/elsewhere"}]);
        gated(&handler, "camera.update", edit.clone(), None).await;
        let kept = state.read().await.config.cameras[0].clone();
        edit["username"] = json!("viewer");
        edit["password_b64"] = json!("bmV3");
        gated(&handler, "camera.update", edit, None).await;
        let replaced = state.read().await.config.cameras[0].clone();
        teardown(&state, &cfg_path).await;

        assert_eq!(kept.url, "rtsp://admin:se%40cret@127.0.0.1/live");
        assert_eq!(
            kept.sub_url.as_deref(),
            Some("rtsp://admin:se%40cret@127.0.0.1/sub")
        );
        assert_eq!(kept.streams[1].url, "rtsp://admin:se%40cret@127.0.0.1/sub");
        assert_eq!(kept.streams[2].url, "rtsp://127.0.0.9/elsewhere");
        // A new login typed in replaces the one in the URL.
        assert_eq!(replaced.url, "rtsp://127.0.0.1/live");
        assert_eq!(replaced.username.as_deref(), Some("viewer"));
        assert_eq!(replaced.password_b64.as_deref(), Some("bmV3"));
    }

    #[tokio::test]
    async fn security_local_replies_hide_credential_parameters_and_an_edit_keeps_them() {
        let main = "rtsp://127.0.0.1:1/main?channel=1&subtype=0;Password=qs-secret";
        let sub = "rtsp://127.0.0.1:1/sub?stream=main;api_key=key-secret";
        let mut cfg = config_with_camera("qs", main);
        cfg.cameras[0].sub_url = Some(sub.into());
        let (state, handler, cfg_path) = handler_with_config("local-query-secret", cfg);
        let listed = gated(&handler, "camera.list", json!({}), None).await["result"][0].clone();
        let mut edit = listed.clone();
        edit["name"] = json!("Renamed");
        let updated = gated(&handler, "camera.update", edit.clone(), None).await;
        let kept = state.read().await.config.cameras[0].clone();
        // Another path at the same address keeps the hidden value; another
        // host does not get it.
        edit["url"] = json!("rtsp://127.0.0.1:1/live?Password=REDACTED&channel=2");
        let same_host = gated(&handler, "camera.update", edit.clone(), None).await;
        let moved_path = state.read().await.config.cameras[0].url.clone();
        edit["url"] = json!("rtsp://127.0.0.2:1/live?Password=REDACTED");
        let moved = gated(&handler, "camera.update", edit.clone(), None).await;
        let after_moved = state.read().await.config.cameras[0].url.clone();
        let tested = gated(
            &handler,
            "camera.test",
            json!({"url": "rtsp://127.0.0.2:1/live?Password=REDACTED", "camera_id": "qs",
                   "username": "admin", "password_b64": "bmV3"}),
            None,
        )
        .await;
        // A value typed in its place is saved as typed.
        edit["url"] = json!("rtsp://127.0.0.2:1/live?Password=typed");
        let retyped = gated(&handler, "camera.update", edit, None).await;
        let last = state.read().await.config.cameras[0].clone();
        teardown(&state, &cfg_path).await;

        for reply in [&listed, &updated["result"]] {
            assert!(!reply.to_string().contains("-secret"), "{reply}");
            assert_eq!(reply["has_password"], true, "{reply}");
            assert_eq!(
                reply["url"],
                "rtsp://127.0.0.1:1/main?channel=1&subtype=0;Password=REDACTED"
            );
            assert_eq!(
                reply["sub_url"],
                "rtsp://127.0.0.1:1/sub?stream=main;api_key=REDACTED"
            );
        }
        assert_eq!(kept.name, "Renamed");
        assert_eq!(kept.url, main);
        assert_eq!(kept.sub_url.as_deref(), Some(sub));
        assert!(same_host["result"].is_object(), "{same_host}");
        assert_eq!(
            moved_path,
            "rtsp://127.0.0.1:1/live?Password=qs-secret&channel=2"
        );
        for refused in [&moved, &tested] {
            assert_eq!(
                refused["error"]["message"],
                crate::camera_credentials::HIDDEN_VALUE_NOT_SAVED,
                "{refused}"
            );
        }
        assert_eq!(after_moved, moved_path, "nothing saved when refused");
        assert!(retyped["result"].is_object(), "{retyped}");
        assert_eq!(last.url, "rtsp://127.0.0.2:1/live?Password=typed");
        assert_eq!(last.sub_url.as_deref(), Some(sub));
    }

    #[tokio::test]
    async fn security_a_saved_camera_is_tested_with_its_login_at_its_own_address_only() {
        let (state, handler, cfg_path) = handler_with_config(
            "local-test-id",
            saved_login("cam", "rtsp://127.0.0.1:1/main"),
        );
        let test = |url: &str, extra: Value| {
            let mut params = json!({"url": url, "camera_id": "cam", "username": "admin"});
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            gated(&handler, "camera.test", params, None)
        };
        let moved = test("rtsp://127.0.0.2:1/main", json!({})).await;
        let retyped = test("rtsp://127.0.0.2:1/main", json!({"password_b64": "bmV3"})).await;
        let same_host = test("rtsp://127.0.0.1:1/other", json!({})).await;
        let unknown = gated(
            &handler,
            "camera.test",
            json!({"url": "rtsp://127.0.0.1:1/main", "camera_id": "nope"}),
            None,
        )
        .await;
        teardown(&state, &cfg_path).await;

        assert_eq!(
            moved["error"]["message"],
            crate::camera_credentials::NOT_THE_SAVED_ADDRESS
        );
        assert!(retyped["result"].is_object(), "{retyped}");
        assert!(same_host["result"].is_object(), "{same_host}");
        assert!(!same_host.to_string().contains("c2VjcmV0"));
        assert_eq!(unknown["error"]["message"], "Camera not found");
    }

    #[tokio::test]
    async fn security_load_streams_uses_a_saved_cameras_login_at_its_own_address_only() {
        use crate::discovery::detect::tests::{mock_rtsp, sdp, MockSpec, PASS, USER};
        use base64::Engine as _;
        let mock = mock_rtsp(MockSpec {
            routes: vec![("/Streaming/Channels/101", sdp(1920, 1080))],
            ..MockSpec::default()
        })
        .await;
        let mut cfg = config_with_camera(
            "cam",
            &format!("rtsp://127.0.0.1:{}/Streaming/Channels/101", mock.port()),
        );
        cfg.cameras[0].username = Some(USER.into());
        cfg.cameras[0].password_b64 = Some(base64::engine::general_purpose::STANDARD.encode(PASS));
        let (state, handler, cfg_path) = detect_handler("detect-saved", cfg, vec![mock.port()]);
        let started = gated(
            &handler,
            "camera.discovery.detect",
            json!({"address": "127.0.0.1", "username": USER, "camera_id": "cam"}),
            None,
        )
        .await;
        let detect_id = started["result"]["detect_id"].as_str().unwrap().to_owned();
        let done = detect_until_done(&handler, &detect_id).await;
        let elsewhere = gated(
            &handler,
            "camera.discovery.detect",
            json!({"address": "localhost", "username": USER, "camera_id": "cam"}),
            None,
        )
        .await;
        let portal = dispatch(
            &handler,
            "camera.discovery.detect",
            json!({"address": "127.0.0.1", "camera_id": "cam", "_portal": true}),
        )
        .await;
        let portal_id = portal["result"]["detect_id"].as_str().unwrap().to_owned();
        let portal_done = detect_until_done(&handler, &portal_id).await;
        teardown(&state, &cfg_path).await;

        assert_eq!(done["result"]["outcome"], "found", "{done}");
        assert!(!done.to_string().contains(PASS));
        assert_eq!(
            elsewhere["error"]["message"],
            crate::camera_credentials::NOT_THE_SAVED_ADDRESS
        );
        // The web portal never gets a saved login used for it, even naming the
        // camera at its own address (loopback is allowed in this test only).
        assert_eq!(
            portal_done["result"]["outcome"], "credentials_needed",
            "{portal_done}"
        );
    }

    /// A new camera's first password: this recorder's desktop only, whoever
    /// asks and however the request is marked.
    #[tokio::test]
    async fn a_first_password_is_for_this_recorders_desktop_only() {
        use super::NOT_ALLOWED;
        use crate::audit::Caller;
        use crate::first_password::LOCAL_ONLY;
        let (state, handler, cfg_path) =
            handler_with_config("first-password-local", AppConfig::default());
        let callers = [
            Caller::portal(),
            Caller {
                actor: "ana".into(),
                source: "192.168.1.40".into(),
                label: None,
            },
            Caller {
                actor: "unknown".into(),
                source: "local".into(),
                label: Some("assistant".into()),
            },
        ];
        let params = json!({"family": "none", "address": "192.0.2.1", "saved": true,
                            "mac": "bc:ba:c2:01:02:03", "password_b64": "R2FyZGVuLTd0cmVl",
                            "job_id": "j"});
        let mut refused = Vec::new();
        let mut local = Vec::new();
        for name in ["plan", "start", "status", "cancel"] {
            let method = format!("camera.first_password.{name}");
            let request =
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params.clone()});
            for caller in &callers {
                refused.push(
                    handler
                        .dispatch_as(&request, IpcTransport::Protected, caller)
                        .await,
                );
            }
            let mut portal = params.clone();
            portal["_portal"] = json!(true);
            refused.push(dispatch(&handler, &method, portal).await);
            local.push(dispatch(&handler, &method, params.clone()).await);
        }
        teardown(&state, &cfg_path).await;

        for answer in &refused {
            assert_eq!(answer["error"]["code"], NOT_ALLOWED, "{answer}");
            assert_eq!(answer["error"]["message"], LOCAL_ONLY, "{answer}");
        }
        // Here it gets through, to the check of what was asked.
        for answer in &local {
            assert_ne!(answer["error"]["message"], LOCAL_ONLY, "{answer}");
            assert!(!answer.to_string().contains("R2FyZGVuLTd0cmVl"), "{answer}");
        }
    }

    /// Changing a wrong-subnet camera's address: this recorder's desktop
    /// only. The web portal, an assistant and another computer are refused
    /// before anything is looked up; the local desktop reaches the service.
    #[tokio::test]
    async fn camera_address_changes_are_for_this_recorders_desktop_only() {
        use super::NOT_ALLOWED;
        use crate::audit::Caller;
        use crate::discovery;
        let (state, handler, cfg_path) = handler_with_config("ip-fix-local", AppConfig::default());
        let request = |method: &str, params: Value| json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let methods = [
            ("camera.discovery.ip_fix_plan", json!({"candidate_id": "c"})),
            (
                "camera.discovery.ip_fix",
                json!({"candidate_id": "c", "confirm_mac": "bc:ba:c2:01:02:03",
                       "mode": "static", "address": "192.168.1.20",
                       "subnet_mask": "255.255.255.0", "gateway": "192.168.1.1",
                       "password_b64": "c2VjcmV0"}),
            ),
            ("camera.discovery.ip_fix_status", json!({"fix_id": "f"})),
            ("camera.discovery.ip_fix_cancel", json!({"fix_id": "f"})),
        ];
        let callers = [
            Caller::portal(),
            Caller {
                actor: "ana".into(),
                source: "192.168.1.40".into(),
                label: None,
            },
            Caller {
                actor: "unknown".into(),
                source: "local".into(),
                label: Some("assistant".into()),
            },
        ];
        let mut refused = Vec::new();
        let mut local = Vec::new();
        for (method, params) in &methods {
            for caller in &callers {
                refused.push(
                    handler
                        .dispatch_as(
                            &request(method, params.clone()),
                            IpcTransport::Protected,
                            caller,
                        )
                        .await,
                );
            }
            // Marked as a portal request, even on the local socket.
            let mut portal = params.clone();
            portal["_portal"] = json!(true);
            refused.push(dispatch(&handler, method, portal).await);
            local.push(dispatch(&handler, method, params.clone()).await);
        }
        let bad_mode = dispatch(
            &handler,
            "camera.discovery.ip_fix",
            json!({"candidate_id": "c", "confirm_mac": "x", "mode": "bootp"}),
        )
        .await;
        let bad_address = dispatch(
            &handler,
            "camera.discovery.ip_fix",
            json!({"candidate_id": "c", "confirm_mac": "x", "address": "camera"}),
        )
        .await;
        teardown(&state, &cfg_path).await;

        for answer in &refused {
            assert_eq!(answer["error"]["code"], NOT_ALLOWED, "{answer}");
            assert_eq!(
                answer["error"]["message"],
                discovery::ip_fix::LOCAL_ONLY,
                "{answer}"
            );
        }
        for answer in &local {
            let message = answer["error"]["message"].as_str().unwrap_or_default();
            assert_ne!(message, discovery::ip_fix::LOCAL_ONLY, "{answer}");
            assert!(message.contains("expired"), "{answer}");
        }
        assert!(bad_mode["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("static or dhcp"));
        assert!(bad_address["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("not an IPv4 address"));
    }

    #[tokio::test]
    async fn discovery_rejects_oversized_or_unknown_scopes_before_probing() {
        let (state, handler, cfg_path) = handler_with_config("disc-scope", AppConfig::default());
        let too_big = dispatch(
            &handler,
            "camera.discovery.start",
            json!({"scope": "cidr", "cidr": "10.0.0.0/16"}),
        )
        .await;
        let public = dispatch(
            &handler,
            "camera.discovery.start",
            json!({"scope": "cidr", "cidr": "8.8.8.0/24", "_portal": true}),
        )
        .await;
        let bad = dispatch(
            &handler,
            "camera.discovery.start",
            json!({"scope": "everything"}),
        )
        .await;
        let expired = dispatch(
            &handler,
            "camera.discovery.results",
            json!({"scan_id": "x"}),
        )
        .await;
        let interfaces = dispatch(&handler, "camera.discovery.interfaces", json!({})).await;
        teardown(&state, &cfg_path).await;

        assert!(
            too_big["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("1024"),
            "{too_big}"
        );
        assert!(
            public["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("private"),
            "{public}"
        );
        assert!(bad.get("error").is_some());
        assert!(expired.get("error").is_some());
        assert_eq!(interfaces["result"]["protocol_version"], 1);
        assert!(interfaces["result"]["interfaces"].is_array());
    }

    // `camera.discovery.add` and the web portal's `camera.add` reach the
    // same `add_camera`, so the limit below holds for them too.
    #[tokio::test]
    async fn the_free_tier_refuses_a_17th_camera() {
        let limit = crate::edition::FREE_CAMERA_LIMIT;
        let (state, handler, cfg_path) =
            handler_with_config("camera-limit", config_with_cameras(limit));

        let response = dispatch(&handler, "camera.add", new_camera_params("cam-extra")).await;
        let status = dispatch(&handler, "system.status", json!({})).await;
        let cameras = state.read().await.config.cameras.len();
        teardown(&state, &cfg_path).await;

        assert_eq!(
            response["error"]["code"],
            crate::edition::CAMERA_LIMIT_REACHED,
            "{response}"
        );
        assert_eq!(
            response["error"]["data"]["pricing_url"],
            crate::license::PRICING_URL
        );
        assert_eq!(response["error"]["data"]["camera_limit"], limit);
        assert_eq!(cameras, limit);
        assert_eq!(status["result"]["edition"], "free");
        assert_eq!(status["result"]["camera_limit"], limit);
        assert_eq!(status["result"]["license_status"], "free");
        assert!(status["result"]["license_kind"].is_null());
        assert!(status["result"]["license_days_remaining"].is_null());
        assert_eq!(status["result"]["license_is_expired"], false);
    }

    /// A handler whose license lives in a temporary folder and verifies with
    /// the test key.
    fn handler_with_license(
        name: &str,
        cfg: AppConfig,
    ) -> (
        Arc<RwLock<AppState>>,
        RpcHandler,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let (state, handler, cfg_path) = handler_with_config(name, cfg);
        let dir = crate::license::testing::temp_dir(name);
        state.try_write().unwrap().license = crate::license::testing::state(&dir);
        (state, handler, cfg_path, dir)
    }

    #[tokio::test]
    async fn a_32_camera_license_allows_up_to_32_and_removing_it_keeps_every_camera() {
        let (state, handler, cfg_path, dir) =
            handler_with_license("license-32", config_with_cameras(31));

        // Free: already over 16, so nothing more may be added.
        let refused_free = dispatch(&handler, "camera.add", new_camera_params("cam-a")).await;
        let imported = dispatch(
            &handler,
            "license.import_token",
            json!({"token": crate::license::testing::token(32)}),
        )
        .await;
        let added_32nd = dispatch(&handler, "camera.add", new_camera_params("cam-b")).await;
        let refused_33rd = dispatch(&handler, "camera.add", new_camera_params("cam-c")).await;
        let count_licensed = state.read().await.config.cameras.len();

        let removed = dispatch(&handler, "license.remove", json!({})).await;
        let (count_after, held_after, supervised) = {
            let st = state.read().await;
            (
                st.config.cameras.len(),
                st.config.cameras_over_limit.len(),
                st.supervisor_states().len(),
            )
        };
        let refused_after = dispatch(&handler, "camera.add", new_camera_params("cam-d")).await;
        let status = dispatch(&handler, "license.status", json!({})).await;
        teardown(&state, &cfg_path).await;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            refused_free["error"]["code"],
            crate::edition::CAMERA_LIMIT_REACHED,
            "{refused_free}"
        );
        assert_eq!(imported["result"]["status"], "active", "{imported}");
        assert_eq!(imported["result"]["max_cameras"], 32);
        assert!(added_32nd.get("error").is_none(), "{added_32nd}");
        assert_eq!(
            refused_33rd["error"]["code"],
            crate::edition::CAMERA_LIMIT_REACHED,
            "{refused_33rd}"
        );
        assert_eq!(refused_33rd["error"]["data"]["camera_limit"], 32);
        assert_eq!(count_licensed, 32);

        assert_eq!(removed["result"]["status"], "free", "{removed}");
        assert_eq!(count_after, 32, "removing the license stops no camera");
        assert_eq!(held_after, 0);
        assert!(supervised >= 1, "the added camera still runs");
        assert_eq!(refused_after["error"]["data"]["camera_limit"], 16);
        assert_eq!(status["result"]["grandfathered"], true);
        assert_eq!(status["result"]["camera_count"], 32);
        assert!(!dir.join(crate::license::LICENSE_FILE).exists());
    }

    #[tokio::test]
    async fn a_signed_trial_license_unlocks_its_tier_and_its_end_keeps_every_camera() {
        let (state, handler, cfg_path, dir) =
            handler_with_license("license-trial", config_with_cameras(20));
        let day = 24 * 60 * 60;
        let trial =
            crate::license::testing::trial_token(64, crate::license::now_epoch() + 30 * day);
        let imported = dispatch(&handler, "license.import_token", json!({"token": trial})).await;
        let added_in_trial = dispatch(&handler, "camera.add", new_camera_params("cam-t")).await;
        let system_in_trial = dispatch(&handler, "system.status", json!({})).await;
        let supervised_in_trial = state.read().await.supervisor_states().len();

        // The trial ends (here: the recorder reads an ended trial).
        std::fs::write(
            dir.join(crate::license::LICENSE_FILE),
            crate::license::testing::trial_token(64, 1_000_000),
        )
        .unwrap();
        let promoted = state
            .write()
            .await
            .set_license(crate::license::testing::state(&dir));
        let (count_after, held_after, supervised_after) = {
            let st = state.read().await;
            (
                st.config.cameras.len(),
                st.config.cameras_over_limit.len(),
                st.supervisor_states().len(),
            )
        };
        let refused_after = dispatch(&handler, "camera.add", new_camera_params("cam-u")).await;
        let status = dispatch(&handler, "license.status", json!({})).await;
        let system = dispatch(&handler, "system.status", json!({})).await;
        teardown(&state, &cfg_path).await;
        let _ = std::fs::remove_dir_all(&dir);

        let result = &imported["result"];
        assert_eq!(result["status"], "active", "{imported}");
        assert_eq!(result["kind"], "trial");
        assert_eq!(result["is_expired"], false);
        assert_eq!(result["days_remaining"], 30);
        assert_eq!(result["max_cameras"], 64);
        assert!(result["expires_at"].is_string());
        assert!(added_in_trial.get("error").is_none(), "{added_in_trial}");
        let in_trial = &system_in_trial["result"];
        assert_eq!(in_trial["license_status"], "active", "{system_in_trial}");
        assert_eq!(in_trial["license_tier"], 64);
        assert_eq!(in_trial["license_kind"], "trial");
        assert_eq!(in_trial["license_days_remaining"], 30);
        assert_eq!(in_trial["license_is_expired"], false);

        assert_eq!(promoted, 0);
        assert_eq!(count_after, 21, "an ended trial stops or removes no camera");
        assert_eq!(held_after, 0, "and holds none back");
        assert_eq!(
            supervised_after, supervised_in_trial,
            "every camera still runs"
        );
        assert_eq!(
            refused_after["error"]["code"],
            crate::edition::CAMERA_LIMIT_REACHED,
            "{refused_after}"
        );
        assert_eq!(refused_after["error"]["data"]["camera_limit"], 16);
        let result = &status["result"];
        assert_eq!(result["status"], "expired", "{status}");
        assert_eq!(result["kind"], "trial");
        assert_eq!(result["is_expired"], true);
        assert_eq!(result["days_remaining"], 0);
        assert_eq!(result["max_cameras"], 16);
        assert_eq!(result["grandfathered"], true);
        assert_eq!(result["camera_count"], 21);
        assert_eq!(system["result"]["license_status"], "expired");
        assert_eq!(system["result"]["license_kind"], "trial");
        assert_eq!(system["result"]["license_days_remaining"], 0);
        assert_eq!(system["result"]["license_is_expired"], true);
        assert_eq!(system["result"]["camera_limit"], 16);
        assert_eq!(system["result"]["edition"], "free");
    }

    #[tokio::test]
    async fn a_refused_license_changes_nothing_and_says_why() {
        let (state, handler, cfg_path, dir) =
            handler_with_license("license-refused", config_with_cameras(2));
        let other = crate::license::machine_id::from_os_identifier("elsewhere").unwrap();
        let foreign = crate::license::token::testing::token(
            &crate::license::token::testing::signing_key(1),
            &other,
            64,
        );
        let refused = dispatch(&handler, "license.import_token", json!({"token": foreign})).await;
        let garbage = dispatch(&handler, "license.import_token", json!({"token": "hello"})).await;
        let empty = dispatch(&handler, "license.import_token", json!({})).await;
        let machine = dispatch(&handler, "license.machine_id", json!({})).await;
        let status = dispatch(&handler, "license.status", json!({})).await;
        teardown(&state, &cfg_path).await;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            refused["error"]["code"],
            super::LICENSE_REFUSED,
            "{refused}"
        );
        assert!(refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("another machine"));
        assert_eq!(
            garbage["error"]["code"],
            super::LICENSE_REFUSED,
            "{garbage}"
        );
        assert!(empty.get("error").is_some(), "{empty}");
        assert_eq!(
            machine["result"]["machine_id"],
            crate::license::testing::machine().display()
        );
        assert_eq!(status["result"]["status"], "free");
        assert_eq!(status["result"]["max_cameras"], 16);
        assert_eq!(status["result"]["camera_count"], 2);
        assert_eq!(status["result"]["grandfathered"], false);
    }

    #[tokio::test]
    async fn online_activation_fails_cleanly_and_quickly_without_a_portal() {
        let (state, handler, cfg_path, dir) =
            handler_with_license("license-online", config_with_cameras(1));
        // Nothing listens on this port of this computer.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let portal = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let started = std::time::Instant::now();
        let failed = dispatch(
            &handler,
            "license.activate_online",
            json!({"key": "KEY-1", "portal_url": portal}),
        )
        .await;
        let elapsed = started.elapsed();
        let no_key = dispatch(&handler, "license.activate_online", json!({"key": " "})).await;
        let plain_http = dispatch(
            &handler,
            "license.activate_online",
            json!({"key": "KEY-1", "portal_url": "http://example.invalid"}),
        )
        .await;
        let cameras = state.read().await.config.cameras.len();
        teardown(&state, &cfg_path).await;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(failed["error"]["code"], super::LICENSE_REFUSED, "{failed}");
        assert!(elapsed < std::time::Duration::from_secs(16), "{elapsed:?}");
        assert!(no_key.get("error").is_some(), "{no_key}");
        assert!(plain_http.get("error").is_some(), "{plain_http}");
        assert_eq!(cameras, 1);
    }

    #[tokio::test]
    async fn without_a_loaded_license_the_license_methods_answer_without_failing_hard() {
        let (state, handler, cfg_path) =
            handler_with_config("license-unloaded", config_with_cameras(1));
        let status = dispatch(&handler, "license.status", json!({})).await;
        let machine = dispatch(&handler, "license.machine_id", json!({})).await;
        let removed = dispatch(&handler, "license.remove", json!({})).await;
        teardown(&state, &cfg_path).await;

        assert_eq!(status["result"]["status"], "free", "{status}");
        assert!(status["result"]["machine_id"].is_null());
        assert_eq!(
            machine["error"]["code"],
            super::LICENSE_REFUSED,
            "{machine}"
        );
        assert_eq!(removed["result"]["status"], "free", "{removed}");
    }

    #[tokio::test]
    async fn removing_a_camera_lets_a_held_one_run_and_held_ones_can_be_removed() {
        let mut config = config_with_cameras(crate::edition::FREE_CAMERA_LIMIT);
        for id in ["held-1", "held-2"] {
            let mut camera =
                nw_core::camera::CameraConfig::new(id, format!("rtsp://example.invalid/{id}"));
            camera.id = id.into();
            config.cameras_over_limit.push(camera);
        }
        let first = config.cameras[0].id.clone();
        let (state, handler, cfg_path) = handler_with_config("held-cameras", config);

        let status = dispatch(&handler, "system.status", json!({})).await;
        let removed = dispatch(&handler, "camera.remove", json!({"id": first})).await;
        let held_removed = dispatch(&handler, "camera.remove", json!({"id": "held-2"})).await;
        let (running, held) = {
            let st = state.read().await;
            (
                st.config
                    .cameras
                    .iter()
                    .map(|c| c.id.clone())
                    .collect::<Vec<_>>(),
                st.config.cameras_over_limit.len(),
            )
        };
        teardown(&state, &cfg_path).await;

        assert_eq!(status["result"]["cameras_over_limit"][0]["id"], "held-1");
        assert!(removed.get("error").is_none(), "{removed}");
        assert!(held_removed.get("error").is_none(), "{held_removed}");
        assert!(running.contains(&"held-1".to_string()), "{running:?}");
        assert_eq!(running.len(), crate::edition::FREE_CAMERA_LIMIT);
        assert_eq!(held, 0);
    }

    #[tokio::test]
    async fn a_desktop_view_lease_decodes_exactly_the_cameras_it_shows() {
        let _ = gstreamer::init();
        let mut config = AppConfig::default();
        let mut cam = nw_core::camera::CameraConfig::new("Cam", "rtsp://example.invalid/main");
        cam.id = "cam-lease".into();
        config.cameras.push(cam.clone());
        let (state, handler, cfg_path) = handler_with_config("view-lease", config);
        state.write().await.spawn_supervisor(&cam);

        let missing = dispatch(&handler, "view.update", json!({"camera_ids": []})).await;
        assert_eq!(error_code(&missing), -32602);
        let bad = dispatch(
            &handler,
            "view.update",
            json!({"client_id": "ui", "camera_ids": [1]}),
        )
        .await;
        assert_eq!(error_code(&bad), -32602);

        let shown = dispatch(
            &handler,
            "view.update",
            json!({"client_id": "ui", "camera_ids": ["cam-lease"]}),
        )
        .await;
        assert_eq!(shown["result"]["decoding"], 1);
        let none = dispatch(
            &handler,
            "view.update",
            json!({"client_id": "ui", "camera_ids": []}),
        )
        .await;
        assert_eq!(none["result"]["decoding"], 0);
        dispatch(
            &handler,
            "view.update",
            json!({"client_id": "ui", "camera_ids": ["cam-lease"]}),
        )
        .await;
        let released = dispatch(&handler, "view.release", json!({"client_id": "ui"})).await;
        assert_eq!(released["result"]["released"], true);
        assert_eq!(state.read().await.active_views(), 0);
        teardown(&state, &cfg_path).await;
    }

    #[tokio::test]
    async fn a_desktop_view_lease_can_listen_to_one_camera() {
        let _ = gstreamer::init();
        let mut config = AppConfig::default();
        // A file camera: the listener thread ends at once (live audio needs RTSP).
        let mut cam = nw_core::camera::CameraConfig::new("Cam", "/nonexistent/cam.mkv");
        cam.id = "cam-audio".into();
        config.cameras.push(cam);
        let (state, handler, cfg_path) = handler_with_config("view-audio", config);

        let listening = dispatch(
            &handler,
            "view.update",
            json!({"client_id": "ui", "camera_ids": [], "audio_camera_id": "cam-audio"}),
        )
        .await;
        assert_eq!(listening["result"]["listening"], "cam-audio");
        let silent = dispatch(
            &handler,
            "view.update",
            json!({"client_id": "ui", "camera_ids": []}),
        )
        .await;
        assert_eq!(
            silent["result"]["listening"],
            Value::Null,
            "absent: not listening"
        );
        let bad = dispatch(
            &handler,
            "view.update",
            json!({"client_id": "ui", "camera_ids": [], "audio_camera_id": 5}),
        )
        .await;
        assert_eq!(error_code(&bad), -32602);
        dispatch(
            &handler,
            "view.update",
            json!({"client_id": "ui", "camera_ids": [], "audio_camera_id": "cam-audio"}),
        )
        .await;
        dispatch(&handler, "view.release", json!({"client_id": "ui"})).await;
        assert_eq!(state.read().await.listening(), None, "released: silent");
        teardown(&state, &cfg_path).await;
    }

    #[tokio::test]
    async fn unknown_method_returns_method_not_found_and_echoes_id() {
        let (state, handler, cfg_path) = handler_with_config("unknown", AppConfig::default());

        let response = handler
            .dispatch(&json!({"jsonrpc": "2.0", "id": "abc", "method": "nope.missing"}))
            .await;
        let missing_method = handler.dispatch(&json!({"jsonrpc": "2.0", "id": 7})).await;
        teardown(&state, &cfg_path).await;

        assert_eq!(error_code(&response), -32601);
        assert_eq!(response["id"], "abc");
        assert!(response.get("result").is_none());
        assert_eq!(error_code(&missing_method), -32601);
        assert_eq!(missing_method["id"], 7);
    }

    #[tokio::test]
    async fn motion_and_events_methods_are_served() {
        let (state, handler, cfg_path) = handler_with_config(
            "events",
            config_with_camera("cam-ev", "rtsp://example.invalid/a"),
        );

        let motion = dispatch(&handler, "motion.configure", json!({})).await;
        let events = dispatch(&handler, "events.list", json!({})).await;
        let status = dispatch(&handler, "motion.status", json!({})).await;
        let unknown = dispatch(&handler, "events.nope", json!({})).await;
        teardown(&state, &cfg_path).await;

        assert_eq!(error_code(&motion), -32602, "camera_id is required");
        assert!(events["result"]["events"].is_array(), "{events}");
        assert_eq!(status["result"]["cameras"]["cam-ev"]["source"], "off");
        assert_eq!(error_code(&unknown), -32601);
    }

    #[test]
    fn a_client_never_names_the_watermark_user_itself() {
        use crate::export::watermark::USER_PARAM;
        let mut forged = json!({"camera_id": "cam", (USER_PARAM): "someone else"});
        name_watermark_user("export.start", Some(&mut forged), None);
        assert_eq!(forged, json!({"camera_id": "cam"}), "accounts off: removed");
        for method in ["export.start", "export.pack_start", "snapshot.capture"] {
            let mut params = json!({"camera_id": "cam", (USER_PARAM): "someone else"});
            name_watermark_user(method, Some(&mut params), Some("alice"));
            assert_eq!(params[USER_PARAM], "alice", "{method}");
        }
        let mut other = json!({"camera_id": "cam", (USER_PARAM): "someone else"});
        name_watermark_user("export.status", Some(&mut other), Some("alice"));
        assert!(other.get(USER_PARAM).is_none());
        name_watermark_user("export.start", None, Some("alice"));
        let mut not_an_object = json!([1]);
        name_watermark_user("export.start", Some(&mut not_an_object), Some("alice"));
        assert_eq!(not_an_object, json!([1]));
    }

    #[tokio::test]
    async fn camera_update_keeps_the_watermark_choice_unless_the_request_sets_it() {
        use nw_core::camera::WatermarkMode;
        let mut config = config_with_camera("cam-wm", "rtsp://example.invalid/a");
        config.cameras[0].watermark = WatermarkMode::On;
        let (state, handler, cfg_path) = handler_with_config("watermark", config);
        let mut edited = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();
        edited.as_object_mut().unwrap().remove("watermark");
        edited["name"] = json!("Renamed");
        let reply = dispatch(&handler, "camera.update", edited.clone()).await;
        assert!(reply["result"].is_object(), "{reply}");
        let kept = state.read().await.config.cameras[0].watermark;
        edited["watermark"] = json!("inherit");
        let reply = dispatch(&handler, "camera.update", edited.clone()).await;
        assert!(reply["result"].is_object(), "{reply}");
        let inherited = state.read().await.config.cameras[0].watermark;
        edited["watermark"] = json!("always");
        let refused = dispatch(&handler, "camera.update", edited).await;
        let after_refusal = state.read().await.config.cameras[0].watermark;
        teardown(&state, &cfg_path).await;

        assert_eq!(
            kept,
            WatermarkMode::On,
            "an older client never turns it off"
        );
        assert_eq!(inherited, WatermarkMode::Inherit);
        assert!(refused["error"].is_object(), "{refused}");
        assert_eq!(after_refusal, WatermarkMode::Inherit);
    }

    #[tokio::test]
    async fn config_get_shows_and_config_set_changes_the_watermark() {
        let (state, handler, cfg_path) = handler_with_config(
            "watermark-config",
            config_with_camera("cam-wmc", "rtsp://example.invalid/a"),
        );
        let got = dispatch(&handler, "config.get", json!({})).await;
        assert_eq!(
            got["result"]["exports"]["watermark"],
            json!({"enabled": false, "position": "top-right", "opacity": 80})
        );
        let set = dispatch(
            &handler,
            "config.set",
            json!({"exports": {"watermark": {"enabled": true, "opacity": 50}}}),
        )
        .await;
        assert!(set["result"].is_object(), "{set}");
        let bad = dispatch(
            &handler,
            "config.set",
            json!({"exports": {"watermark": {"position": "middle"}}}),
        )
        .await;
        let saved = state.read().await.config.exports.watermark.clone();
        teardown(&state, &cfg_path).await;

        assert!(bad["error"].is_object(), "{bad}");
        assert!(saved.enabled);
        assert_eq!(saved.opacity, 50);
        assert_eq!(saved.position, crate::export::watermark::Position::TopRight);
    }

    #[tokio::test]
    async fn camera_update_keeps_the_hardware_identity_and_the_auto_follow_choice() {
        let mut config = config_with_camera("cam-hw", "rtsp://192.0.2.10/a");
        config.cameras[0].hardware = Some(nw_core::camera::HardwareIdentity {
            mac: Some("bc:ba:c2:01:02:03".into()),
            ..Default::default()
        });
        config.cameras[0].auto_follow_ip = true;
        let (state, handler, cfg_path) = handler_with_config("keep-hw", config);
        let stored = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();
        // An older client: neither field.
        let mut old_client = stored.clone();
        old_client["name"] = json!("Renamed");
        old_client.as_object_mut().unwrap().remove("hardware");
        old_client.as_object_mut().unwrap().remove("auto_follow_ip");
        let kept = dispatch(&handler, "camera.update", old_client).await;
        let after_old = state.read().await.config.cameras[0].clone();
        // A client trying to set the identity, and turning auto-follow off.
        let mut edit = stored;
        edit["hardware"] = json!({"mac": "aa:aa:aa:aa:aa:a0"});
        edit["auto_follow_ip"] = json!(false);
        let changed = dispatch(&handler, "camera.update", edit).await;
        let after_edit = state.read().await.config.cameras[0].clone();
        // Showing another camera's picture: a rename accepts it as it is.
        let identities = Arc::clone(&state.read().await.identities);
        identities.mark_exchanged("cam-hw", "cam-other");
        let mut other_edit = serde_json::to_value(&after_edit).unwrap();
        other_edit["auto_follow_ip"] = json!(true);
        dispatch(&handler, "camera.update", other_edit.clone()).await;
        let not_renamed = state.read().await.config.cameras[0].hardware.is_some();
        other_edit["name"] = json!("Yard");
        dispatch(&handler, "camera.update", other_edit).await;
        let renamed = state.read().await.config.cameras[0].hardware.is_some();
        teardown(&state, &cfg_path).await;

        assert!(not_renamed && !renamed);
        assert!(kept["result"].is_object(), "{kept}");
        assert!(after_old.auto_follow_ip);
        assert_eq!(
            after_old.hardware.as_ref().and_then(|h| h.mac.as_deref()),
            Some("bc:ba:c2:01:02:03")
        );
        assert!(changed["result"].is_object(), "{changed}");
        assert!(!after_edit.auto_follow_ip);
        assert_eq!(
            after_edit.hardware.and_then(|h| h.mac).as_deref(),
            Some("bc:ba:c2:01:02:03"),
            "the identity is the recorder's own"
        );
    }

    #[tokio::test]
    async fn camera_add_keeps_a_cleaned_hardware_identity() {
        let (state, handler, cfg_path) = handler_with_config("add-hw", AppConfig::default());
        let mut request = new_camera_params("cam-new-hw");
        request["hardware"] = json!({"mac": "BC-BA-C2-01-02-03", "serial": " SN0001 "});
        request["auto_follow_ip"] = json!(true);
        let added = dispatch(&handler, "camera.add", request).await;
        let mut junk = new_camera_params("cam-junk-hw");
        junk["hardware"] = json!({"model": "C1"});
        let junk_added = dispatch(&handler, "camera.add", junk).await;
        let cameras = state.read().await.config.cameras.clone();
        teardown(&state, &cfg_path).await;

        assert!(added["result"].is_object(), "{added}");
        assert!(junk_added["result"].is_object(), "{junk_added}");
        let hardware = cameras[0].hardware.clone().unwrap();
        assert_eq!(hardware.mac.as_deref(), Some("bc:ba:c2:01:02:03"));
        assert_eq!(hardware.serial.as_deref(), Some("SN0001"));
        assert!(cameras[0].auto_follow_ip);
        assert_eq!(
            cameras[1].hardware, None,
            "a model alone identifies nothing"
        );
    }

    #[tokio::test]
    async fn camera_relocate_methods_check_their_parameters() {
        let (state, handler, cfg_path) = handler_with_config(
            "relocate",
            config_with_camera("cam-rel", "rtsp://192.0.2.10/a"),
        );
        state
            .write()
            .await
            .pretend_camera_state("cam-rel", "streaming");
        let listed = dispatch(&handler, "camera.relocate.list", json!({})).await;
        let no_id = dispatch(&handler, "camera.relocate.find", json!({})).await;
        let bad_ip = dispatch(
            &handler,
            "camera.relocate.apply",
            json!({"camera_id": "cam-rel", "new_ip": "cam.local"}),
        )
        .await;
        let not_pending = dispatch(
            &handler,
            "camera.relocate.apply",
            json!({"camera_id": "cam-rel", "new_ip": "192.0.2.77"}),
        )
        .await;
        let online = dispatch(
            &handler,
            "camera.relocate.find",
            json!({"camera_id": "cam-rel"}),
        )
        .await;
        let dismissed = dispatch(
            &handler,
            "camera.relocate.dismiss",
            json!({"camera_id": "cam-rel", "new_ip": "192.0.2.77"}),
        )
        .await;
        let unknown = dispatch(&handler, "camera.relocate.nope", json!({})).await;
        let url = state.read().await.config.cameras[0].url.clone();
        teardown(&state, &cfg_path).await;

        assert_eq!(
            listed["result"],
            json!({"pending": [], "moved": [], "revision": 0})
        );
        assert_eq!(error_code(&no_id), -32602);
        assert_eq!(error_code(&bad_ip), -32602);
        assert!(not_pending["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no longer suggested"));
        assert!(online["error"]["message"]
            .as_str()
            .unwrap()
            .contains("online"));
        assert_eq!(dismissed["result"], json!({"ok": true}));
        assert_eq!(error_code(&unknown), -32601);
        assert_eq!(url, "rtsp://192.0.2.10/a", "nothing moved");
    }

    #[test]
    fn the_relocate_methods_need_an_administrator() {
        use crate::accounts::{access::required_role, Role};
        for method in [
            "camera.relocate.list",
            "camera.relocate.apply",
            "camera.relocate.dismiss",
            "camera.relocate.find",
        ] {
            assert_eq!(required_role(method), Role::Admin, "{method}");
        }
    }

    #[tokio::test]
    async fn camera_update_keeps_motion_and_onvif_settings_it_does_not_carry() {
        let mut config = config_with_camera("cam-keep", "rtsp://example.invalid/a");
        config.cameras[0].motion.source = nw_core::camera::MotionSource::Onvif;
        config.cameras[0].onvif = Some(nw_core::camera::OnvifEndpoint {
            device_url: "http://192.0.2.1/onvif/device_service".into(),
            events_url: None,
            ptz_url: None,
            allow_password_text: false,
        });
        let (state, handler, cfg_path) = handler_with_config("keep", config);
        let mut edited = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();
        edited["name"] = json!("Renamed");
        edited.as_object_mut().unwrap().remove("motion");
        edited.as_object_mut().unwrap().remove("onvif");
        let reply = dispatch(&handler, "camera.update", edited).await;
        let cam = state.read().await.config.cameras[0].clone();
        teardown(&state, &cfg_path).await;

        assert!(reply["result"].is_object(), "{reply}");
        assert_eq!(cam.name, "Renamed");
        assert_eq!(cam.motion.source, nw_core::camera::MotionSource::Onvif);
        assert!(cam.onvif.is_some());
    }

    #[tokio::test]
    async fn camera_update_keeps_the_password_text_choice_unless_the_request_sets_it() {
        let mut config = config_with_camera("cam-pt", "rtsp://192.0.2.1/a");
        config.cameras[0].onvif = Some(nw_core::camera::OnvifEndpoint {
            device_url: "http://192.0.2.1/onvif/device_service".into(),
            events_url: None,
            ptz_url: None,
            allow_password_text: true,
        });
        let (state, handler, cfg_path) = handler_with_config("pt", config);
        let stored = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();

        // An older client sends the onvif object without the setting.
        let mut older = stored.clone();
        older["onvif"] = json!({"device_url": "http://192.0.2.1/onvif/device_service"});
        older["name"] = json!("Older");
        let reply = dispatch(&handler, "camera.update", older).await;
        assert!(reply["result"].is_object(), "{reply}");
        let kept = state.read().await.config.cameras[0].onvif.clone().unwrap();

        // The desktop sets it off explicitly.
        let mut cleared = stored.clone();
        cleared["onvif"] = json!({
            "device_url": "http://192.0.2.1/onvif/device_service",
            "allow_password_text": false
        });
        cleared["name"] = json!("Cleared");
        let reply = dispatch(&handler, "camera.update", cleared).await;
        assert!(reply["result"].is_object(), "{reply}");
        let off = state.read().await.config.cameras[0].onvif.clone().unwrap();
        teardown(&state, &cfg_path).await;

        assert!(kept.allow_password_text, "omitted: kept");
        assert!(!off.allow_password_text, "set off: off");
    }

    #[tokio::test]
    async fn certificate_trust_is_kept_by_edits_and_changed_by_its_own_methods_only() {
        use crate::camera_tls::{fingerprint, verdict, Verdict};
        const LOCATION: &str = "rtsps://192.0.2.20/a";
        let first = fingerprint(b"first certificate");
        let mut config = config_with_camera("cam-tls-rpc", LOCATION);
        config.cameras[0].tls.pinned_sha256 = Some(first.clone());
        let (state, handler, cfg_path) = handler_with_config("tls-rpc", config);
        let stored = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();
        let id = json!({"id": "cam-tls-rpc"});
        let saved_pin = || {
            AppConfig::load_or_default(&cfg_path)
                .unwrap()
                .cameras
                .first()
                .and_then(|camera| camera.tls.pinned_sha256.clone())
        };

        let status = dispatch(&handler, "camera.certificate.status", id.clone()).await;
        assert_eq!(
            status["result"],
            json!({"pinned_sha256": first, "rejected_sha256": null, "skip_check": false})
        );
        // An older client's edit (no `tls`) keeps it all.
        let mut older = stored.clone();
        older.as_object_mut().unwrap().remove("tls");
        older["name"] = json!("Older");
        assert!(dispatch(&handler, "camera.update", older).await["result"].is_object());
        assert_eq!(
            state.read().await.config.cameras[0].tls.pinned_sha256,
            Some(first.clone())
        );
        // An edit cannot set the pin; it sets the skip option.
        let mut edited = stored.clone();
        edited["tls"] = json!({"pinned_sha256": fingerprint(b"forged"), "skip_check": true});
        assert!(dispatch(&handler, "camera.update", edited).await["result"].is_object());
        let tls = state.read().await.config.cameras[0].tls.clone();
        assert_eq!(tls.pinned_sha256, Some(first.clone()));
        assert!(tls.skip_check);
        let mut checked = stored.clone();
        checked["tls"] = json!({"skip_check": false});
        assert!(dispatch(&handler, "camera.update", checked).await["result"].is_object());
        assert!(!state.read().await.config.cameras[0].tls.skip_check);

        // The camera presents another certificate: refused, the pin kept.
        let second = fingerprint(b"second certificate");
        assert!(matches!(
            verdict(LOCATION, b"second certificate", true),
            Verdict::Reject { .. }
        ));
        let status = dispatch(&handler, "camera.certificate.status", id.clone()).await;
        assert_eq!(status["result"]["rejected_sha256"], json!(second));
        assert_eq!(status["result"]["pinned_sha256"], json!(first));
        // Only the certificate presented can be accepted.
        let other = dispatch(
            &handler,
            "camera.certificate.accept",
            json!({"id": "cam-tls-rpc", "sha256": fingerprint(b"other")}),
        )
        .await;
        assert_eq!(error_code(&other), -32602);
        let accepted = dispatch(
            &handler,
            "camera.certificate.accept",
            json!({"id": "cam-tls-rpc", "sha256": second.replace(':', "").to_lowercase()}),
        )
        .await;
        assert_eq!(
            accepted["result"]["pinned_sha256"],
            json!(second),
            "{accepted}"
        );
        assert_eq!(accepted["result"]["rejected_sha256"], Value::Null);
        assert_eq!(saved_pin(), Some(second.clone()));
        assert_eq!(
            verdict(LOCATION, b"second certificate", true),
            Verdict::Accept
        );

        // Reset: the next connection pins what it is shown, saved within a second.
        let reset = dispatch(&handler, "camera.certificate.reset", id.clone()).await;
        assert_eq!(reset["result"]["pinned_sha256"], Value::Null, "{reset}");
        assert_eq!(saved_pin(), None);
        assert_eq!(
            verdict(LOCATION, b"third certificate", true),
            Verdict::Accept
        );
        state.write().await.save_certificate_pins();
        let third = fingerprint(b"third certificate");
        assert_eq!(saved_pin(), Some(third.clone()));

        // Moved to another address: another camera, no pin.
        let mut moved = stored.clone();
        moved["url"] = json!("rtsps://192.0.2.21/a");
        assert!(dispatch(&handler, "camera.update", moved).await["result"].is_object());
        assert_eq!(state.read().await.config.cameras[0].tls.pinned_sha256, None);
        assert_eq!(crate::camera_tls::status("cam-tls-rpc").pinned_sha256, None);
        // Its pipelines still reaching the old address are refused, not
        // taken for a connection test.
        assert_eq!(verdict(LOCATION, b"intercepted", true), Verdict::Refuse);
        let unknown = dispatch(
            &handler,
            "camera.certificate.status",
            json!({"id": "no-such-camera"}),
        )
        .await;
        teardown(&state, &cfg_path).await;
        crate::camera_tls::forget("cam-tls-rpc");
        assert_eq!(error_code(&unknown), -32602);
    }

    #[tokio::test]
    async fn the_security_check_answers_at_once_for_each_camera_without_secrets() {
        use base64::Engine as _;
        let mut config = config_with_camera(
            "cam-sec-url",
            "rtsp://ops:Long-Unique-Secret-4@192.168.7.64:554/live",
        );
        let mut weak = nw_core::camera::CameraConfig::new("Weak", "rtsp://192.168.7.65/live");
        weak.id = "cam-sec-weak".into();
        weak.username = Some("admin".into());
        weak.password_b64 = Some(base64::engine::general_purpose::STANDARD.encode("admin"));
        config.cameras.push(weak);
        let mut usb = nw_core::camera::CameraConfig::new("Desk", "/dev/video0");
        usb.id = "cam-sec-usb".into();
        config.cameras.push(usb);
        let (state, handler, cfg_path) = handler_with_config("security-check", config);

        let weak = dispatch(
            &handler,
            "camera.security.report",
            json!({"id": "cam-sec-weak"}),
        )
        .await;
        let all = dispatch(&handler, "camera.security.report_all", json!({})).await;
        let unknown = dispatch(
            &handler,
            "camera.security.report",
            json!({"id": "no-such-camera"}),
        )
        .await;
        let missing = dispatch(&handler, "camera.security.report", json!({})).await;
        let refresh_unknown = dispatch(
            &handler,
            "camera.security.refresh",
            json!({"id": "no-such-camera"}),
        )
        .await;
        let refresh = dispatch(
            &handler,
            "camera.security.refresh",
            json!({"id": "cam-sec-usb"}),
        )
        .await;
        let again = dispatch(&handler, "camera.security.refresh", json!({})).await;
        teardown(&state, &cfg_path).await;

        assert_eq!(weak["result"]["camera_id"], "cam-sec-weak", "{weak}");
        assert_eq!(weak["result"]["overall"], "critical");
        assert_eq!(weak["result"]["findings"][0]["check"], "default_password");
        assert_eq!(weak["result"]["findings"][0]["severity"], "critical");
        let reports = all["result"].as_object().unwrap();
        assert_eq!(reports.len(), 3);
        assert_eq!(reports["cam-sec-usb"]["overall"], "not_applicable");
        assert_eq!(
            reports["cam-sec-url"]["findings"][0]["severity"], "ok",
            "a long unique password in the URL"
        );
        let text = all.to_string();
        for secret in [
            "Long-Unique-Secret-4",
            "YWRtaW4=",
            "192.168.7.64",
            "192.168.7.65",
            "rtsp://ops",
            "rtsp://192",
        ] {
            assert!(!text.contains(secret), "{secret} leaked");
        }
        assert_eq!(error_code(&unknown), -32602);
        assert_eq!(error_code(&missing), -32602);
        assert_eq!(error_code(&refresh_unknown), -32602);
        assert_eq!(
            refresh["result"],
            json!({"started": true, "retry_after_secs": 0})
        );
        assert_eq!(again["result"]["started"], false);
        assert!(again["result"]["retry_after_secs"].as_u64().unwrap() >= 1);
    }

    #[tokio::test]
    async fn a_new_camera_may_bring_a_pin_in_any_usual_form_but_not_a_malformed_one() {
        let (state, handler, cfg_path) = handler_with_config("tls-add", AppConfig::default());
        let pin = crate::camera_tls::fingerprint(b"restored");
        let mut params = new_camera_params("cam-tls-add");
        params["url"] = json!("rtsps://192.0.2.22/a");
        params["tls"] = json!({"pinned_sha256": pin.replace(':', "").to_lowercase()});
        let added = dispatch(&handler, "camera.add", params.clone()).await;
        params["id"] = json!("cam-tls-bad");
        params["url"] = json!("rtsps://192.0.2.23/a");
        params["tls"] = json!({"pinned_sha256": "not a fingerprint"});
        let bad = dispatch(&handler, "camera.add", params).await;
        teardown(&state, &cfg_path).await;
        crate::camera_tls::forget("cam-tls-add");

        assert_eq!(
            added["result"]["tls"]["pinned_sha256"],
            json!(pin),
            "{added}"
        );
        assert_eq!(error_code(&bad), -32602);
    }

    #[tokio::test]
    async fn always_decode_is_kept_when_left_out_checked_and_restarts_nothing() {
        let mut config = config_with_camera("cam-always", "rtsp://example.invalid/a");
        config.cameras[0].sub_url = Some("rtsp://example.invalid/b".into());
        let (state, handler, cfg_path) = handler_with_config("always", config);
        let stored = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();

        let mut chosen = stored.clone();
        chosen["always_decode"] = json!(["sub"]);
        let reply = dispatch(&handler, "camera.update", chosen).await;
        assert!(reply["result"].is_object(), "{reply}");
        // An edit from a client that does not know the field keeps it.
        let mut renamed = stored.clone();
        renamed["name"] = json!("Renamed");
        renamed.as_object_mut().unwrap().remove("always_decode");
        dispatch(&handler, "camera.update", renamed).await;
        let kept = state.read().await.config.cameras[0].always_decode.clone();
        let mut bad = stored.clone();
        bad["always_decode"] = json!(["third"]);
        let unknown = dispatch(&handler, "camera.update", bad.clone()).await;
        bad["always_decode"] = json!(["sub", "sub"]);
        let twice = dispatch(&handler, "camera.update", bad).await;
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        teardown(&state, &cfg_path).await;

        assert_eq!(kept, vec!["sub".to_owned()]);
        assert_eq!(error_code(&unknown), -32602, "{unknown}");
        assert_eq!(error_code(&twice), -32602, "{twice}");
        assert_eq!(saved["cameras"][0]["always_decode"], json!(["sub"]));
    }

    #[tokio::test]
    async fn privacy_masks_are_kept_when_left_out_checked_and_saved() {
        let config = config_with_camera("cam-masks", "rtsp://example.invalid/a");
        let (state, handler, cfg_path) = handler_with_config("masks", config);
        let stored = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();
        assert!(stored.get("privacy_masks").is_none(), "none: not written");

        let mut masked = stored.clone();
        masked["privacy_masks"] = json!([
            {"name": "Window", "shape": "rect", "points": [[0.5, 0.0], [1.0, 0.5]]},
            {"shape": "polygon", "points": [[0.0, 0.5], [0.5, 0.5], [0.25, 1.0]]}
        ]);
        let reply = dispatch(&handler, "camera.update", masked).await;
        assert!(reply["result"].is_object(), "{reply}");
        // A client that does not know masks never removes them.
        let mut renamed = stored.clone();
        renamed["name"] = json!("Renamed");
        renamed.as_object_mut().unwrap().remove("privacy_masks");
        dispatch(&handler, "camera.update", renamed).await;
        let kept = state.read().await.config.cameras[0].privacy_masks.clone();
        let mut bad = stored.clone();
        bad["privacy_masks"] = json!([{"shape": "rect", "points": [[0.5, 0.0], [1.5, 0.5]]}]);
        let outside = dispatch(&handler, "camera.update", bad.clone()).await;
        bad["privacy_masks"] = json!([{"shape": "polygon", "points": [[0.1, 0.1], [0.2, 0.2]]}]);
        let two_points = dispatch(&handler, "camera.update", bad.clone()).await;
        bad["privacy_masks"] = json!([{"shape": "rect", "points": [[0.1, 0.1], [0.2, 0.2]]}]);
        bad["url"] = json!("/dev/video0");
        let device = dispatch(&handler, "camera.update", bad).await;
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        // An explicit empty list removes them.
        let mut cleared = stored.clone();
        cleared["privacy_masks"] = json!([]);
        dispatch(&handler, "camera.update", cleared).await;
        let removed = state.read().await.config.cameras[0].privacy_masks.clone();
        teardown(&state, &cfg_path).await;

        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].name, "Window");
        assert_eq!(error_code(&outside), -32602, "{outside}");
        assert!(
            outside.to_string().contains("inside the picture"),
            "{outside}"
        );
        assert_eq!(error_code(&two_points), -32602, "{two_points}");
        assert_eq!(error_code(&device), -32602, "{device}");
        assert!(device.to_string().contains("cannot be masked"), "{device}");
        assert_eq!(
            saved["cameras"][0]["privacy_masks"][0]["shape"],
            json!("rect")
        );
        assert_eq!(saved["cameras"][0]["name"], json!("Renamed"));
        assert!(removed.is_empty());
    }

    /// A native view opened before its camera's masks changed may read the
    /// camera on a connection of its own (an HTTP or file camera): it is
    /// stopped, so it never goes on showing the picture without the masks.
    #[tokio::test]
    async fn a_change_of_masks_stops_the_cameras_native_views() {
        let mut config = config_with_camera("cam-view", "http://example.invalid/video.mjpg");
        config.cameras.push(nw_core::camera::CameraConfig {
            id: "cam-other".into(),
            ..nw_core::camera::CameraConfig::new("Other", "http://example.invalid/other.mjpg")
        });
        let cfg_path = test_config_path("mask-views");
        let _ = std::fs::remove_file(&cfg_path);
        let state = Arc::new(RwLock::new(AppState::new(
            config,
            cfg_path.clone(),
            HwAccelKind::Software,
        )));
        let viewers = test_viewer_manager();
        let handler = RpcHandler::new(Arc::clone(&state), Arc::clone(&viewers), test_aggregator());
        for (session, camera) in [
            ("vw-1", "cam-view"),
            ("vw-2", "cam-view"),
            ("vw-3", "cam-other"),
        ] {
            viewers.insert(
                session,
                crate::viewer::session::ViewerSession::idle(session, camera),
            );
        }
        let stored = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();
        let mut renamed = stored.clone();
        renamed["name"] = json!("Renamed");
        dispatch(&handler, "camera.update", renamed.clone()).await;
        let after_rename = viewers.session_count();
        let mut masked = renamed;
        masked["privacy_masks"] = json!([{"shape": "rect", "points": [[0.0, 0.0], [0.5, 0.5]]}]);
        let reply = dispatch(&handler, "camera.update", masked).await;
        let after_masks = viewers.session_count();
        teardown(&state, &cfg_path).await;

        assert!(reply["result"].is_object(), "{reply}");
        assert_eq!(after_rename, 3, "other edits leave views alone");
        assert_eq!(after_masks, 1, "only the other camera's view is left");
        assert!(viewers.detach("vw-3").is_ok());
    }

    #[tokio::test]
    async fn editing_a_camera_keeps_its_place_on_the_wall_and_saves_motion() {
        let mut config = config_with_camera("cam-place", "rtsp://example.invalid/a");
        config.cameras[0].wall_position = Some(nw_core::camera::WallPosition {
            page: 1,
            row: 2,
            col: 3,
            row_span: 1,
            col_span: 1,
        });
        let placed = config.cameras[0].wall_position.clone();
        let (state, handler, cfg_path) = handler_with_config("place", config);
        let stored = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();

        // The camera dialog sends no position (or a null one) with its edit.
        let mut edited = stored.clone();
        edited["name"] = json!("Renamed");
        edited["wall_position"] = Value::Null;
        dispatch(&handler, "camera.update", edited).await;
        let mut motion_only = stored.clone();
        motion_only.as_object_mut().unwrap().remove("wall_position");
        motion_only["name"] = json!("Renamed");
        motion_only["motion"]["source"] = json!("onvif");
        let reply = dispatch(&handler, "camera.update", motion_only).await;
        let after = state.read().await.config.cameras[0].clone();
        // An explicit position still applies.
        let mut moved = serde_json::to_value(&after).unwrap();
        moved["wall_position"] = json!({"page": 0, "row": 0, "col": 0});
        dispatch(&handler, "camera.update", moved).await;
        let last = state.read().await.config.cameras[0].clone();
        teardown(&state, &cfg_path).await;

        assert!(reply["result"].is_object(), "{reply}");
        assert_eq!(after.wall_position, placed, "edits never move a camera");
        assert_eq!(after.motion.source, nw_core::camera::MotionSource::Onvif);
        assert_eq!(after.name, "Renamed");
        assert_eq!(
            last.wall_position.map(|p| (p.page, p.row, p.col)),
            Some((0, 0, 0))
        );
    }

    #[tokio::test]
    async fn camera_list_returns_configured_cameras() {
        let (state, handler, cfg_path) = handler_with_config(
            "list",
            config_with_camera("cam-list", "rtsp://example.invalid/a"),
        );

        let response = dispatch(&handler, "camera.list", json!({})).await;
        teardown(&state, &cfg_path).await;

        let cams = response["result"].as_array().expect("array result");
        assert_eq!(cams.len(), 1);
        assert_eq!(cams[0]["id"], "cam-list");
        assert_eq!(cams[0]["url"], "rtsp://example.invalid/a");
        assert!(
            !cfg_path.exists(),
            "camera.list must not persist the config"
        );
    }

    #[tokio::test]
    async fn camera_list_is_empty_array_without_cameras() {
        let (state, handler, cfg_path) = handler_with_config("list-empty", AppConfig::default());

        let response = dispatch(&handler, "camera.list", json!({})).await;
        teardown(&state, &cfg_path).await;

        assert_eq!(response["result"], json!([]));
    }

    #[tokio::test]
    async fn camera_remove_rejects_missing_and_unknown_ids() {
        let (state, handler, cfg_path) = handler_with_config(
            "remove-invalid",
            config_with_camera("cam-keep", "rtsp://example.invalid/a"),
        );

        let missing = dispatch(&handler, "camera.remove", json!({})).await;
        let non_string = dispatch(&handler, "camera.remove", json!({"id": 42})).await;
        let unknown = dispatch(&handler, "camera.remove", json!({"id": "cam-ghost"})).await;
        let remaining = state.read().await.config.cameras.len();
        let persisted = cfg_path.exists();
        teardown(&state, &cfg_path).await;

        assert_eq!(error_code(&missing), -32602);
        assert_eq!(missing["error"]["message"], "Missing 'id'");
        assert_eq!(error_code(&non_string), -32602);
        assert_eq!(error_code(&unknown), -32602);
        assert_eq!(unknown["error"]["message"], "Camera not found");
        assert_eq!(remaining, 1, "failed removals must not mutate state");
        assert!(!persisted, "failed removals must not write config");
    }

    #[tokio::test]
    async fn camera_remove_drops_known_camera_and_persists() {
        let (state, handler, cfg_path) = handler_with_config(
            "remove-known",
            config_with_camera("cam-gone", "rtsp://example.invalid/a"),
        );

        let response = dispatch(&handler, "camera.remove", json!({"id": "cam-gone"})).await;
        let remaining = state.read().await.config.cameras.len();
        let on_disk = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        teardown(&state, &cfg_path).await;

        assert_eq!(response["result"], json!({ "removed": true }));
        assert_eq!(remaining, 0);
        assert!(
            !on_disk.contains("cam-gone"),
            "removed camera must not be persisted, got {on_disk}"
        );
    }

    #[tokio::test]
    async fn removing_a_camera_keeps_its_hosted_settings_for_its_return() {
        let (state, handler, cfg_path) = handler_with_config(
            "remove-hosted",
            config_with_camera("cam-back", "rtsp://example.invalid/a"),
        );
        state.write().await.config.plugins = serde_json::from_value(json!({
            "servers": [
                {"id": "hosted.nw.counter", "address": "quic:v1.example.test:443",
                 "managed": {"service": "nw.counter", "instance": "v1.example.test"}},
                {"id": "motion", "address": "unix:/tmp/nw-remove-test.sock"}],
            "bindings": [
                {"server": "hosted.nw.counter", "camera_id": "cam-back", "config": {"lane": 4}},
                {"server": "motion", "camera_id": "cam-back"}]
        }))
        .unwrap();

        let response = dispatch(&handler, "camera.remove", json!({"id": "cam-back"})).await;
        let bindings = state.read().await.config.plugins.bindings.clone();
        teardown(&state, &cfg_path).await;

        assert_eq!(response["result"], json!({ "removed": true }));
        assert_eq!(bindings.len(), 1, "an ordinary plugin's binding goes");
        assert_eq!(bindings[0].server, "hosted.nw.counter");
        assert!(bindings[0].withdrawn && !bindings[0].enabled);
        assert!(bindings[0].withdrawn_at.is_some());
        assert_eq!(bindings[0].config, json!({"lane": 4}));
    }

    #[tokio::test]
    async fn camera_set_positions_validates_shape_and_ids() {
        let (state, handler, cfg_path) = handler_with_config(
            "positions-invalid",
            config_with_camera("cam-pos", "rtsp://example.invalid/a"),
        );

        let not_array = dispatch(&handler, "camera.set_positions", json!({"id": "cam-pos"})).await;
        let missing_id = dispatch(
            &handler,
            "camera.set_positions",
            json!([{"wall_position": {"page": 1, "row": 0, "col": 0}}]),
        )
        .await;
        let position = state.read().await.config.cameras[0].wall_position.clone();
        teardown(&state, &cfg_path).await;

        assert_eq!(error_code(&not_array), -32602);
        assert_eq!(not_array["error"]["message"], "Expected array");
        assert_eq!(error_code(&missing_id), -32602);
        assert_eq!(missing_id["error"]["message"], "Missing 'id' in entry");
        assert!(
            position.is_none(),
            "rejected requests must not move cameras"
        );
    }

    #[tokio::test]
    async fn camera_set_positions_clamps_tile_spans() {
        let (state, handler, cfg_path) = handler_with_config(
            "positions-spans",
            config_with_camera("cam-pos", "rtsp://example.invalid/a"),
        );

        let response = dispatch(
            &handler,
            "camera.set_positions",
            json!([{"id": "cam-pos", "wall_position": {
                "page": 0, "row": 0, "col": 0, "row_span": 0, "col_span": 9_999_999_999u64
            }}]),
        )
        .await;
        let position = state.read().await.config.cameras[0].wall_position.clone();
        teardown(&state, &cfg_path).await;

        assert_eq!(response["result"], json!({ "ok": true }));
        let position = position.expect("position saved");
        assert_eq!(position.row_span, 1, "a zero span is one cell");
        assert_eq!(
            position.col_span, 1,
            "a span that does not fit u32 falls back to one cell"
        );
    }

    #[tokio::test]
    async fn camera_set_positions_updates_known_ids_and_ignores_unknown() {
        let (state, handler, cfg_path) = handler_with_config(
            "positions-apply",
            config_with_camera("cam-pos", "rtsp://example.invalid/a"),
        );

        let response = dispatch(
            &handler,
            "camera.set_positions",
            json!([
                {"id": "cam-ghost", "wall_position": {"page": 9, "row": 9, "col": 9}},
                {"id": "cam-pos", "wall_position": {"page": 2, "row": 1, "col": 3, "row_span": 2}},
            ]),
        )
        .await;
        let after_apply = state.read().await.config.cameras.clone();
        let cleared = dispatch(
            &handler,
            "camera.set_positions",
            json!([{"id": "cam-pos", "wall_position": null}]),
        )
        .await;
        let after_null = state.read().await.config.cameras[0].wall_position.clone();
        let persisted = cfg_path.exists();
        teardown(&state, &cfg_path).await;

        assert_eq!(response["result"], json!({ "ok": true }));
        assert_eq!(after_apply.len(), 1, "unknown ids must not add cameras");
        assert_eq!(
            after_apply[0].wall_position,
            Some(nw_core::camera::WallPosition {
                page: 2,
                row: 1,
                col: 3,
                row_span: 2,
                col_span: 1,
            })
        );
        assert_eq!(cleared["result"], json!({ "ok": true }));
        assert_eq!(
            after_null, after_apply[0].wall_position,
            "non-object wall_position leaves the existing position untouched"
        );
        assert!(persisted, "successful set_positions must save config");
    }

    #[tokio::test]
    async fn camera_set_quality_validates_id_and_skips_sub_without_substream() {
        let (state, handler, cfg_path) = handler_with_config(
            "quality",
            config_with_camera("cam-main-only", "rtsp://example.invalid/a"),
        );

        let missing = dispatch(&handler, "camera.set_quality", json!({"sub": true})).await;
        let unknown = dispatch(
            &handler,
            "camera.set_quality",
            json!({"id": "cam-ghost", "sub": true}),
        )
        .await;
        let no_substream = dispatch(
            &handler,
            "camera.set_quality",
            json!({"id": "cam-main-only", "sub": true}),
        )
        .await;
        let supervisors = state.read().await.supervisor_states();
        teardown(&state, &cfg_path).await;

        assert_eq!(error_code(&missing), -32602);
        assert_eq!(missing["error"]["message"], "Missing 'id'");
        assert_eq!(error_code(&unknown), -32603);
        assert_eq!(unknown["error"]["message"], "Camera not found");
        assert_eq!(no_substream["result"], json!({ "ok": true }));
        assert!(
            supervisors.is_empty(),
            "sub request without a substream must not restart the supervisor"
        );
    }

    #[tokio::test]
    async fn camera_set_stream_accepts_listed_streams_and_rejects_unknown_ones() {
        let mut cfg = config_with_camera("cam-streams", "rtsp://example.invalid/s1");
        cfg.cameras[0].streams = vec![
            nw_core::camera::CameraStream {
                id: "1".into(),
                name: "Main".into(),
                url: "rtsp://example.invalid/s1".into(),
                width: Some(1920),
                height: Some(1080),
            },
            nw_core::camera::CameraStream {
                id: "2".into(),
                name: "Third".into(),
                url: "rtsp://example.invalid/s3".into(),
                width: Some(320),
                height: Some(180),
            },
        ];
        let (state, handler, cfg_path) = handler_with_config("set-stream", cfg);

        let missing = dispatch(&handler, "camera.set_stream", json!({"id": "cam-streams"})).await;
        let unknown = dispatch(
            &handler,
            "camera.set_stream",
            json!({"id": "cam-streams", "stream": "7"}),
        )
        .await;
        let ghost = dispatch(
            &handler,
            "camera.set_stream",
            json!({"id": "cam-ghost", "stream": "1"}),
        )
        .await;
        // Stream 1 is the URL already in use (no sub stream): accepted, no restart.
        let same_url = dispatch(
            &handler,
            "camera.set_stream",
            json!({"id": "cam-streams", "stream": "1"}),
        )
        .await;
        let supervisors = state.read().await.supervisor_states();
        teardown(&state, &cfg_path).await;

        assert_eq!(error_code(&missing), -32602);
        assert_eq!(missing["error"]["message"], "Missing 'stream'");
        assert_eq!(error_code(&unknown), -32602);
        assert_eq!(unknown["error"]["message"], "Unknown stream");
        assert_eq!(error_code(&ghost), -32602);
        assert_eq!(same_url["result"], json!({ "ok": true }));
        assert!(supervisors.is_empty(), "an unchanged URL must not restart");
    }

    #[tokio::test]
    async fn the_desktop_lists_the_usb_cameras_plugged_in() {
        let (state, handler, cfg_path) = handler_with_config("usb", AppConfig::default());
        let listed = dispatch(&handler, "camera.local_devices", json!({})).await;
        teardown(&state, &cfg_path).await;
        // What this machine has (often nothing on a server or in CI), or
        // why it could not look: never an unknown method.
        assert_ne!(listed["error"]["code"], -32601, "{listed}");
        if listed.get("error").is_none() {
            assert!(listed["result"]["devices"].is_array(), "{listed}");
        }
    }

    #[test]
    fn a_usb_camera_already_added_is_marked_with_its_camera() {
        use crate::pipeline::capture::tests::{mf_address, MF_PATH};
        use crate::pipeline::local_cameras::LocalCamera;
        use nw_core::camera::{CameraConfig, CameraStream};
        let device = |name: &str, url: &str, api: &'static str| LocalCamera {
            name: name.to_owned(),
            url: url.to_owned(),
            api,
        };
        let devices = [
            device("Desk", &mf_address(), "mediafoundation"),
            device("Door", r"mfvideo:\\?\usb#door\global", "mediafoundation"),
            device("Bench", "/dev/video0", "v4l2"),
            device("Shelf", "/dev/video2", "v4l2"),
        ];
        // Windows gives the path in either case.
        let mut desk =
            CameraConfig::new("Desk", format!("mfvideo:{}", MF_PATH.to_ascii_uppercase()));
        desk.id = "desk".into();
        let mut bench = CameraConfig::new("Front", "rtsp://cam.invalid/1");
        bench.id = "bench".into();
        bench.streams = vec![CameraStream {
            id: "1".into(),
            name: "USB".into(),
            url: "/dev/video0".into(),
            width: None,
            height: None,
        }];
        let mut other = CameraConfig::new("Other", "/dev/video20");
        other.sub_url = Some("/dev/video21".into());
        let answer = super::local_devices_json(&devices, &[other, desk, bench]);
        assert_eq!(
            answer,
            json!({"devices": [
                {"name": "Desk", "url": mf_address(), "api": "mediafoundation", "camera_id": "desk"},
                {"name": "Door", "url": r"mfvideo:\\?\usb#door\global", "api": "mediafoundation", "camera_id": null},
                {"name": "Bench", "url": "/dev/video0", "api": "v4l2", "camera_id": "bench"},
                {"name": "Shelf", "url": "/dev/video2", "api": "v4l2", "camera_id": null},
            ]})
        );
    }

    #[tokio::test]
    async fn the_desktop_lists_drives_and_chooses_only_listed_ones() {
        let (state, handler, cfg_path) = handler_with_config("storage", AppConfig::default());

        let listed = dispatch(&handler, "storage.list", json!({ "all": true })).await;
        let unknown = dispatch(
            &handler,
            "storage.select",
            json!({ "mount_point": "/not/a/drive" }),
        )
        .await;
        let missing = dispatch(&handler, "storage.select", json!({})).await;
        let no_folder = dispatch(&handler, "storage.use_folder", json!({})).await;
        let gone = dispatch(
            &handler,
            "storage.use_folder",
            json!({ "path": "/not/a/folder/here" }),
        )
        .await;
        let relative = dispatch(
            &handler,
            "storage.use_folder",
            json!({ "path": "recordings" }),
        )
        .await;
        let storage_path = state.read().await.config.recording.storage_path.clone();
        teardown(&state, &cfg_path).await;

        let result = &listed["result"];
        assert!(result["drives"].is_array(), "{listed}");
        assert_eq!(result["folder"], "nw-storage");
        assert_eq!(result["storage_path"], storage_path.as_str());
        assert!(unknown["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not available")));
        assert_eq!(error_code(&missing), -32602);
        assert_eq!(error_code(&no_folder), -32602);
        assert_eq!(no_folder["error"]["message"], "Missing 'path'");
        assert!(
            gone["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("does not exist")),
            "{gone}"
        );
        assert!(
            relative["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("not a full path")),
            "{relative}"
        );
        assert_eq!(
            state.read().await.config.recording.storage_path,
            storage_path
        );
    }

    #[tokio::test]
    async fn the_desktop_windows_are_saved_and_come_back() {
        let (state, handler, cfg_path) = handler_with_config("desktop", AppConfig::default());
        let window = json!({
            "number": 2, "rows": 2, "cols": 2, "page": 1, "cycling": false,
            "tiles": [
                {"camera_id": "a", "page": 0, "row": 0, "col": 0, "row_span": 2, "col_span": 2},
                {"camera_id": "b", "page": 1, "row": 0, "col": 0}
            ],
            "geometry": {"screen": "DP-1", "x": 3900, "y": 40, "width": 1600, "height": 900, "state": "maximized"}
        });
        let saved = dispatch(
            &handler,
            "config.set",
            json!({"site_name": "Kept", "desktop": {"windows": [window]}}),
        )
        .await;
        let bad_state = dispatch(
            &handler,
            "config.set",
            json!({"site_name": "Changed", "desktop": {"windows": [{
                "number": 3, "rows": 2, "cols": 2, "tiles": [],
                "geometry": {"x": 0, "y": 0, "width": 10, "height": 10, "state": "minimized"}
            }]}}),
        )
        .await;
        let no_grid = dispatch(
            &handler,
            "config.set",
            json!({"desktop": {"windows": [{"number": 3, "rows": 0, "cols": 2, "tiles": []}]}}),
        )
        .await;
        let got = dispatch(&handler, "config.get", json!({})).await;
        let on_disk = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        teardown(&state, &cfg_path).await;

        assert_eq!(saved["result"], json!({ "ok": true }));
        assert!(bad_state.get("error").is_some() && no_grid.get("error").is_some());
        // A refused layout changes nothing, not even the other settings sent with it.
        assert_eq!(got["result"]["site_name"], "Kept");
        let windows = &got["result"]["desktop"]["windows"];
        assert_eq!(windows.as_array().map(Vec::len), Some(1));
        assert_eq!(windows[0]["tiles"][1]["row_span"], 1); // defaults filled in
        assert_eq!(windows[0]["geometry"]["state"], "maximized");
        assert_eq!(windows[0]["cycling"], false);
        assert!(on_disk.contains("\"desktop\""));
    }

    #[tokio::test]
    async fn the_video_decoder_choice_is_saved_validated_and_returned() {
        let (state, handler, cfg_path) = handler_with_config("video-decoder", AppConfig::default());
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel(1);
        let handler = handler.with_shutdown(shutdown_tx);
        let before = dispatch(&handler, "config.get", json!({})).await;
        let saved = dispatch(
            &handler,
            "config.set",
            json!({"video": {"decoder": "software"}}),
        )
        .await;
        let refused = dispatch(
            &handler,
            "config.set",
            json!({"site_name": "Changed", "video": {"decoder": "cuda"}}),
        )
        .await;
        let got = dispatch(&handler, "config.get", json!({})).await;
        let on_disk = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        teardown(&state, &cfg_path).await;

        assert_eq!(before["result"]["video"]["decoder"], "auto");
        // No probe ran in this process, so there is nothing to restart.
        assert_eq!(saved["result"], json!({ "ok": true }));
        assert!(
            shutdown_rx.try_recv().is_err(),
            "no restart without a probe"
        );
        assert!(refused["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("video decoder")));
        assert_eq!(got["result"]["video"]["decoder"], "software");
        assert_ne!(
            got["result"]["site_name"], "Changed",
            "a refused value changes nothing"
        );
        assert!(on_disk.contains("\"decoder\": \"software\""), "{on_disk}");
    }

    #[test]
    fn a_config_without_desktop_windows_still_loads() {
        let mut value = serde_json::to_value(AppConfig::default()).expect("config serializes");
        value.as_object_mut().map(|o| o.remove("desktop"));
        let config: AppConfig = serde_json::from_value(value).expect("older config loads");
        assert!(config.desktop.windows.is_empty());
    }

    #[tokio::test]
    async fn config_get_returns_settings_without_cameras() {
        let mut cfg = config_with_camera("cam-cfg", "rtsp://secret@example.invalid/a");
        cfg.site_name = "cfg-get-site".into();
        cfg.wall.rows = 3;
        cfg.wall.cols = 4;
        let (state, handler, cfg_path) = handler_with_config("config-get", cfg);

        let response = dispatch(&handler, "config.get", json!({})).await;
        teardown(&state, &cfg_path).await;

        let result = &response["result"];
        assert_eq!(result["site_name"], "cfg-get-site");
        assert_eq!(result["wall"]["rows"], 3);
        assert_eq!(result["wall"]["cols"], 4);
        for key in ["auto_fit", "page_interval_sec"] {
            assert!(result["wall"].get(key).is_some(), "wall missing '{key}'");
        }
        assert_eq!(result["ui"]["fullscreen"], true);
        assert_eq!(result["ui"]["fullscreen_status"], true);
        assert_eq!(result["ui"]["fullscreen_status_opacity"], 50);
        assert_eq!(result["ui"]["wall_drawings"], "chosen");
        assert_eq!(
            result["ui"]["preview_fps"],
            json!({"single": 25, "wall": 15, "dense": 4, "hidden": 2})
        );
        assert!(result["ui"]["theme"].is_string());
        for key in [
            "storage_path",
            "segment_minutes",
            "pre_buffer_sec",
            "local_all_cameras",
            "disk_threshold_percent",
        ] {
            assert!(
                result["recording"].get(key).is_some(),
                "recording missing '{key}'"
            );
        }
        assert!(result["debug"].get("gst_log").is_some());
        assert_eq!(result["debug"]["extended"], false);
        assert!(result["debug"]["log_path"]
            .as_str()
            .is_some_and(|path| path.ends_with("backend-debug.log")));
        assert_eq!(result["events"]["retention_days"], 30);
        assert_eq!(result["events"]["push_port"], 7681);
        // Event pictures: whole and unmarked unless chosen.
        assert_eq!(result["events"]["draw_box"], false);
        assert_eq!(result["events"]["crop_to_object"], false);
        assert_eq!(result["exports"]["keep_days"], 0, "exported clips are kept");
        assert!(result.get("cameras").is_none());
        assert!(!response.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn extended_debug_logging_is_a_saved_setting() {
        let (state, handler, cfg_path) = handler_with_config("config-debug", AppConfig::default());

        let set = dispatch(
            &handler,
            "config.set",
            json!({"debug": {"extended": true, "gst_log": "info"}}),
        )
        .await;
        let got = dispatch(&handler, "config.get", json!({})).await;
        let on_disk = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        teardown(&state, &cfg_path).await;

        assert_eq!(
            set["result"],
            json!({"ok": true}),
            "applied at once, no restart"
        );
        assert_eq!(got["result"]["debug"]["extended"], true);
        assert_eq!(got["result"]["debug"]["gst_log"], "info");
        assert!(on_disk.contains("\"extended\": true"), "{on_disk}");
    }

    #[tokio::test]
    async fn event_settings_change_within_bounds_only() {
        let (state, handler, cfg_path) =
            handler_with_config("event-settings", AppConfig::default());
        let changed = dispatch(
            &handler,
            "config.set",
            json!({"events": {"retention_days": 90, "push_port": 8100}}),
        )
        .await;
        let pull_only = dispatch(&handler, "config.set", json!({"events": {"push_port": 0}})).await;
        let privileged =
            dispatch(&handler, "config.set", json!({"events": {"push_port": 80}})).await;
        let too_long = dispatch(
            &handler,
            "config.set",
            json!({"events": {"retention_days": 4000}}),
        )
        .await;
        // Exported clips: kept for ever unless a number of days is set.
        let kept = dispatch(
            &handler,
            "config.set",
            json!({"exports": {"keep_days": 30}}),
        )
        .await;
        assert!(kept.get("error").is_none(), "{kept}");
        assert_eq!(state.read().await.config.exports.keep_days, 30);
        let clips_too_long = dispatch(
            &handler,
            "config.set",
            json!({"exports": {"keep_days": 4000}}),
        )
        .await;
        assert!(clips_too_long.get("error").is_some(), "{clips_too_long}");
        assert_eq!(state.read().await.config.exports.keep_days, 30, "unchanged");
        let events = state.read().await.config.events.clone();
        teardown(&state, &cfg_path).await;

        assert!(changed.get("result").is_some(), "{changed}");
        assert!(pull_only.get("result").is_some(), "{pull_only}");
        assert!(privileged.get("error").is_some(), "{privileged}");
        assert!(too_long.get("error").is_some(), "{too_long}");
        assert_eq!(events.retention_days, 90);
        assert_eq!(events.push_port, 0);
    }

    #[tokio::test]
    async fn audit_retention_is_shown_set_and_checked() {
        let (state, handler, cfg_path) =
            handler_with_config("audit-retention", AppConfig::default());
        let shown = dispatch(&handler, "config.get", json!({})).await;
        assert_eq!(shown["result"]["audit"]["retention_days"], 90);
        let changed = dispatch(
            &handler,
            "config.set",
            json!({"audit": {"retention_days": 30}}),
        )
        .await;
        assert!(changed.get("error").is_none(), "{changed}");
        let refused = dispatch(
            &handler,
            "config.set",
            json!({"audit": {"retention_days": 0}, "site_name": "Elsewhere"}),
        )
        .await;
        let kept = state.read().await.config.clone();
        teardown(&state, &cfg_path).await;
        assert_eq!(
            refused["error"]["message"],
            "the audit log must be kept 1 to 3650 days"
        );
        assert_eq!(kept.audit.retention_days, 30);
        assert_ne!(
            kept.site_name, "Elsewhere",
            "a refused change changes nothing"
        );
    }

    #[tokio::test]
    async fn archive_settings_are_validated_and_kept_apart_from_recordings() {
        let mut cfg = AppConfig::default();
        cfg.recording.storage_path = "/srv/nw-recordings".into();
        let (state, handler, cfg_path) = handler_with_config("archive-settings", cfg);
        let set = |archive: Value| {
            dispatch(
                &handler,
                "config.set",
                json!({"recording": {"archive": archive}}),
            )
        };
        let inside = set(json!({"enabled": true, "path": "/srv/nw-recordings/archive"})).await;
        let no_folder = set(json!({"enabled": true})).await;
        let bad_hours = set(json!({"hours": {"start": "25:00", "end": "06:00"}})).await;
        let saved = set(json!({
            "enabled": true, "path": "/mnt/nas/nw-archive", "after_days": 14,
            "quota_gb": 500, "hours": {"start": "22:00", "end": "06:00"}, "max_mbps": 100
        }))
        .await;
        // Other recording settings sent without `archive` leave it alone.
        let other = dispatch(
            &handler,
            "config.set",
            json!({"recording": {"disk_threshold_percent": 80}}),
        )
        .await;
        let got = dispatch(&handler, "config.get", json!({})).await;
        let status = dispatch(&handler, "recording.archive_status", json!({})).await;
        teardown(&state, &cfg_path).await;

        for refused in [&inside, &no_folder, &bad_hours] {
            assert!(refused.get("error").is_some(), "{refused}");
        }
        assert!(inside
            .to_string()
            .contains("outside the recording location"));
        assert!(saved.get("result").is_some(), "{saved}");
        assert!(other.get("result").is_some(), "{other}");
        let archive = &got["result"]["recording"]["archive"];
        assert_eq!(archive["path"], "/mnt/nas/nw-archive");
        assert_eq!(archive["after_days"], 14);
        assert_eq!(archive["quota_gb"], 500);
        assert_eq!(archive["hours"]["end"], "06:00");
        assert_eq!(archive["max_mbps"], 100);
        let status = &status["result"];
        assert_eq!(status["state"], "idle", "on, no pass ran yet");
        for key in [
            "pending_files",
            "archived_bytes",
            "moved_files",
            "missing_locations",
        ] {
            assert!(status.get(key).is_some(), "archive status missing '{key}'");
        }
    }

    #[tokio::test]
    async fn malformed_params_return_invalid_params() {
        let (state, handler, cfg_path) = handler_with_config(
            "malformed",
            config_with_camera("cam-existing", "rtsp://example.invalid/a"),
        );

        let add = dispatch(&handler, "camera.add", json!({"name": 5})).await;
        let add_no_params = handler
            .dispatch(&json!({"jsonrpc": "2.0", "id": 2, "method": "camera.add"}))
            .await;
        let update = dispatch(&handler, "camera.update", json!("not-an-object")).await;
        let mut ghost = nw_core::camera::CameraConfig::new("ghost", "rtsp://example.invalid/g");
        ghost.id = "cam-ghost".into();
        let update_unknown = dispatch(
            &handler,
            "camera.update",
            serde_json::to_value(&ghost).expect("serialize camera"),
        )
        .await;
        let test_missing_url = dispatch(&handler, "camera.test", json!({})).await;
        let cameras = state.read().await.config.cameras.len();
        let supervisors = state.read().await.supervisor_states();
        let persisted = cfg_path.exists();
        teardown(&state, &cfg_path).await;

        assert_eq!(error_code(&add), -32602);
        assert_eq!(error_code(&add_no_params), -32602);
        assert_eq!(add_no_params["id"], 2);
        assert_eq!(error_code(&update), -32602);
        assert_eq!(error_code(&update_unknown), -32602);
        assert_eq!(update_unknown["error"]["message"], "Camera not found");
        assert_eq!(error_code(&test_missing_url), -32602);
        assert_eq!(test_missing_url["error"]["message"], "Missing 'url'");
        assert_eq!(cameras, 1);
        assert!(supervisors.is_empty());
        assert!(!persisted);
    }

    #[tokio::test]
    async fn cloud_methods_are_served_on_the_protected_socket_only() {
        let (state, handler, cfg_path) =
            handler_with_config("cloud-transport", AppConfig::default());
        let without_cloud = dispatch(&handler, "cloud.status", json!({})).await;
        let node_dir =
            std::env::temp_dir().join(format!("nw-cloud-transport-{}", uuid::Uuid::new_v4()));
        let node = crate::cloud::link::CloudNode::open(node_dir.clone()).expect("node opens");
        let handler = handler.with_cloud(Arc::new(crate::cloud::cloud_handler::CloudHandler::new(
            node,
        )));
        let request = json!({"jsonrpc":"2.0","id":1,"method":"cloud.status","params":{}});

        let local = handler
            .dispatch_from(&request, IpcTransport::Protected)
            .await;
        let tcp = handler.dispatch_from(&request, IpcTransport::Tcp).await;
        let unknown = dispatch(&handler, "other.method", json!({})).await;
        teardown(&state, &cfg_path).await;
        let _ = std::fs::remove_dir_all(node_dir);

        assert_eq!(local["result"]["phase"], "unlinked");
        assert_eq!(tcp["error"]["code"], -32601, "never over plain TCP");
        assert_eq!(error_code(&without_cloud), -32601);
        assert_eq!(error_code(&unknown), -32601);
    }

    /// A local assistant server's `mcp.call`: protected socket only, for an
    /// assistant on the device list, under its policy, answered with the
    /// allowlisted fields and a stable refusal code.
    #[tokio::test]
    async fn assistant_calls_are_served_on_the_protected_socket_under_their_policy() {
        let mut cfg = config_with_camera("cam-1", "rtsp://admin:hunter2@10.0.0.5/a");
        cfg.cameras[0].name = "Porch".into();
        let (state, handler, cfg_path) = handler_with_config("mcp-call", cfg);
        let remote = Arc::new(crate::cloud::remote_config::RemoteConfig::new(
            RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator()),
            Arc::clone(&state),
        ));
        let node_dir = std::env::temp_dir().join(format!("nw-mcp-call-{}", uuid::Uuid::new_v4()));
        let mut node = crate::cloud::link::CloudNode::open(node_dir.clone()).expect("node opens");
        let db = Arc::clone(&state.read().await.db);
        node.attach_devices(db, None).unwrap();
        node.install_linked_for_test(
            "http://127.0.0.1:9",
            "6ba7b811-9dad-11d1-80b4-00c04fd430c8",
            "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
            3,
        )
        .unwrap();
        let handler = handler.with_cloud(Arc::new(
            crate::cloud::cloud_handler::CloudHandler::new(node).with_assistant(remote),
        ));
        let key = ed25519_dalek::SigningKey::from_bytes(&[74; 32]);
        let public = key.verifying_key().to_bytes();
        let added = dispatch(
            &handler,
            "cloud.devices.add_assistant",
            json!({
                "pub": crate::cloud::link::device_trust::wire::b64(&public),
                "label": "Kitchen assistant",
                "role": "admin",
                "policy": {"v": 1, "methods": ["camera.list"], "allow_pictures": false, "camera_ids": null},
                "expires_in_days": 7,
            }),
        )
        .await;
        let device_id = added["result"]["device_id"].as_str().unwrap().to_owned();
        let call = |method: &str| {
            json!({"jsonrpc": "2.0", "id": 1, "method": "mcp.call",
                   "params": {"device_id": device_id, "method": method, "params": {}}})
        };
        let listed = handler
            .dispatch_from(&call("camera.list"), IpcTransport::Protected)
            .await;
        let denied = handler
            .dispatch_from(&call("events.list"), IpcTransport::Protected)
            .await;
        let tcp = handler
            .dispatch_from(&call("camera.list"), IpcTransport::Tcp)
            .await;
        let unknown = dispatch(
            &handler,
            "mcp.call",
            json!({"device_id": device_id, "method": "camera.list", "as": "owner"}),
        )
        .await;
        teardown(&state, &cfg_path).await;
        let _ = std::fs::remove_dir_all(node_dir);

        assert_eq!(added["result"]["result"], "accept", "{added}");
        let cameras = listed["result"].as_array().expect("cameras");
        assert_eq!(cameras.len(), 1);
        assert_eq!(cameras[0]["name"], "Porch");
        let text = listed.to_string();
        assert!(
            !text.contains("hunter2") && !text.contains("10.0.0.5"),
            "{text}"
        );
        assert_eq!(denied["error"]["data"]["code"], "policy_denied", "{denied}");
        assert_eq!(tcp["error"]["code"], -32601, "never over plain TCP");
        assert_eq!(error_code(&unknown), -32602);
    }

    #[tokio::test]
    async fn the_cloud_key_handover_is_served_on_the_protected_socket_only() {
        let (state, handler, cfg_path) =
            handler_with_config("cloud-key-handover", AppConfig::default());
        let without_cloud =
            dispatch(&handler, "cloud.key_handover", json!({"step": "query"})).await;
        let node_dir =
            std::env::temp_dir().join(format!("nw-cloud-handover-{}", uuid::Uuid::new_v4()));
        let node = crate::cloud::link::CloudNode::open(node_dir.clone()).expect("node opens");
        let handler = handler.with_cloud(Arc::new(crate::cloud::cloud_handler::CloudHandler::new(
            node,
        )));
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "cloud.key_handover",
            "params": {"step": "query"},
        });
        let local = handler
            .dispatch_from(&request, IpcTransport::Protected)
            .await;
        let tcp = handler.dispatch_from(&request, IpcTransport::Tcp).await;
        teardown(&state, &cfg_path).await;
        let _ = std::fs::remove_dir_all(node_dir);

        // A recorder that opened its key never needs one.
        assert_eq!(local["result"], json!({"needed": false}));
        assert_eq!(tcp["error"]["code"], -32601, "never over plain TCP");
        // Without a cloud (or on an older recorder): not found.
        assert_eq!(error_code(&without_cloud), -32601);
    }
    /// `offset` minutes east of UTC as an offset.
    fn minutes_east(minutes: i32) -> time::UtcOffset {
        time::UtcOffset::from_whole_seconds(minutes * 60).unwrap()
    }

    #[tokio::test]
    async fn config_get_and_set_change_the_time_zone_live() {
        let _zone = crate::local_time::testing::change().await;
        let (state, handler, cfg_path) = handler_with_config("timezone", AppConfig::default());

        let unset = dispatch(&handler, "config.get", json!({})).await;
        assert_eq!(unset["result"]["timezone"], "", "{unset}");
        let system = &unset["result"]["timezone_effective"];
        assert_ne!(system["source"], "setting", "{system}");
        assert!(["system", "tz", "utc"].contains(&system["source"].as_str().unwrap()));
        assert!(system["utc_offset_minutes"].is_i64());
        assert!(system["abbreviation"].is_string());
        assert!(system.get("name").is_some(), "always present, may be null");

        let set = dispatch(&handler, "config.set", json!({"timezone": "Asia/Tokyo"})).await;
        assert_eq!(
            set["result"],
            json!({"ok": true}),
            "applied without a restart"
        );
        let got = dispatch(&handler, "config.get", json!({})).await;
        let on_disk = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        // Live: the next day folder and schedule reading use Tokyo time.
        let now = time::OffsetDateTime::now_utc();
        let folder = crate::app_state::current_local_date_stamp();
        let calendar = crate::recording::policy::local_calendar().unwrap();
        let tokyo = now.to_offset(minutes_east(540));

        assert_eq!(got["result"]["timezone"], "Asia/Tokyo");
        assert_eq!(
            got["result"]["timezone_effective"],
            json!({
                "name": "Asia/Tokyo",
                "source": "setting",
                "utc_offset_minutes": 540,
                "abbreviation": "JST",
            })
        );
        assert!(
            on_disk.contains("\"timezone\": \"Asia/Tokyo\""),
            "{on_disk}"
        );
        let after = time::OffsetDateTime::now_utc().to_offset(minutes_east(540));
        let stamp = |at: time::OffsetDateTime| {
            format!(
                "{:04}-{:02}-{:02}",
                at.year(),
                u8::from(at.month()),
                at.day()
            )
        };
        assert!(folder == stamp(tokyo) || folder == stamp(after), "{folder}");
        let minute = |at: time::OffsetDateTime| {
            (
                at.weekday().number_days_from_monday(),
                usize::from(at.hour()) * 60 + usize::from(at.minute()),
            )
        };
        assert!(calendar == minute(tokyo) || calendar == minute(after));

        // Leaving the key out keeps it; a name is stored in its canonical form.
        let other = dispatch(&handler, "config.set", json!({"site_name": "Depot"})).await;
        assert!(other["result"].is_object(), "{other}");
        assert_eq!(
            state.read().await.config.timezone.as_deref(),
            Some("Asia/Tokyo")
        );
        let lower = dispatch(
            &handler,
            "config.set",
            json!({"timezone": " america/new_york "}),
        )
        .await;
        assert!(lower["result"].is_object(), "{lower}");
        assert_eq!(
            state.read().await.config.timezone.as_deref(),
            Some("America/New_York")
        );
        assert_eq!(
            crate::local_time::zone_setting().as_deref(),
            Some("America/New_York")
        );

        // "" and null both go back to the system time zone.
        for clear in [json!(""), json!(null)] {
            let reset = dispatch(&handler, "config.set", json!({"timezone": "Asia/Tokyo"})).await;
            assert!(reset["result"].is_object(), "{reset}");
            let cleared = dispatch(&handler, "config.set", json!({"timezone": clear})).await;
            assert!(cleared["result"].is_object(), "{cleared}");
            let got = dispatch(&handler, "config.get", json!({})).await;
            let on_disk = std::fs::read_to_string(&cfg_path).unwrap_or_default();
            assert_eq!(got["result"]["timezone"], "", "{clear}");
            assert_ne!(got["result"]["timezone_effective"]["source"], "setting");
            assert_eq!(
                got["result"]["timezone_effective"],
                unset["result"]["timezone_effective"]
            );
            assert!(!on_disk.contains("\"timezone\""), "{on_disk}");
            assert_eq!(state.read().await.config.timezone, None);
            assert_eq!(crate::local_time::zone_setting(), None);
        }
        teardown(&state, &cfg_path).await;
    }

    #[tokio::test]
    async fn config_set_refuses_a_time_zone_that_is_not_valid_and_changes_nothing() {
        let _zone = crate::local_time::testing::change().await;
        let (state, handler, cfg_path) =
            handler_with_config("timezone-refused", AppConfig::default());
        let set = dispatch(&handler, "config.set", json!({"timezone": "Asia/Tokyo"})).await;
        assert!(set["result"].is_object(), "{set}");
        let saved = std::fs::read_to_string(&cfg_path).unwrap();

        let too_long = format!("Europe/{}", "x".repeat(70));
        for bad in [
            json!("+09:00"),
            json!("UTC+9"),
            json!("EST5EDT"),
            json!("EST5EDT,M3.2.0/2,M11.1.0/2"),
            json!("   "),
            json!("Mars/Base"),
            json!(too_long),
            json!(9),
            json!(true),
            json!({"name": "Asia/Tokyo"}),
        ] {
            let refused = dispatch(
                &handler,
                "config.set",
                json!({"site_name": "Changed", "timezone": bad.clone()}),
            )
            .await;
            assert!(refused["error"]["message"].is_string(), "{bad}: {refused}");
            let st = state.read().await;
            assert_eq!(st.config.site_name, "My Site", "{bad}: nothing changes");
            assert_eq!(st.config.timezone.as_deref(), Some("Asia/Tokyo"), "{bad}");
            drop(st);
            assert_eq!(
                crate::local_time::zone_setting().as_deref(),
                Some("Asia/Tokyo"),
                "{bad}"
            );
            assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), saved, "{bad}");
        }
        let refused = dispatch(&handler, "config.set", json!({"timezone": "+09:00"})).await;
        let message = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("UTC offset"), "{message}");
        teardown(&state, &cfg_path).await;
    }

    #[tokio::test]
    async fn system_status_reports_the_effective_time_zone() {
        let _zone = crate::local_time::testing::change().await;
        let (state, handler, cfg_path) =
            handler_with_config("timezone-status", AppConfig::default());
        let system = dispatch(&handler, "system.status", json!({})).await;
        let set = dispatch(
            &handler,
            "config.set",
            json!({"timezone": "Australia/Lord_Howe"}),
        )
        .await;
        let chosen = dispatch(&handler, "system.status", json!({})).await;
        teardown(&state, &cfg_path).await;

        let zone = &system["result"]["timezone_effective"];
        assert_eq!(
            zone.as_object().map(|zone| zone.len()),
            Some(4),
            "name, source, offset and abbreviation: {zone}"
        );
        assert_ne!(zone["source"], "setting");
        assert!(set["result"].is_object(), "{set}");
        let zone = &chosen["result"]["timezone_effective"];
        assert_eq!(zone["name"], "Australia/Lord_Howe");
        assert_eq!(zone["source"], "setting");
        // +10:30 or +11:00, whichever it is now.
        assert!([630, 660].contains(&zone["utc_offset_minutes"].as_i64().unwrap()));
        assert!(["+1030", "+11"].contains(&zone["abbreviation"].as_str().unwrap()));
    }
}

#[cfg(test)]
mod acceleration_tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::acceleration_value;
    use crate::pipeline::decoder_driver::{
        classify, Facts, RenderGpu, Vendor, VAAPI_DRIVER_MISSING,
    };
    use crate::pipeline::hwaccel::{HwAccelKind, GPU_NOT_ACCESSIBLE};

    fn intel_without_driver() -> crate::pipeline::decoder_driver::MissingDriver {
        let gpus = [RenderGpu {
            node: PathBuf::from("/dev/dri/renderD128"),
            vendor: Some(Vendor::Intel),
            kernel_driver: Some("i915".into()),
            openable: true,
        }];
        classify(&Facts {
            gpus: &gpus,
            va_plugin: true,
            ..Facts::default()
        })
        .unwrap()
    }

    #[test]
    fn a_missing_driver_names_the_card_and_the_packages() {
        let missing = intel_without_driver();
        let value = acceleration_value(HwAccelKind::Software, None, false, Some(&missing));
        assert_eq!(value["kind"], "software", "older UIs still read the reason");
        assert_eq!(value["hardware"], false);
        assert_eq!(value["reason_code"], VAAPI_DRIVER_MISSING);
        assert_eq!(value["reason"], json!(missing.reason));
        assert_eq!(value["cause"], "driver_not_installed");
        assert_eq!(
            value["gpu"],
            json!({
                "vendor": "Intel",
                "kernel_driver": "i915",
                "render_node": "/dev/dri/renderD128",
                "va_driver": "iHD",
            })
        );
        assert_eq!(
            value["suggested_packages"],
            json!({
                "deb": ["intel-media-va-driver"],
                "rpm": ["libva-intel-media-driver"],
                "arch": ["intel-media-driver"],
            })
        );
    }

    #[test]
    fn gpu_access_pending_and_hardware_decoding_say_no_missing_driver() {
        let missing = intel_without_driver();
        let pending = acceleration_value(HwAccelKind::Software, None, true, Some(&missing));
        assert_eq!(pending["reason"], GPU_NOT_ACCESSIBLE);
        assert_eq!(pending["reason_code"], "GPU_NOT_ACCESSIBLE");
        assert!(pending.get("suggested_packages").is_none());
        let hardware = acceleration_value(HwAccelKind::VaApi, None, false, Some(&missing));
        assert_eq!(hardware["kind"], "vaapi");
        assert!(hardware.get("reason").is_none() && hardware.get("reason_code").is_none());
        let plain = acceleration_value(HwAccelKind::Software, None, false, None);
        assert!(plain.get("reason").is_none() && plain.get("reason_code").is_none());
        let blocked = acceleration_value(HwAccelKind::Software, Some("update"), false, None);
        assert_eq!(
            (blocked["kind"].clone(), blocked["reason"].clone()),
            (json!("blocked"), json!("update"))
        );
    }
}

#[cfg(test)]
mod test_message_tests {
    use super::test_failure_message;

    #[test]
    fn a_refused_password_is_said_in_plain_words() {
        let raw =
            "Unauthorized: ../gst/rtsp/gstrtspsrc.c(7071): gst_rtspsrc_send (): Unauthorized (401)";
        assert_eq!(
            test_failure_message(raw.into()),
            "The camera refused the username or password. Check them and try again."
        );
        assert_eq!(test_failure_message("timed out".into()), "timed out");
    }

    #[test]
    fn an_address_nothing_answers_on_is_said_in_plain_words() {
        // GStreamer's rtspsrc on a closed port.
        let raw = "Could not open resource for reading and writing.: ../gst/rtsp/gstrtspsrc.c(8273): gst_rtspsrc_retrieve_sdp (): Failed to connect. (Generic error)";
        assert!(test_failure_message(raw.into()).starts_with("Nothing answered at that address."));
    }

    #[test]
    fn a_changed_certificate_is_said_in_plain_words() {
        // The error `camera_tls` posts, then what rtspsrc adds after it.
        let raw = format!(
            "{}: camera c: presented certificate SHA-256 AA, pinned BB",
            crate::camera_tls::CERTIFICATE_CHANGED_MESSAGE
        );
        let said = test_failure_message(raw);
        assert_eq!(said, crate::camera_tls::CERTIFICATE_CHANGED_MESSAGE);
        assert!(said.starts_with("The camera's certificate changed since it was first trusted."));
        assert!(said.contains("intercepting"));
        assert!(said.ends_with("in camera settings if you expect this change."));
    }
}
