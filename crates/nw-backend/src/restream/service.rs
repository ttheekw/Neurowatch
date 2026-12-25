//! The restreaming service: follows the `restream` settings and runs the
//! RTSP server while they say so ([`RestreamService::run`]).
//!
//! Isolation:
//! - Switched off (the default) it does nothing at all: no socket, no task
//!   besides its own wait for a settings change.
//! - Switched on with no player it listens and follows the event hub for
//!   the Motion and Smart views (cheap); cameras are relayed and views
//!   composed only while a player watches them.
//! - A listen address that cannot be had (a port in use, a missing
//!   address) leaves the status at `error` with the reason, tried again on
//!   the next settings change and every [`RETRY_AFTER`]. Nothing here
//!   returns an error to the rest of the backend or waits on a camera.
//! - Settings changes apply at once ([`RestreamService::reconfigured`]): a
//!   new address, port or login restarts the listener (players reconnect);
//!   composite settings are picked up by the running views themselves.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use nw_core::camera::CameraConfig;
use serde::Serialize;
use tokio::sync::{broadcast, Notify, RwLock};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use crate::events::EventHub;

use super::activity::{self, SharedActivity};
use super::composite::CompositeViews;
use super::config::{CompositeConfig, RestreamAccess, RestreamConfig, DEFAULT_PORT};
use super::layout::MAX_TILES;
use super::net;
use super::relay::{AppCameras, CameraRelays};
use super::server::{self, Directory, Found, Options, Server};
use super::source::MediaSource;
use super::urls::{resolve, Target, ViewKind};

/// A listener that could not start is tried again this often.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

/// One stream in the status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamStatus {
    /// Its address's path (`/cameras/<slug>[/sub]`, `/views/<kind>`).
    pub path: String,
    /// `camera` or `view`.
    pub kind: &'static str,
    pub name: String,
    /// The camera of a camera stream ([`RestreamStatus::with_camera_ids`]),
    /// so a camera-limited user's status can be trimmed to their cameras.
    pub camera_id: Option<String>,
    pub clients: usize,
    /// What encodes a running composite view (`VA-API`, `CPU (VP8)`, …);
    /// `None` for cameras (never re-encoded) and views not running.
    pub encoder: Option<String>,
    /// Why a composite view could not be made when a player last asked for
    /// it (no encoder for the chosen video format).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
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
    /// Included cameras a composite view has no room for
    /// ([`super::layout::MAX_TILES`]; [`RestreamStatus::with_left_out`]).
    pub cameras_left_out: usize,
    /// The three composite views, then every camera stream with players.
    pub streams: Vec<StreamStatus>,
}

impl RestreamStatus {
    /// With how many of `cameras` the composite views leave out: the last
    /// included ones beyond a view's room.
    pub fn with_left_out(mut self, cameras: &[CameraConfig], composite: &CompositeConfig) -> Self {
        let included = cameras
            .iter()
            .filter(|camera| composite.includes(&camera.id))
            .count();
        self.cameras_left_out = included.saturating_sub(MAX_TILES);
        self
    }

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
    /// Ends the event hub follower.
    follow: CancellationToken,
}

impl Live {
    async fn stop(self) {
        self.follow.cancel();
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
    /// views. Kept across listener restarts; fed only while switched on.
    activity: Arc<SharedActivity>,
    options: Options,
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
        Self {
            base: Mutex::new(Base::default()),
            live: Mutex::new(None),
            changed: Notify::new(),
            activity: Arc::new(SharedActivity::default()),
            options,
        }
    }

    /// The settings changed: apply them now.
    pub fn reconfigured(&self) {
        if let Some(live) = lock(&self.live).as_ref() {
            live.views.clear_problems();
        }
        self.changed.notify_one();
    }

    /// The server's state and its players now. Never waits on anything but
    /// two short locks.
    pub fn status(&self) -> RestreamStatus {
        let base = lock(&self.base).clone();
        let live = lock(&self.live);
        let (clients, total_clients) = live.as_ref().map_or_else(
            || (Vec::new(), 0),
            |live| (live.server.streams(), live.server.total_clients()),
        );
        let mut streams: Vec<StreamStatus> = ViewKind::ALL
            .into_iter()
            .map(|kind| {
                let path = kind.path();
                let watching = clients
                    .iter()
                    .find(|stream| stream.key == path)
                    .map_or(0, |stream| stream.clients);
                let view = live.as_ref().and_then(|live| live.views.view(kind));
                let problem = view.as_ref().and_then(|view| view.problem());
                let encoder = view
                    .filter(|view| view.running())
                    .and_then(|view| view.encoder());
                StreamStatus {
                    path,
                    kind: "view",
                    name: kind.label().to_owned(),
                    camera_id: None,
                    clients: watching,
                    encoder,
                    problem,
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
                    name: stream.name,
                    camera_id: None,
                    clients: stream.clients,
                    encoder: None,
                    problem: None,
                }),
        );
        drop(live);
        RestreamStatus {
            state: base.state,
            detail: base.detail,
            bind: base.bind,
            host: base.host,
            port: base.port,
            total_clients,
            cameras_left_out: 0,
            streams,
        }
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
        loop {
            let config = state.read().await.config.restream.clone();
            let retry = self.apply(&state, &hub, &config).await;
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
    async fn apply(
        &self,
        state: &Arc<RwLock<AppState>>,
        hub: &Arc<EventHub>,
        config: &RestreamConfig,
    ) -> bool {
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
        self.activity.set_window(Duration::from_secs(u64::from(
            config.composite.inactivity_secs,
        )));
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
        match self.start(state, hub, endpoint) {
            Ok(bound) => {
                tracing::info!(bind = %bound, "Restreaming started");
                self.set_base(Base {
                    state: "running",
                    detail: None,
                    bind: Some(bound.to_string()),
                    host,
                    port: bound.port(),
                });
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

    /// Listen on `endpoint` and serve the cameras and views; the address
    /// listened on.
    fn start(
        &self,
        state: &Arc<RwLock<AppState>>,
        hub: &Arc<EventHub>,
        endpoint: Endpoint,
    ) -> Result<SocketAddr, String> {
        let address = endpoint.address;
        let listener = server::bind(address).map_err(|error| bind_problem(address, &error))?;
        let views = Arc::new(CompositeViews::for_app(
            Arc::clone(state),
            Arc::clone(&self.activity),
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
        let follow = CancellationToken::new();
        tokio::spawn(activity::follow(
            hub.subscribe(),
            Arc::clone(&self.activity),
            follow.clone(),
        ));
        *lock(&self.live) = Some(Live {
            endpoint,
            server,
            views,
            follow,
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
        wait_for("the first look", || {
            !running.service.status().host.is_empty()
        })
        .await;
        let status = running.service.status();
        assert_eq!(status.state, "off");
        assert_eq!(status.bind, None);
        assert_eq!(status.detail, None);
        assert_eq!(status.port, 8554);
        assert_eq!(status.total_clients, 0);
        assert_eq!(running.service.bound_port(), None);
        // The three views are always listed, idle.
        let views: Vec<&str> = status.streams.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(views, ["/views/stitched", "/views/motion", "/views/smart"]);
        assert!(status
            .streams
            .iter()
            .all(|s| s.clients == 0 && s.encoder.is_none() && s.kind == "view"));
        // A settings change that keeps it off binds nothing either.
        running.service.reconfigured();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(running.service.bound_port(), None);
        end(running).await;
    }

    #[tokio::test]
    async fn switching_it_on_listens_at_once_and_off_again_closes() {
        let running = start(AppConfig::default());
        wait_for("the first look", || {
            !running.service.status().host.is_empty()
        })
        .await;
        let port = free_port();
        running.state.write().await.config.restream = on_loopback(port).restream;
        running.service.reconfigured();
        wait_for("listening", || running.service.bound_port() == Some(port)).await;
        let status = running.service.status();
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
        wait_for("stopped", || running.service.status().state == "off").await;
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
        assert_eq!(running.service.status().state, "running");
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
        assert_eq!(running.service.status().state, "running");
        end(running).await;
    }

    #[tokio::test]
    async fn a_port_in_use_is_an_error_with_the_reason_and_recovers() {
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let running = start(on_loopback(port));
        wait_for("the error", || running.service.status().state == "error").await;
        let status = running.service.status();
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
        assert_eq!(running.service.status().state, "running");
        assert_eq!(running.service.status().detail, None);
        end(running).await;
    }

    #[tokio::test]
    async fn a_listen_address_that_is_not_an_ip_is_an_error() {
        let mut config = on_loopback(0);
        config.restream.bind_address = "everywhere".into();
        let running = start(config);
        wait_for("the error", || running.service.status().state == "error").await;
        let detail = running.service.status().detail.unwrap_or_default();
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
        assert_eq!(service.status().state, "off");
        assert_eq!(service.bound_port(), None);
        assert!(refused(port).await);
    }

    #[tokio::test]
    async fn the_status_counts_a_views_players_and_names_its_streams() {
        let running = start(on_loopback(0));
        wait_for("listening", || running.service.bound_port().is_some()).await;
        let status = running.service.status();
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
        assert_eq!(first["path"], "/views/stitched");
        assert_eq!(first["kind"], "view");
        assert_eq!(first["name"], "Stitched View");
        assert_eq!(first["clients"], 0);
        assert!(first["encoder"].is_null());
        end(running).await;
    }
}
