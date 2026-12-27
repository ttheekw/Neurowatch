//! The restreaming service: follows the `restream` settings and runs the
//! RTSP server while they say so ([`RestreamService::run`]).
//!
//! Isolation:
//! - Switched off (the default) it has no socket and touches no camera: it
//!   waits for a settings change and notes which cameras have activity, from
//!   the event hub (cheap), for smart streams on desktops and in browsers.
//! - Switched on with no player it listens; cameras are relayed and views
//!   composed only while a player watches them.
//! - A listen address that cannot be had (a port in use, a missing
//!   address) leaves the status at `error` with the reason, tried again on
//!   the next settings change and every [`RETRY_AFTER`]. Nothing here
//!   returns an error to the rest of the backend or waits on a camera.
//! - Settings changes apply at once ([`RestreamService::reconfigured`]): a
//!   new address, port or login restarts the listener (players reconnect).
//! - The combined streams come last: the recorder starts without looking at
//!   them, the cameras' addresses are served first, then each stream is read
//!   and checked in the background on its own ([`RestreamService::load`]).
//!   One that is damaged or cannot be made says so in its status; it stops
//!   nothing else.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use nw_core::camera::CameraConfig;
use serde::Serialize;
use tokio::sync::{broadcast, Notify, RwLock};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use crate::streams::transcode::TranscodeSink;

use super::activity::{self, SharedActivity};
use super::composite::tiles::Use;
use super::composite::web::{AppStreams, WebScreens, WebViewer};
use super::composite::{CompositeViews, ViewState};
use super::config::{RestreamAccess, RestreamConfig, DEFAULT_PORT};
use super::net;
use super::relay::{AppCameras, CameraRelays};
use super::server::{self, Directory, Found, Options, Server};
use super::source::MediaSource;
use super::streams::{self, CombinedStream};
use super::urls::{resolve, Target};
use super::wall::WallScreens;

/// A listener that could not start is tried again this often.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

/// One stream in the status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamStatus {
    /// Its address's path (`/cameras/<slug>[/sub]`, `/views/<path>`); empty
    /// for a combined stream whose settings cannot be read.
    pub path: String,
    /// `camera` or `view`.
    pub kind: &'static str,
    /// A combined stream's id, and what it shows (`stitched`, `motion`,
    /// `smart`).
    pub id: Option<String>,
    pub view: Option<&'static str>,
    pub name: String,
    /// `off` (restreaming is), `loading` (being checked after a start or a
    /// change), `ready` (starts when a player asks), `starting`, `running`
    /// or `error`.
    pub state: &'static str,
    /// Why it is at `error`.
    pub detail: Option<String>,
    /// The camera of a camera stream ([`RestreamStatus::with_camera_ids`]),
    /// so a camera-limited user's status can be trimmed to their cameras.
    pub camera_id: Option<String>,
    pub clients: usize,
    /// What encodes a running composite view (`VA-API`, `CPU (VP8)`, …);
    /// `None` for cameras (never re-encoded) and views not running.
    pub encoder: Option<String>,
    /// What encodes a combined stream for the web portal's viewers now.
    pub web_encoder: Option<String>,
    /// A desktop plays it in its tile on the video wall now.
    pub on_wall: bool,
    /// Cameras a combined stream includes, and how many of those it has no
    /// room for ([`super::layout::MAX_TILES`]).
    pub cameras: usize,
    pub cameras_left_out: usize,
}

/// `restream.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestreamStatus {
    /// `off`, `starting`, `running` or `error`.
    pub state: &'static str,
    /// Why it is at `error` (e.g. "Port 8554 is in use by another program").
    pub detail: Option<String>,
    /// The address listened on while running (`0.0.0.0:8554`).
    pub bind: Option<String>,
    /// The host put in the addresses shown to users.
    pub host: String,
    pub port: u16,
    pub total_clients: usize,
    /// Every combined stream in the settings, then every camera stream with
    /// players.
    pub streams: Vec<StreamStatus>,
}

impl RestreamStatus {
    /// With each camera stream's camera id, found from its path among
    /// `cameras` (`None` for a camera no longer configured).
    pub fn with_camera_ids(mut self, cameras: &[CameraConfig]) -> Self {
        for stream in &mut self.streams {
            if stream.kind == "camera" {
                stream.camera_id = match resolve(&stream.path, cameras) {
                    Some(Target::Camera { camera_id, .. }) => Some(camera_id),
                    _ => None,
                };
            }
        }
        self
    }
}

/// What the run loop says about itself; the client counts are added when
/// the status is read.
#[derive(Debug, Clone)]
struct Base {
    state: &'static str,
    detail: Option<String>,
    bind: Option<String>,
    host: String,
    port: u16,
}

impl Default for Base {
    fn default() -> Self {
        Self {
            state: "off",
            detail: None,
            bind: None,
            host: String::new(),
            port: DEFAULT_PORT,
        }
    }
}

/// What a running listener depends on: a change restarts it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoint {
    address: SocketAddr,
    access: RestreamAccess,
}

/// The running server and what it serves.
struct Live {
    endpoint: Endpoint,
    server: Server,
    views: Arc<CompositeViews>,
}

impl Live {
    async fn stop(self) {
        self.server.stop().await;
    }
}

/// Every path the server answers: the composite views, then the cameras.
struct Streams {
    views: Arc<CompositeViews>,
    cameras: Arc<CameraRelays>,
}

impl Directory for Streams {
    fn find<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Option<Found>> {
        Box::pin(async move {
            // Views first: they need no look at the cameras.
            if let Some(found) = self.views.find(path).await {
                return Some(found);
            }
            self.cameras.find(path).await
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// The restreaming server's owner, shared by the run loop and IPC.
pub struct RestreamService {
    base: Mutex<Base>,
    live: Mutex<Option<Live>>,
    changed: Notify,
    /// Recent motion and detections per camera, for the Motion and Smart
    /// views: one for the players, the desktops and the browsers, fed as long
    /// as the recorder runs. Each having its own, fed only while watched, a
    /// view opened after the motion showed other cameras large than one that
    /// was open, and one that missed an end kept its camera large.
    activity: Arc<SharedActivity>,
    options: Options,
    /// Smart streams shown on desktop video walls; they need no server. One
    /// played there is drawn by `web`.
    pub wall: Arc<WallScreens>,
    /// Combined streams watched in browsers; they need no server either.
    pub web: Arc<WebScreens>,
}

impl Default for RestreamService {
    fn default() -> Self {
        Self::new()
    }
}

/// Why `address` could not be listened on, for the status.
fn bind_problem(address: SocketAddr, error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::AddrInUse => format!(
            "Port {} is in use by another program; choose another restreaming port",
            address.port()
        ),
        std::io::ErrorKind::PermissionDenied => format!(
            "Listening on port {} needs administrator rights; choose a port above 1023",
            address.port()
        ),
        std::io::ErrorKind::AddrNotAvailable => format!(
            "{} is not an address of this computer; choose 0.0.0.0 to listen on every network",
            address.ip()
        ),
        _ => format!("Could not listen on {address}: {error}"),
    }
}

/// The advertised host, worked out off the async threads (it may look at
/// the network interfaces).
async fn advertised(config: &RestreamConfig) -> String {
    let config = config.clone();
    tokio::task::spawn_blocking(move || net::advertised_host(&config))
        .await
        .unwrap_or_else(|_| std::net::Ipv4Addr::LOCALHOST.to_string())
}

impl RestreamService {
    pub fn new() -> Self {
        Self::with_options(Options::default())
    }

    /// With other server limits (tests).
    pub fn with_options(options: Options) -> Self {
        let activity: Arc<SharedActivity> = Arc::default();
        let wall = Arc::new(WallScreens::new(Arc::clone(&activity)));
        Self {
            base: Mutex::new(Base::default()),
            live: Mutex::new(None),
            changed: Notify::new(),
            web: Arc::new(WebScreens::new(Arc::clone(&activity), Arc::clone(&wall))),
            wall,
            activity,
            options,
        }
    }

    /// Send the combined stream `id` to `out`, a browser's session, until the
    /// viewer returned is dropped. Restreaming may be off: nothing listens on
    /// the network for it. Call it on the runtime.
    pub fn watch_on_web(
        &self,
        id: &str,
        state: &Arc<RwLock<AppState>>,
        out: Arc<dyn TranscodeSink>,
    ) -> Result<WebViewer, String> {
        let streams = Arc::new(AppStreams::new(Arc::clone(state)));
        self.web.watch(id, streams, out)
    }

    /// Whether the tile of the smart stream `id` is to be `played` on the
    /// video wall. For a desktop that shows it now ([`WallScreens::watch`]):
    /// it ends with that desktop's lease.
    pub(crate) fn play_on_wall(&self, id: &str, played: bool, state: &Arc<RwLock<AppState>>) {
        if played {
            let streams = Arc::new(AppStreams::new(Arc::clone(state)));
            self.web.play(id, streams);
        } else {
            self.web.stop_tile(id);
        }
    }

    /// The settings changed: apply them now.
    pub fn reconfigured(&self) {
        self.changed.notify_one();
    }

    /// The server's state, what each combined stream of `config` is doing
    /// (with `cameras` configured) and the players now. Never waits on
    /// anything but short locks.
    pub fn status(&self, config: &RestreamConfig, cameras: &[CameraConfig]) -> RestreamStatus {
        let base = lock(&self.base).clone();
        let live = lock(&self.live);
        let (clients, total_clients) = live.as_ref().map_or_else(
            || (Vec::new(), 0),
            |live| (live.server.streams(), live.server.total_clients()),
        );
        let (state, detail) = match (&config.problem, config.enabled) {
            // Nothing in the settings file could be read.
            (Some(problem), false) => ("error", Some(problem.clone())),
            _ => (base.state, base.detail),
        };
        let mut streams: Vec<StreamStatus> = streams::read(&config.streams)
            .into_iter()
            .map(|entry| {
                let view = live.as_ref().and_then(|live| live.views.view(&entry.id));
                let (stream, damaged) = match entry.stream {
                    Ok(stream) => (Some(stream), None),
                    Err(reason) => (None, Some(reason)),
                };
                let path = stream
                    .as_ref()
                    .map(CombinedStream::address)
                    .unwrap_or_default();
                let (included, left_out) = stream
                    .as_ref()
                    .map_or((0, 0), |stream| stream.shown_of(cameras));
                let doing = view.as_ref().map(|view| view.state());
                let (state, detail) = if damaged.is_some() {
                    ("error", damaged)
                } else if !config.enabled {
                    ("off", None)
                } else if base.state == "error" {
                    ("error", Some("Restreaming could not start".to_owned()))
                } else if included == 0 && !cameras.is_empty() {
                    let gone = "None of its cameras exist any more; edit it to choose others";
                    ("error", Some(gone.to_owned()))
                } else {
                    match doing {
                        None | Some(ViewState::Loading) => ("loading", None),
                        Some(ViewState::Ready) => ("ready", None),
                        Some(ViewState::Starting) => ("starting", None),
                        Some(ViewState::Running) => ("running", None),
                        Some(ViewState::Failed) => {
                            ("error", view.as_ref().and_then(|view| view.problem()))
                        }
                    }
                };
                StreamStatus {
                    web_encoder: self.web.encoder(&entry.id).map(str::to_owned),
                    on_wall: self.web.shows(&entry.id).1,
                    clients: clients
                        .iter()
                        .find(|client| !path.is_empty() && client.key == path)
                        .map_or(0, |client| client.clients),
                    path,
                    kind: "view",
                    id: Some(entry.id),
                    view: stream.as_ref().map(|stream| stream.kind.key()),
                    name: entry.name,
                    state,
                    detail,
                    camera_id: None,
                    encoder: view
                        .filter(|view| view.running())
                        .and_then(|view| view.encoder()),
                    cameras: included,
                    cameras_left_out: left_out,
                }
            })
            .collect();
        streams.extend(
            clients
                .into_iter()
                .filter(|stream| stream.kind != "view" && stream.clients > 0)
                .map(|stream| StreamStatus {
                    path: stream.key,
                    kind: stream.kind,
                    id: None,
                    view: None,
                    name: stream.name,
                    state: "running",
                    detail: None,
                    camera_id: None,
                    clients: stream.clients,
                    encoder: None,
                    web_encoder: None,
                    on_wall: false,
                    cameras: 1,
                    cameras_left_out: 0,
                }),
        );
        drop(live);
        RestreamStatus {
            state,
            detail,
            bind: base.bind,
            host: base.host,
            port: base.port,
            total_clients,
            streams,
        }
    }

    /// Whether the picture of the stream `id` is being made now: for a player,
    /// a browser or its tile on the video wall.
    pub fn plays(&self, id: &str) -> bool {
        if self.web.shows(id).0 {
            return true;
        }
        lock(&self.live)
            .as_ref()
            .and_then(|live| live.views.view(id))
            .is_some_and(|view| view.running())
    }

    /// Which camera streams the combined streams made now show, and whose
    /// pictures of them. Waits only for short locks.
    pub(crate) fn uses(&self) -> Vec<Use> {
        let mut uses = self.web.counters().uses();
        if let Some(live) = lock(&self.live).as_ref() {
            uses.extend(live.views.counters().uses());
        }
        uses
    }

    /// The port listened on now (tests).
    #[cfg(test)]
    pub(crate) fn bound_port(&self) -> Option<u16> {
        lock(&self.live)
            .as_ref()
            .map(|live| live.server.local_addr().port())
    }

    fn set_base(&self, base: Base) {
        *lock(&self.base) = base;
    }

    /// Follow the settings until `shutdown`; stops the server on the way
    /// out.
    pub async fn run(
        self: Arc<Self>,
        state: Arc<RwLock<AppState>>,
        mut shutdown: broadcast::Receiver<()>,
    ) {
        let hub = Arc::clone(&state.read().await.events);
        let followed = CancellationToken::new();
        let _ended = followed.clone().drop_guard();
        tokio::spawn(activity::follow(
            hub.subscribe(),
            Arc::clone(&self.activity),
            followed,
        ));
        loop {
            let config = state.read().await.config.restream.clone();
            let retry = self.apply(&state, &config).await;
            let retry_wait = async {
                if retry {
                    tokio::time::sleep(RETRY_AFTER).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                _ = shutdown.recv() => break,
                _ = self.changed.notified() => {}
                _ = retry_wait => {}
            }
        }
        self.wall.stop();
        self.web.stop();
        self.stop_live().await;
        let port = lock(&self.base).port;
        self.set_base(Base {
            port,
            ..Base::default()
        });
    }

    async fn stop_live(&self) {
        let live = lock(&self.live).take();
        if let Some(live) = live {
            live.stop().await;
            tracing::info!("Restreaming stopped");
        }
    }

    /// Bring the server in line with `config`; `true` when it should be
    /// tried again later (the listener could not start).
    async fn apply(&self, state: &Arc<RwLock<AppState>>, config: &RestreamConfig) -> bool {
        let host = advertised(config).await;
        if !config.enabled {
            self.stop_live().await;
            self.set_base(Base {
                host,
                port: config.port,
                ..Base::default()
            });
            return false;
        }
        let Ok(ip) = config.bind_address.trim().parse::<IpAddr>() else {
            self.stop_live().await;
            self.set_base(Base {
                state: "error",
                detail: Some(format!(
                    "The restreaming listen address '{}' is not an IP address",
                    config.bind_address
                )),
                bind: None,
                host,
                port: config.port,
            });
            return false;
        };
        let endpoint = Endpoint {
            address: SocketAddr::new(ip, config.port),
            access: config.access.clone(),
        };
        let running_at = lock(&self.live)
            .as_ref()
            .filter(|live| live.endpoint == endpoint)
            .map(|live| live.server.local_addr());
        if let Some(bound) = running_at {
            // Same listener; only the shown host may have changed.
            self.set_base(Base {
                state: "running",
                detail: None,
                bind: Some(bound.to_string()),
                host,
                port: bound.port(),
            });
            self.load(config);
            return false;
        }
        self.stop_live().await;
        self.set_base(Base {
            state: "starting",
            detail: None,
            bind: None,
            host: host.clone(),
            port: config.port,
        });
        match self.start(state, endpoint) {
            Ok(bound) => {
                tracing::info!(bind = %bound, "Restreaming started");
                self.set_base(Base {
                    state: "running",
                    detail: None,
                    bind: Some(bound.to_string()),
                    host,
                    port: bound.port(),
                });
                self.load(config);
                false
            }
            Err(detail) => {
                tracing::warn!(%detail, "Restreaming could not start");
                self.set_base(Base {
                    state: "error",
                    detail: Some(detail),
                    bind: None,
                    host,
                    port: config.port,
                });
                true
            }
        }
    }

    /// Serve the combined streams of `config` that can be read, and check
    /// each new or changed one in the background, apart from the others.
    fn load(&self, config: &RestreamConfig) {
        let mut usable: Vec<CombinedStream> = Vec::new();
        for entry in streams::read(&config.streams) {
            match entry.stream {
                Ok(stream) => usable.push(stream),
                Err(reason) => {
                    tracing::warn!(stream = %entry.name, %reason, "A combined stream is not available");
                }
            }
        }
        let to_load = lock(&self.live)
            .as_ref()
            .map(|live| live.views.sync(&usable))
            .unwrap_or_default();
        for view in to_load {
            tokio::task::spawn_blocking(move || view.load());
        }
    }

    /// Listen on `endpoint` and serve the cameras and views; the address
    /// listened on.
    fn start(
        &self,
        state: &Arc<RwLock<AppState>>,
        endpoint: Endpoint,
    ) -> Result<SocketAddr, String> {
        let address = endpoint.address;
        let listener = server::bind(address).map_err(|error| bind_problem(address, &error))?;
        let views = Arc::new(CompositeViews::for_app(
            Arc::clone(state),
            Arc::clone(&self.activity),
            Arc::clone(&self.wall),
            Arc::clone(&self.web),
        ));
        let app_cameras = Arc::new(AppCameras::new(Arc::clone(state)));
        let cameras = Arc::new(CameraRelays::new(app_cameras));
        let directory: Arc<dyn Directory> = Arc::new(Streams {
            views: Arc::clone(&views),
            cameras,
        });
        let server = Server::start(listener, directory, endpoint.access.clone(), self.options)
            .map_err(|error| bind_problem(address, &error))?;
        let bound = server.local_addr();
        *lock(&self.live) = Some(Live {
            endpoint,
            server,
            views,
        });
        Ok(bound)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;

    struct Running {
        service: Arc<RestreamService>,
        state: Arc<RwLock<AppState>>,
        shutdown: broadcast::Sender<()>,
        task: JoinHandle<()>,
    }

    impl Running {
        fn status(&self) -> RestreamStatus {
            loop {
                if let Ok(state) = self.state.try_read() {
                    return self
                        .service
                        .status(&state.config.restream, &state.config.cameras);
                }
                std::thread::yield_now();
            }
        }

        /// A combined stream's state and the reason.
        fn stream(&self, id: &str) -> (&'static str, Option<String>) {
            self.status()
                .streams
                .into_iter()
                .find(|stream| stream.id.as_deref() == Some(id))
                .map(|stream| (stream.state, stream.detail))
                .unwrap_or(("missing", None))
        }
    }

    fn combined(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({"id": id, "name": name, "kind": "stitched", "path": id,
            "width": 640, "height": 360, "codec": "vp8"})
    }

    fn app(config: AppConfig) -> Arc<RwLock<AppState>> {
        let path =
            std::env::temp_dir().join(format!("nw-restream-service-{}.json", uuid::Uuid::new_v4()));
        Arc::new(RwLock::new(AppState::with_database(
            config,
            path,
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )))
    }

    fn start(config: AppConfig) -> Running {
        let state = app(config);
        let service = Arc::new(RestreamService::new());
        let (shutdown, _) = broadcast::channel(1);
        let runner = Arc::clone(&service);
        let task = tokio::spawn(runner.run(Arc::clone(&state), shutdown.subscribe()));
        Running {
            service,
            state,
            shutdown,
            task,
        }
    }

    /// Restreaming on 127.0.0.1 at `port` (0: any free port).
    fn on_loopback(port: u16) -> AppConfig {
        let mut config = AppConfig::default();
        config.restream.enabled = true;
        config.restream.bind_address = "127.0.0.1".into();
        config.restream.port = port;
        config
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    async fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
        for _ in 0..100 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what} did not happen within 5 s");
    }

    /// An RTSP OPTIONS on 127.0.0.1:`port`: the reply's first line.
    async fn options(port: u16) -> std::io::Result<String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        stream
            .write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await?;
        let mut reply = Vec::new();
        let mut chunk = [0u8; 1024];
        while !reply.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .map_err(|_| std::io::Error::other("no reply"))??;
            if n == 0 {
                break;
            }
            reply.extend_from_slice(&chunk[..n]);
        }
        let text = String::from_utf8_lossy(&reply).into_owned();
        Ok(text.lines().next().unwrap_or_default().to_owned())
    }

    async fn refused(port: u16) -> bool {
        TcpStream::connect(("127.0.0.1", port)).await.is_err()
    }

    async fn end(running: Running) {
        let _ = running.shutdown.send(());
        tokio::time::timeout(Duration::from_secs(3), running.task)
            .await
            .expect("run() ended")
            .unwrap();
    }

    #[tokio::test]
    async fn switched_off_it_is_off_and_listens_nowhere() {
        let running = start(AppConfig::default());
        // Let the loop look at the settings.
        wait_for("the first look", || !running.status().host.is_empty()).await;
        let status = running.status();
        assert_eq!(status.state, "off");
        assert_eq!(status.bind, None);
        assert_eq!(status.detail, None);
        assert_eq!(status.port, 8554);
        assert_eq!(status.total_clients, 0);
        assert_eq!(running.service.bound_port(), None);
        assert!(
            status.streams.is_empty(),
            "no combined stream until one is added"
        );
        // A settings change that keeps it off binds nothing either.
        running.service.reconfigured();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(running.service.bound_port(), None);
        end(running).await;
    }

    #[tokio::test]
    async fn switching_it_on_listens_at_once_and_off_again_closes() {
        let running = start(AppConfig::default());
        wait_for("the first look", || !running.status().host.is_empty()).await;
        let port = free_port();
        running.state.write().await.config.restream = on_loopback(port).restream;
        running.service.reconfigured();
        wait_for("listening", || running.service.bound_port() == Some(port)).await;
        let status = running.status();
        assert_eq!(status.state, "running");
        assert_eq!(
            status.bind.as_deref(),
            Some(format!("127.0.0.1:{port}").as_str())
        );
        assert_eq!(status.port, port);
        let line = options(port).await.unwrap();
        assert!(line.starts_with("RTSP/1.0 200"), "{line}");

        running.state.write().await.config.restream.enabled = false;
        running.service.reconfigured();
        wait_for("stopped", || running.status().state == "off").await;
        assert_eq!(running.service.bound_port(), None);
        assert!(refused(port).await, "the port is closed");
        end(running).await;
    }

    #[tokio::test]
    async fn a_new_port_moves_the_listener() {
        let running = start(on_loopback(0));
        wait_for("listening", || running.service.bound_port().is_some()).await;
        let first = running.service.bound_port().unwrap();
        assert!(options(first).await.unwrap().starts_with("RTSP/1.0 200"));

        let second = free_port();
        running.state.write().await.config.restream.port = second;
        running.service.reconfigured();
        wait_for("moved", || running.service.bound_port() == Some(second)).await;
        assert_eq!(running.status().state, "running");
        assert!(options(second).await.unwrap().starts_with("RTSP/1.0 200"));
        assert!(refused(first).await, "the old port is closed");
        end(running).await;
    }

    #[tokio::test]
    async fn a_new_login_restarts_the_listener_on_the_same_port() {
        let port = free_port();
        let running = start(on_loopback(port));
        wait_for("listening", || running.service.bound_port() == Some(port)).await;
        {
            let mut st = running.state.write().await;
            st.config.restream.access = RestreamAccess {
                require_login: true,
                username: "tv".into(),
                password_ha1: super::super::config::password_ha1("tv", "pw"),
            };
        }
        running.service.reconfigured();
        // The same port, listening again, now asking for the login. (A path
        // that leads nowhere: the old listener answers 404 at once and
        // nothing is started.)
        let mut asked = false;
        for _ in 0..100 {
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)).await {
                let request = format!(
                    "DESCRIBE rtsp://127.0.0.1:{port}/cameras/none RTSP/1.0\r\nCSeq: 1\r\n\r\n"
                );
                if stream.write_all(request.as_bytes()).await.is_ok() {
                    let mut chunk = [0u8; 1024];
                    if let Ok(Ok(n)) =
                        tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk)).await
                    {
                        if String::from_utf8_lossy(&chunk[..n]).starts_with("RTSP/1.0 401") {
                            asked = true;
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(asked, "the restarted listener asks for the login");
        assert_eq!(running.status().state, "running");
        end(running).await;
    }

    #[tokio::test]
    async fn a_port_in_use_is_an_error_with_the_reason_and_recovers() {
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let running = start(on_loopback(port));
        wait_for("the error", || running.status().state == "error").await;
        let status = running.status();
        let detail = status.detail.clone().unwrap_or_default();
        assert!(detail.contains(&port.to_string()), "{detail}");
        assert!(detail.contains("in use"), "{detail}");
        assert_eq!(status.bind, None);
        assert_eq!(running.service.bound_port(), None);
        // The backend goes on: the state is still readable and writable.
        assert!(running.state.try_write().is_ok());
        assert!(!running.task.is_finished(), "the service keeps running");

        // Freed, the next settings change takes it.
        drop(holder);
        running.service.reconfigured();
        wait_for("listening", || running.service.bound_port() == Some(port)).await;
        assert_eq!(running.status().state, "running");
        assert_eq!(running.status().detail, None);
        end(running).await;
    }

    #[tokio::test]
    async fn a_listen_address_that_is_not_an_ip_is_an_error() {
        let mut config = on_loopback(0);
        config.restream.bind_address = "everywhere".into();
        let running = start(config);
        wait_for("the error", || running.status().state == "error").await;
        let detail = running.status().detail.unwrap_or_default();
        assert!(detail.contains("not an IP address"), "{detail}");
        end(running).await;
    }

    #[tokio::test]
    async fn shutdown_ends_run_and_closes_the_port() {
        let running = start(on_loopback(0));
        wait_for("listening", || running.service.bound_port().is_some()).await;
        let port = running.service.bound_port().unwrap();
        let service = Arc::clone(&running.service);
        let _ = running.shutdown.send(());
        tokio::time::timeout(Duration::from_secs(2), running.task)
            .await
            .expect("run() ends within 2 s")
            .unwrap();
        assert_eq!(service.status(&RestreamConfig::default(), &[]).state, "off");
        assert_eq!(service.bound_port(), None);
        assert!(refused(port).await);
    }

    #[tokio::test]
    async fn the_status_has_its_shape() {
        let mut config = on_loopback(0);
        config.restream.streams = vec![combined("shop", "Shop")];
        let running = start(config);
        wait_for("listening", || running.service.bound_port().is_some()).await;
        let status = running.status();
        assert_eq!(status.total_clients, 0);
        let value = serde_json::to_value(&status).unwrap();
        for key in [
            "state",
            "detail",
            "bind",
            "host",
            "port",
            "total_clients",
            "streams",
        ] {
            assert!(value.get(key).is_some(), "{key} in {value}");
        }
        let first = &value["streams"][0];
        assert_eq!(first["path"], "/views/shop");
        assert_eq!(first["kind"], "view");
        assert_eq!(first["view"], "stitched");
        assert_eq!(first["id"], "shop");
        assert_eq!(first["name"], "Shop");
        assert_eq!(first["clients"], 0);
        assert!(first["encoder"].is_null());
        end(running).await;
    }

    /// Recording comes first: a damaged combined stream stops neither the
    /// recorder's settings, nor the server, nor the other streams.
    #[tokio::test]
    async fn combined_streams_load_apart_and_a_damaged_one_says_so() {
        let mut document = serde_json::to_value(on_loopback(0)).unwrap();
        document["restream"]["streams"] = serde_json::json!([
            combined("shop", "Shop"),
            {"id": "bad", "name": "Bad", "kind": "smrt", "path": "bad"},
            "nonsense",
            combined("yard", "Yard"),
        ]);
        let config: AppConfig = serde_json::from_value(document).unwrap();
        let running = start(config);
        // Before the service looked at them: neither fine nor broken.
        assert_eq!(running.stream("shop").0, "loading");
        wait_for("listening", || running.service.bound_port().is_some()).await;
        assert_eq!(running.status().state, "running");
        let settled = |id: &str| running.stream(id).0 != "loading";
        wait_for("both are checked", || settled("shop") && settled("yard")).await;
        for id in ["shop", "yard"] {
            let (state, detail) = running.stream(id);
            // Without a VP8 encoder on this computer it says that instead.
            assert!(
                state == "ready" || detail.is_some_and(|d| d.contains("encoder")),
                "{id}: {state}"
            );
        }
        let (state, detail) = running.stream("bad");
        assert_eq!(state, "error");
        assert!(detail.unwrap().contains("could not be read"));
        assert_eq!(running.status().streams.len(), 4);
        // Off, they say so; the damaged one stays an error.
        running.state.write().await.config.restream.enabled = false;
        running.service.reconfigured();
        wait_for("off", || running.stream("shop").0 == "off").await;
        assert_eq!(running.stream("bad").0, "error");
        end(running).await;
    }

    #[tokio::test]
    async fn a_stream_added_or_removed_leaves_the_listener_alone() {
        let running = start(on_loopback(0));
        wait_for("listening", || running.service.bound_port().is_some()).await;
        let port = running.service.bound_port();
        let views = || {
            lock(&running.service.live)
                .as_ref()
                .map(|l| Arc::clone(&l.views))
        };
        running.state.write().await.config.restream.streams = vec![combined("shop", "Shop")];
        running.service.reconfigured();
        wait_for("added", || {
            views().is_some_and(|v| v.view("shop").is_some())
        })
        .await;
        running.state.write().await.config.restream.streams.clear();
        running.service.reconfigured();
        wait_for("removed", || {
            views().is_some_and(|v| v.view("shop").is_none())
        })
        .await;
        assert_eq!(running.service.bound_port(), port);
        end(running).await;
    }

    #[tokio::test]
    async fn settings_that_could_not_be_read_are_an_error_not_just_off() {
        let mut config = AppConfig::default();
        config.restream = serde_json::from_value(serde_json::json!({"port": "x"})).unwrap();
        let running = start(config);
        let status = running.status();
        assert_eq!(status.state, "error");
        assert!(status.detail.unwrap().contains("could not be read"));
        assert_eq!(running.service.bound_port(), None);
        end(running).await;
    }

    #[tokio::test]
    async fn a_smart_stream_opened_after_the_motion_shows_what_an_open_one_does() {
        use crate::events::NewEvent;
        use crate::restream::composite::bring_forward;
        use crate::restream::composite::director::Director;
        use crate::restream::composite::tiles::Snapshot;
        use crate::restream::urls::ViewKind;

        let mut config = AppConfig::default();
        config.cameras = vec![CameraConfig::new("Yard", "rtsp://127.0.0.1:9/yard")];
        let camera = config.cameras[0].id.clone();
        let cameras = config.cameras.clone();
        let running = start(config);
        // Restreaming stays off.
        wait_for("running", || !lock(&running.service.base).host.is_empty()).await;
        let stream: CombinedStream = serde_json::from_value(serde_json::json!({
            "id": "smartv", "name": "SMARTV", "kind": "smart", "path": "smartv",
            "wall": {"shown": true}
        }))
        .unwrap();
        let snapshot = Snapshot {
            cameras,
            settings: stream.view.clone(),
        };
        let desktop = |lease| {
            let open = Some((&stream, &snapshot));
            let opened = running.service.wall.watch("ui", &[], open, lease);
            opened.unwrap().forward
        };
        let browser = |director: &mut Director| {
            let seen = &running.service.web.activity;
            bring_forward(
                director,
                ViewKind::Smart,
                &snapshot,
                seen,
                std::time::Instant::now(),
            )
        };
        // A desktop looked once and turned to something else.
        assert!(desktop(Duration::from_millis(1)).is_empty());
        let mut open_all_along = Director::default();
        assert!(browser(&mut open_all_along).is_empty());

        let hub = Arc::clone(&running.state.read().await.events);
        let event = hub.start(NewEvent::new(
            Some(camera.clone()),
            nw_core::event::EventKind::Motion,
            nw_core::event::EventSource::Plugin,
        ));
        wait_for("the browser's view", || {
            browser(&mut open_all_along) == [camera.as_str()]
        })
        .await;
        hub.end(event.id);
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Within the time a camera is kept, every view shows it large.
        assert_eq!(browser(&mut open_all_along), [camera.as_str()]);
        assert_eq!(browser(&mut Director::default()), [camera.as_str()]);
        assert_eq!(desktop(Duration::from_secs(10)), [camera.as_str()]);
        end(running).await;
    }
}
