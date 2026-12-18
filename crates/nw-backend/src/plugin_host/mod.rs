//! Analytics plugins: daemons this node connects to over
//! `nw-analytics-protocol` (design: `docs/plans/2026-10-27-analytics-plugins.md`).
//!
//! The node does no analysis for a plugin: each binding (plugin × camera)
//! subscribes to the camera's shared connection and forwards its compressed
//! video unchanged; the plugin decodes if it needs to and sends events back,
//! which go into the [`EventHub`] like any other. Bindings come from config
//! `plugins`, reconciled every second as motion and ONVIF events are. One
//! session (thread) per plugin; a slow or failing plugin loses its own units
//! and never holds up a camera connection, recording or the IPC.
mod config;
pub(crate) mod credentials;
mod decoded;
mod diagnostics;
pub(crate) mod discovery;
pub mod event_box;
pub mod history;
mod hosted_health;
pub mod lag;
pub(crate) mod legacy_motion;
pub(crate) mod official;
pub mod overlays;
// Read by `official` (Enable); some of it is for copies NeuroWatch installs
// itself (receipts), which nothing creates yet.
#[allow(dead_code)]
pub(crate) mod provenance;
mod pump;
mod session;
#[cfg(all(test, unix))]
mod tests;
pub(crate) mod web;

pub use crate::streams::decoded::SharedSource;
pub use config::{Managed, PluginBinding, PluginServer, PluginsConfig, KEEP_HIDDEN_SECS};
pub use diagnostics::{PluginPictures, PluginStreamConsumer};
pub use hosted_health::Trouble as HostedTrouble;
pub use overlays::OverlayStore;

use crate::app_state::AppState;
use crate::events::EventHub;
use nw_analytics_protocol::{address::Address, messages};
use nw_core::camera::CameraConfig;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock};

/// What the node shows about one plugin.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ServerStatus {
    pub id: String,
    pub address: String,
    /// `connecting`, `connected`, `error`, `disabled`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<messages::Manifest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<messages::Refusal>,
    pub bindings: BTreeMap<String, BindingView>,
    /// Why a hosted plugin is not reachable (see [`HostedPhase::reason`]); only
    /// on a hosted server in `error`, so a client words it for the customer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosted: Option<&'static str>,
    /// Unreachable without a break since then (retries included); cleared
    /// once the plugin answers. See [`PluginHost::offline`].
    #[serde(skip)]
    pub unreachable_since: Option<Instant>,
}

/// Now, in unix seconds (what `hidden_at` and `withdrawn_at` hold).
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Where the portal check for hosted plugins stands (`cloud::services`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HostedPhase {
    /// No check has finished since the recorder started.
    #[default]
    Waiting,
    /// The last check worked.
    Ready,
    /// The portal could not be reached; tickets and settings stay as they are.
    PortalUnreachable,
    /// The portal refused this recorder: it was removed from NeuroWatch Cloud.
    Removed,
}

impl HostedPhase {
    /// What a hosted plugin in `error` is waiting on, as a client words it:
    /// `waiting`, `portal_unreachable`, `removed`, else `instance` (the
    /// hosted instance itself: unreachable, refused, key mismatch).
    pub fn reason(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::PortalUnreachable => "portal_unreachable",
            Self::Removed => "removed",
            Self::Ready => "instance",
        }
    }
}

/// A service the portal named that this recorder could not use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostedProblem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub detail: String,
}

/// Hosted services as the last portal check left them.
#[derive(Debug, Clone)]
pub struct HostedStatus {
    pub phase: HostedPhase,
    pub problems: Vec<HostedProblem>,
    started: Instant,
}

impl Default for HostedStatus {
    fn default() -> Self {
        Self {
            phase: HostedPhase::default(),
            problems: Vec::new(),
            started: Instant::now(),
        }
    }
}

/// A hosted plugin is not reported offline before the first portal check has
/// finished, or this long after the recorder started.
pub const HOSTED_GRACE: Duration = Duration::from_secs(120);

impl HostedStatus {
    /// Whether an unreachable hosted plugin may count as offline yet.
    fn offline_counts(&self) -> bool {
        matches!(self.phase, HostedPhase::Ready | HostedPhase::Removed)
            || self.started.elapsed() >= HOSTED_GRACE
    }
}

/// A plugin unreachable this long is offline: the tray, the status bar and
/// the `plugin_offline` event say so. Shorter, it may still be starting.
pub const OFFLINE_AFTER: Duration = Duration::from_secs(10);

impl ServerStatus {
    /// Keep [`Self::unreachable_since`] in step with `state`.
    fn track_reachability(&mut self) {
        match self.state {
            "error" => {
                self.unreachable_since.get_or_insert_with(Instant::now);
            }
            "authorizing" | "pending_approval" | "connected" | "disabled" => {
                self.unreachable_since = None;
            }
            _ => {} // connecting: a retry keeps the time it became unreachable
        }
    }
}

/// An enabled plugin that stopped answering.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OfflinePlugin {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub detail: Option<String>,
}

/// A plugin that raises events, as a rule or an inventory names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EventPlugin {
    /// The plugin's manifest id (`nw.detect`): the `topic` of its events.
    pub id: String,
    /// The name people know it by (at most 64 characters).
    pub name: String,
}

/// One binding, as the node sees it.
#[derive(Debug, Clone, Default, Serialize)]
pub struct BindingView {
    pub binding: u32,
    /// `attaching`, `active`, `refused`, `stream_unavailable`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What the plugin last reported for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<messages::BindingStatus>,
    /// Units sent, and units lost because the plugin fell behind.
    pub sent: u64,
    pub dropped: u64,
    /// The camera stream it gets, and that stream's format (`H.264 640×360`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<messages::StreamChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// The video wall's decoded pictures are shared with the plugin now.
    pub shared_pictures: bool,
    /// How many of them a second (measured over the last two seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_fps: Option<f32>,
    /// Who decoded the pictures it was last given and on what, while
    /// `shared_pictures` (left out until the decoder is known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_source: Option<SharedSource>,
}

/// A plugin analysing a camera, for whoever shows the camera
/// (`plugins.cameras`: the tile's marker and its drawing layers).
#[derive(Debug, Clone, Serialize)]
pub struct CameraAnalytics {
    pub plugin: String,
    pub name: String,
    /// The plugin's manifest id, the topic of its events (unknown until it
    /// first connected).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// The plugin's own state for this camera (`running`, `waiting`, …), or
    /// `offline` while the plugin is not connected.
    pub state: String,
    pub layers: Vec<messages::OverlayLayer>,
    /// The layers drawn on the live wall.
    pub wall_layers: Vec<String>,
    /// The plugin's figures for this camera, shown beside its picture
    /// (`messages::BindingStatus::figures`); none while it is offline.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub figures: Vec<messages::Figure>,
}

/// What a session should be doing: set by [`PluginHost::run`], read by the
/// session's thread.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Desired {
    pub bindings: Vec<DesiredBinding>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DesiredBinding {
    pub camera: CameraConfig,
    pub config: Value,
    /// The camera stream chosen for the plugin (`None`: the plugin's choice).
    pub stream: Option<messages::StreamChoice>,
    /// The camera is being moved (PTZ), so activity is paused.
    pub moving: bool,
    /// Never offer the plugin the recorder's decoded pictures.
    pub own_decoder: bool,
}

struct Running {
    server: PluginServer,
    desired: Arc<Mutex<Desired>>,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

#[derive(Default)]
pub struct PluginHost {
    status: Arc<Mutex<HashMap<String, ServerStatus>>>,
    /// The plugins' latest drawings (`plugins.overlays`).
    pub overlays: Arc<OverlayStore>,
    queries: Arc<Mutex<HashMap<String, std::sync::mpsc::SyncSender<Query>>>>,
    /// The portal's latest ticket for each hosted plugin server.
    tickets: Arc<Mutex<HashMap<String, String>>>,
    /// The last portal check for hosted plugins.
    hosted: Arc<Mutex<HostedStatus>>,
    /// Hosted plugins' trouble for the portal (C10).
    health: Arc<Mutex<hosted_health::HostedHealth>>,
    /// Bindings to plugins over the network losing video (`lagging`).
    lag: Arc<Mutex<lag::LagWatch>>,
    /// Official plugin actions (Enable), one at a time for this recorder.
    official: Arc<official::jobs::Jobs>,
}

pub(super) struct Query {
    method: String,
    params: Value,
    reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
}

impl PluginHost {
    /// The official plugin actions' jobs (`plugins.official.*`).
    pub(crate) fn official_jobs(&self) -> Arc<official::jobs::Jobs> {
        Arc::clone(&self.official)
    }

    /// The ids (in `plugins.servers`) of the connected servers whose plugin
    /// declares manifest id `manifest_id`. Drawings are stored by server id,
    /// an event's `topic` holds the manifest id.
    pub fn servers_of_manifest(&self, manifest_id: &str) -> Vec<String> {
        self.status.lock().map_or_else(
            |_| Vec::new(),
            |status| {
                status
                    .iter()
                    .filter(|(_, server)| {
                        server
                            .manifest
                            .as_ref()
                            .is_some_and(|manifest| manifest.id == manifest_id)
                    })
                    .map(|(id, _)| id.clone())
                    .collect()
            },
        )
    }

    /// Record how the portal check for hosted plugins went.
    pub fn set_hosted(&self, phase: HostedPhase, problems: Vec<HostedProblem>) {
        if let Ok(mut hosted) = self.hosted.lock() {
            hosted.phase = phase;
            hosted.problems = problems;
        }
    }

    /// The last portal check for hosted plugins.
    pub fn hosted(&self) -> HostedStatus {
        self.hosted.lock().map(|h| h.clone()).unwrap_or_default()
    }

    /// The last portal check for hosted plugins, for `plugins.status`:
    /// `phase` (`waiting`, `ready`, `portal_unreachable`, `removed`), a
    /// plain-language `message` for the phases that need one, and the
    /// `problems` (entries the recorder skipped).
    pub fn hosted_report(&self) -> Value {
        let hosted = self.hosted();
        let (phase, message) = match hosted.phase {
            HostedPhase::Waiting => ("waiting", Some("Waiting for NeuroWatch Cloud")),
            HostedPhase::Ready => ("ready", None),
            HostedPhase::PortalUnreachable => (
                "portal_unreachable",
                Some("NeuroWatch Cloud can't be reached. Retrying; we're on it"),
            ),
            HostedPhase::Removed => (
                "removed",
                Some("This recorder was removed from NeuroWatch Cloud"),
            ),
        };
        serde_json::json!({"phase": phase, "message": message, "problems": hosted.problems})
    }

    /// Hosted services' tickets, from the portal's latest answer.
    pub fn set_tickets(&self, tickets: HashMap<String, String>) {
        if let Ok(mut held) = self.tickets.lock() {
            *held = tickets;
        }
    }

    /// Only authenticated, approved sessions receive page requests.
    pub async fn query(&self, server: &str, method: &str, params: Value) -> Result<Value, String> {
        if !["web.request", "web.read"].contains(&method) {
            return Err("Unsupported plugin request".into());
        }
        let available = self.status.lock().is_ok_and(|status| {
            status.get(server).is_some_and(|status| {
                status.state == "connected"
                    && status.manifest.as_ref().is_some_and(|manifest| {
                        manifest.web_ui.is_some()
                            && manifest
                                .permissions
                                .iter()
                                .any(|permission| permission == "web_ui")
                    })
            })
        });
        if !available {
            return Err("The plugin's web interface is unavailable".into());
        }
        let sender = self
            .queries
            .lock()
            .ok()
            .and_then(|queries| queries.get(server).cloned())
            .ok_or("Plugin disconnected")?;
        let (reply, result) = tokio::sync::oneshot::channel();
        sender
            .try_send(Query {
                method: method.into(),
                params,
                reply,
            })
            .map_err(|_| "The plugin's page request queue is full")?;
        tokio::time::timeout(Duration::from_secs(10), result)
            .await
            .map_err(|_| "The plugin's page request timed out")?
            .map_err(|_| "The plugin disconnected")?
    }
    pub fn with_database(db: Arc<Mutex<rusqlite::Connection>>) -> Self {
        match history::History::new(db) {
            Ok(history) => Self {
                overlays: Arc::new(OverlayStore::with_history(Arc::new(history))),
                ..Self::default()
            },
            Err(error) => {
                tracing::error!(%error, "Analytics drawing history writer could not start");
                Self::default()
            }
        }
    }

    /// Enabled plugins unreachable for at least `after` ([`OFFLINE_AFTER`]),
    /// in config order, named as they introduce themselves.
    pub fn offline(&self, order: &[PluginServer], after: Duration) -> Vec<OfflinePlugin> {
        let Ok(status) = self.status.lock() else {
            return vec![];
        };
        let hosted_counts = self.hosted().offline_counts();
        // One entry per hosted plugin: its parts (C9) are one plugin to people.
        let mut hosted_seen: Vec<&str> = Vec::new();
        order
            .iter()
            .filter(|server| server.enabled)
            .filter(|server| server.managed.is_none() || hosted_counts)
            .filter_map(|server| {
                let status = status.get(&server.id)?;
                let since = status.unreachable_since?;
                if since.elapsed() < after {
                    return None;
                }
                if let Some(managed) = &server.managed {
                    if hosted_seen.contains(&managed.service.as_str()) {
                        return None;
                    }
                    hosted_seen.push(&managed.service);
                }
                Some(OfflinePlugin {
                    id: server.id.clone(),
                    name: server.shown_name(
                        status
                            .manifest
                            .as_ref()
                            .map(|manifest| manifest.name.as_str()),
                    ),
                    detail: status.detail.clone(),
                })
            })
            .collect()
    }

    /// Bindings to plugins over the network that cannot keep up
    /// ([`lag::LagWatch`]); call at a steady pace (the health loop).
    pub fn lagging(&self, order: &[PluginServer]) -> Vec<lag::LaggingBinding> {
        let (Ok(status), Ok(mut lag)) = (self.status.lock(), self.lag.lock()) else {
            return vec![];
        };
        let now = Instant::now();
        let lagging = lag.lagging(order, &status, now);
        // The same look feeds the hosted health report (C10).
        if let Ok(mut health) = self.health.lock() {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as i64);
            health.observe(
                hosted_health::samples(order, &status, &lagging),
                now,
                now_ms,
            );
        }
        lagging
    }

    /// The hosted plugins' open troubles, whole (`cloud::hosted_health`).
    pub fn hosted_troubles(&self) -> Vec<hosted_health::Trouble> {
        self.health
            .lock()
            .map(|health| health.troubles())
            .unwrap_or_default()
    }

    /// Every configured plugin's status, in config order.
    pub fn status(&self, order: &[PluginServer]) -> Vec<ServerStatus> {
        let reason = self.hosted().phase.reason();
        let Ok(status) = self.status.lock() else {
            return vec![];
        };
        order
            .iter()
            .map(|server| {
                let mut shown = status.get(&server.id).cloned().unwrap_or(ServerStatus {
                    id: server.id.clone(),
                    address: server.address.clone(),
                    state: if server.enabled {
                        "connecting"
                    } else {
                        "disabled"
                    },
                    ..Default::default()
                });
                if server.managed.is_some() && server.enabled && shown.state == "error" {
                    shown.hosted = Some(reason);
                }
                shown
            })
            .collect()
    }

    /// A connected plugin is analysing `camera_id` (it reported `running`):
    /// event-based recording may count on its events.
    pub fn detecting(&self, camera_id: &str) -> bool {
        self.status.lock().is_ok_and(|status| {
            status.values().any(|server| {
                server.state == "connected"
                    && server.bindings.get(camera_id).is_some_and(|binding| {
                        binding
                            .plugin
                            .as_ref()
                            .is_some_and(|plugin| plugin.state == messages::BindingState::Running)
                    })
            })
        })
    }

    /// Record a server's status (what a connected plugin would have reported).
    #[cfg(test)]
    pub(crate) fn set_status_for_test(&self, server: &str, status: ServerStatus) {
        if let Ok(mut all) = self.status.lock() {
            all.insert(server.to_owned(), status);
        }
    }

    /// Per camera, the enabled plugins bound to it that raise events (their
    /// manifest declares at least one event kind), in config order: the
    /// plugins a rule, a filter or an inventory can name for that camera. A
    /// plugin that has not connected yet (no manifest known) is not listed.
    pub fn event_plugins(&self, config: &PluginsConfig) -> BTreeMap<String, Vec<EventPlugin>> {
        let status = self.status.lock().map(|s| s.clone()).unwrap_or_default();
        let mut cameras: BTreeMap<String, Vec<EventPlugin>> = BTreeMap::new();
        for binding in config.bindings.iter().filter(|b| b.enabled) {
            let Some(server) = config
                .servers
                .iter()
                .find(|s| s.id == binding.server && s.enabled)
            else {
                continue;
            };
            let Some(manifest) = status.get(&server.id).and_then(|s| s.manifest.as_ref()) else {
                continue;
            };
            if manifest.event_kinds.is_empty()
                || !crate::events::store::valid_plugin_id(&manifest.id)
            {
                continue;
            }
            let plugins = cameras.entry(binding.camera_id.clone()).or_default();
            if plugins.iter().any(|plugin| plugin.id == manifest.id) {
                continue;
            }
            plugins.push(EventPlugin {
                id: manifest.id.clone(),
                name: server
                    .shown_name(Some(&manifest.name))
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect(),
            });
        }
        cameras
    }

    /// The name people know each connected plugin by, by manifest id (for
    /// events a plugin raised: their `topic` holds the id).
    pub fn plugin_names(&self, config: &PluginsConfig) -> HashMap<String, String> {
        let status = self.status.lock().map(|s| s.clone()).unwrap_or_default();
        config
            .servers
            .iter()
            .filter_map(|server| {
                let manifest = status.get(&server.id)?.manifest.as_ref()?;
                Some((manifest.id.clone(), server.shown_name(Some(&manifest.name))))
            })
            .collect()
    }

    /// Per camera, the enabled plugins bound to it (in config order).
    pub fn cameras(&self, config: &PluginsConfig) -> BTreeMap<String, Vec<CameraAnalytics>> {
        let status = self.status.lock().map(|s| s.clone()).unwrap_or_default();
        let mut cameras: BTreeMap<String, Vec<CameraAnalytics>> = BTreeMap::new();
        for binding in config.bindings.iter().filter(|b| b.enabled) {
            let Some(server) = config
                .servers
                .iter()
                .find(|s| s.id == binding.server && s.enabled)
            else {
                continue;
            };
            let server_status = status.get(&server.id);
            let manifest = server_status.and_then(|s| s.manifest.as_ref());
            let connected = server_status.is_some_and(|s| s.state == "connected");
            let plugin_view = server_status
                .and_then(|s| s.bindings.get(&binding.camera_id))
                .and_then(|view| view.plugin.as_ref());
            let reported = plugin_view.map(|plugin| plugin.state);
            let figures = match (connected, plugin_view) {
                (true, Some(plugin)) => plugin.figures.clone(),
                _ => vec![],
            };
            let state = match (connected, reported) {
                (false, _) => "offline".to_owned(),
                (true, Some(state)) => serde_json::to_value(state)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                (true, None) => "starting".to_owned(),
            };
            let layers = manifest
                .map(|m| m.overlay_layers.clone())
                .unwrap_or_default();
            let wall_layers = binding.wall_layers.clone().unwrap_or_else(|| {
                layers
                    .iter()
                    .filter(|l| l.default_on)
                    .map(|l| l.id.clone())
                    .collect()
            });
            cameras
                .entry(binding.camera_id.clone())
                .or_default()
                .push(CameraAnalytics {
                    plugin: server.id.clone(),
                    topic: manifest.map(|m| m.id.clone()),
                    name: server.shown_name(manifest.map(|m| m.name.as_str())),
                    state,
                    layers,
                    wall_layers,
                    figures,
                });
        }
        cameras
    }

    pub async fn run(
        self: Arc<Self>,
        state: Arc<RwLock<AppState>>,
        events: Arc<EventHub>,
        mut shutdown: broadcast::Receiver<()>,
    ) {
        let mut running: HashMap<String, Running> = HashMap::new();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! { _ = shutdown.recv() => break, _ = tick.tick() => {} }
            let (plugins, cameras, streams, node, config_path) = {
                let st = state.read().await;
                (
                    st.config.plugins.clone(),
                    st.config.cameras.clone(),
                    Arc::clone(&st.streams),
                    messages::NodeInfo {
                        name: st.config.site_name.clone(),
                        version: env!("CARGO_PKG_VERSION").into(),
                    },
                    st.config_path.clone(),
                )
            };
            let wanted: HashMap<&str, &PluginServer> = plugins
                .servers
                .iter()
                .filter(|server| server.enabled)
                .map(|server| (server.id.as_str(), server))
                .collect();
            self.overlays.set_wall_layers(
                self.cameras(&plugins)
                    .into_iter()
                    .flat_map(|(camera, analytics)| {
                        analytics.into_iter().flat_map(move |plugin| {
                            let camera = camera.clone();
                            plugin
                                .wall_layers
                                .into_iter()
                                .map(move |layer| (camera.clone(), plugin.plugin.clone(), layer))
                        })
                    })
                    .collect(),
            );
            let retired: Vec<String> = running
                .iter()
                .filter(|(id, run)| {
                    wanted
                        .get(id.as_str())
                        .is_none_or(|server| !same_session(server, &run.server))
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in retired {
                if let Some(run) = running.remove(&id) {
                    stop(run).await;
                }
                if let Ok(mut status) = self.status.lock() {
                    status.remove(&id);
                }
                self.overlays.clear(&id, None);
            }
            if let Ok(mut status) = self.status.lock() {
                status.retain(|id, _| wanted.contains_key(id.as_str()));
            }
            for (id, server) in wanted {
                let desired = Desired {
                    bindings: plugins
                        .bindings
                        .iter()
                        .filter(|binding| binding.enabled && binding.server == id)
                        .filter_map(|binding| {
                            let camera = cameras.iter().find(|c| c.id == binding.camera_id)?;
                            Some(DesiredBinding {
                                camera: camera.clone(),
                                config: binding.config.clone(),
                                stream: binding.stream,
                                moving: events.activity_paused(&camera.id),
                                own_decoder: binding.own_decoder,
                            })
                        })
                        .collect(),
                };
                if let Some(run) = running.get(id) {
                    if let Ok(mut current) = run.desired.lock() {
                        if *current != desired {
                            *current = desired;
                        }
                    }
                    continue;
                }
                let address = match Address::parse(&server.address) {
                    Ok(address) => address,
                    Err(error) => {
                        // `plugins.set` validates; a hand-edited file may not.
                        self.set_server(id, &server.address, "error", Some(error.to_string()));
                        continue;
                    }
                };
                // A hosted plugin's TLS address, for when QUIC can't get through.
                let fallback = server
                    .managed
                    .as_ref()
                    .and_then(|managed| managed.fallback.as_deref())
                    .and_then(|fallback| Address::parse(fallback).ok());
                let context = session::Context {
                    server_id: id.to_owned(),
                    address,
                    fallback,
                    node: node.clone(),
                    streams: Arc::clone(&streams),
                    events: Arc::clone(&events),
                    status: Arc::clone(&self.status),
                    overlays: Arc::clone(&self.overlays),
                    approval: server.approval.clone(),
                    managed: server.managed.is_some(),
                    tickets: Arc::clone(&self.tickets),
                    config_path: config_path.clone(),
                    queries: Arc::clone(&self.queries),
                };
                let desired = Arc::new(Mutex::new(desired));
                let stop = Arc::new(AtomicBool::new(false));
                let thread = {
                    let desired = Arc::clone(&desired);
                    let stop = Arc::clone(&stop);
                    std::thread::Builder::new()
                        .name(format!("plugin-{id}"))
                        .spawn(move || session::run(context, desired, stop))
                };
                match thread {
                    Ok(thread) => {
                        running.insert(
                            id.to_owned(),
                            Running {
                                server: server.clone(),
                                desired,
                                stop,
                                thread,
                            },
                        );
                    }
                    Err(error) => {
                        tracing::warn!(plugin = %id, %error, "Could not start a plugin session");
                    }
                }
            }
        }
        for (_, run) in running {
            stop(run).await;
        }
        if let Ok(mut status) = self.status.lock() {
            status.clear();
        }
    }

    fn set_server(&self, id: &str, address: &str, state: &'static str, detail: Option<String>) {
        if let Ok(mut status) = self.status.lock() {
            let entry = status.entry(id.to_owned()).or_default();
            entry.id = id.to_owned();
            entry.address = address.to_owned();
            entry.state = state;
            entry.detail = detail;
            entry.track_reachability();
        }
    }
}

/// Whether a session started for `running` still fits `wanted`. A hosted
/// plugin's catalog name, and when it was hidden, do not change the connection:
/// a rename updates the label in place and never restarts the session.
pub(crate) fn same_session(wanted: &PluginServer, running: &PluginServer) -> bool {
    let mut wanted = wanted.clone();
    if let (Some(a), Some(b)) = (wanted.managed.as_mut(), running.managed.as_ref()) {
        a.label.clone_from(&b.label);
        a.hidden_at = b.hidden_at;
    }
    wanted == *running
}

async fn stop(run: Running) {
    run.stop.store(true, Ordering::Release);
    let _ = tokio::task::spawn_blocking(move || run.thread.join()).await;
}
