//! Camera security check: a per-camera report of weak points, each with what
//! to do about it in plain words (`camera.security.*`).
//!
//! The checks ([`checks`]): a default or weak saved password, streams and
//! camera control without encryption, the `rtsps://` certificate's trust
//! (read from [`crate::camera_tls`]), the firmware version and its changes,
//! and a camera configured at a public internet address.
//!
//! Kept apart from everything that shows or records video:
//!
//! - A report is built from memory only ([`CameraSecurity::report`]): the
//!   camera's settings, its certificate status, the firmware log and the
//!   cached class of its address. No network or file I/O, so the IPC methods
//!   answer at once.
//! - Passwords are compared in memory with a list of well-known defaults;
//!   nothing is sent to the camera to test them, and no password, username or
//!   URL reaches a report, a log line or an IPC answer.
//! - The firmware version comes from the identity poller's existing ONVIF
//!   `GetDeviceInformation` reply ([`crate::camera_identity`]). The
//!   background task ([`run`]) sends nothing to cameras: once a minute it
//!   copies those versions into the firmware log and refreshes stale DNS
//!   answers for camera host names (3 s timeout).
//! - A re-check ([`CameraSecurity::refresh`]) runs as one background job at a
//!   time, at most every [`REFRESH_COOLDOWN`], capped at [`REFRESH_LIMIT`].
//!   For an ONVIF camera whose version the poller has not learned it may read
//!   `GetDeviceInformation` once, at most every [`ONVIF_READ_EVERY`] per
//!   camera, with at most one request carrying the password and no retry
//!   (a camera's sign-in budget), so it cannot lock an account.
//! - Locks are held for a few map operations only, never across `.await`.

pub(crate) mod checks;
mod firmware_log;
mod net;
mod weak_passwords;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use nw_core::camera::CameraConfig;
use nw_core::camera_security::CameraSecurityReport;
use serde::Serialize;
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::camera_identity::CameraIdentities;
use crate::discovery::detect::budget::AuthBudget;
use crate::discovery::onvif::{Credentials, SoapClient};
use firmware_log::{FirmwareLog, Observed};
use net::HostClass;

/// The firmware log's file in the recorder's state folder.
pub const FILE_NAME: &str = "camera-firmware.json";

const TICK: Duration = Duration::from_secs(60);
/// A host name's DNS answer is looked up again after this long.
const DNS_TTL: Duration = Duration::from_secs(10 * 60);
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
const ONVIF_TIMEOUT: Duration = Duration::from_secs(8);
/// A re-check reads a camera's ONVIF service at most this often.
pub const ONVIF_READ_EVERY: Duration = Duration::from_secs(10 * 60);
/// Re-checks start at most this often.
pub const REFRESH_COOLDOWN: Duration = Duration::from_secs(15);
/// A re-check gives up after this long.
pub const REFRESH_LIMIT: Duration = Duration::from_secs(60);

/// The answer to `camera.security.refresh`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RefreshStarted {
    /// A re-check started now; reports say `refreshing` until it ends.
    pub started: bool,
    /// When `started` is false: seconds until another may start.
    pub retry_after_secs: u64,
}

#[derive(Default)]
struct Inner {
    firmware: FirmwareLog,
    /// The log holds something not written yet.
    unsaved: bool,
    /// Host name → when it was looked up, and its class.
    dns: HashMap<String, (Instant, HostClass)>,
    /// Camera id → the last on-demand ONVIF read.
    onvif_read: HashMap<String, Instant>,
    last_refresh: Option<Instant>,
}

impl Inner {
    fn host_class(&self, camera: &CameraConfig) -> HostClass {
        if checks::local(camera).is_some() {
            return HostClass::NoHost;
        }
        checks::hosts(camera)
            .iter()
            .map(|host| match net::classify_literal(host) {
                HostClass::Unknown => self
                    .dns
                    .get(host)
                    .map_or(HostClass::Unknown, |(_, class)| *class),
                known => known,
            })
            .fold(HostClass::NoHost, HostClass::worst)
    }
}

/// The security check's state, shared by the IPC handler and [`run`].
#[derive(Default)]
pub struct CameraSecurity {
    inner: Mutex<Inner>,
    /// Where the firmware log is saved; unset (tests): kept in memory only.
    store: OnceLock<PathBuf>,
    refreshing: AtomicBool,
}

/// A configured network camera, as the background work needs it.
struct Target {
    id: String,
    hosts: Vec<String>,
    device_url: Option<String>,
    credentials: Option<Credentials>,
}

fn targets(cameras: &[CameraConfig], only: Option<&str>) -> Vec<Target> {
    cameras
        .iter()
        .filter(|camera| only.is_none_or(|id| camera.id == id))
        .filter(|camera| checks::local(camera).is_none())
        .map(|camera| Target {
            id: camera.id.clone(),
            hosts: checks::hosts(camera),
            device_url: camera.onvif.as_ref().map(|onvif| onvif.device_url.clone()),
            credentials: crate::onvif_events::credentials(camera),
        })
        .collect()
}

/// Clears the "re-check running" flag however the job ends.
struct Running(Arc<CameraSecurity>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.refreshing.store(false, Ordering::SeqCst);
    }
}

impl CameraSecurity {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether a re-check is running.
    pub fn is_refreshing(&self) -> bool {
        self.refreshing.load(Ordering::SeqCst)
    }

    /// The camera's report, from memory only (see the module).
    pub fn report(&self, camera: &CameraConfig, now_ms: i64) -> CameraSecurityReport {
        let (firmware, host) = {
            let inner = self.inner();
            (inner.firmware.info(&camera.id), inner.host_class(camera))
        };
        let facts = checks::Facts {
            tls: crate::camera_tls::status(&camera.id),
            firmware,
            host,
        };
        checks::build_report(camera, &facts, now_ms, self.is_refreshing())
    }

    /// Every camera's report, by camera id.
    pub fn reports(
        &self,
        cameras: &[CameraConfig],
        now_ms: i64,
    ) -> BTreeMap<String, CameraSecurityReport> {
        cameras
            .iter()
            .map(|camera| (camera.id.clone(), self.report(camera, now_ms)))
            .collect()
    }

    /// Start a re-check of one camera (`only`) or all, in the background.
    /// Returns at once; refused while one runs or within [`REFRESH_COOLDOWN`]
    /// of the last.
    pub fn refresh(
        self: &Arc<Self>,
        state: Arc<RwLock<AppState>>,
        only: Option<String>,
    ) -> RefreshStarted {
        {
            let mut inner = self.inner();
            if self.is_refreshing() {
                return RefreshStarted {
                    started: false,
                    retry_after_secs: 5,
                };
            }
            if let Some(wait) = inner
                .last_refresh
                .and_then(|at| REFRESH_COOLDOWN.checked_sub(at.elapsed()))
                .filter(|wait| !wait.is_zero())
            {
                return RefreshStarted {
                    started: false,
                    retry_after_secs: wait.as_secs().max(1),
                };
            }
            inner.last_refresh = Some(Instant::now());
            self.refreshing.store(true, Ordering::SeqCst);
        }
        let running = Running(Arc::clone(self));
        tokio::spawn(async move {
            let security = Arc::clone(&running.0);
            if tokio::time::timeout(REFRESH_LIMIT, security.recheck(&state, only.as_deref()))
                .await
                .is_err()
            {
                tracing::debug!("Camera security re-check stopped at its time limit");
            }
            // Also what a re-check stopped half-way learned.
            security.save_news().await;
            drop(running);
        });
        RefreshStarted {
            started: true,
            retry_after_secs: 0,
        }
    }

    async fn recheck(&self, state: &RwLock<AppState>, only: Option<&str>) {
        let (targets, identities) = {
            let st = state.read().await;
            (
                targets(&st.config.cameras, only),
                Arc::clone(&st.identities),
            )
        };
        self.copy_identities(&identities, &targets);
        self.resolve_hosts(&targets, true).await;
        for target in &targets {
            let Some(device_url) = target.device_url.as_deref() else {
                continue;
            };
            if identities.firmware(&target.id).is_some() || !self.onvif_read_due(&target.id) {
                continue;
            }
            if let Some(version) = read_firmware(device_url, target.credentials.as_ref()).await {
                self.observe(&target.id, &version);
            }
        }
    }

    /// Take an on-demand ONVIF read of the camera if none was taken within
    /// [`ONVIF_READ_EVERY`] (and count this one).
    fn onvif_read_due(&self, camera_id: &str) -> bool {
        let mut inner = self.inner();
        let due = inner
            .onvif_read
            .get(camera_id)
            .is_none_or(|at| at.elapsed() >= ONVIF_READ_EVERY);
        if due {
            inner
                .onvif_read
                .insert(camera_id.to_owned(), Instant::now());
        }
        due
    }

    /// Record a version the camera reported.
    fn observe(&self, camera_id: &str, version: &str) {
        let observed = {
            let mut inner = self.inner();
            let observed = inner
                .firmware
                .observe(camera_id, version, crate::events::now_ms());
            inner.unsaved |= observed.is_news();
            observed
        };
        if let Observed::Changed { previous } = &observed {
            tracing::info!(
                camera = %camera_id,
                previous = %previous,
                current = %version.trim(),
                "Camera firmware changed"
            );
        }
    }

    /// Copy the versions the identity poller learned.
    fn copy_identities(&self, identities: &CameraIdentities, targets: &[Target]) {
        for target in targets {
            if let Some(version) = identities.firmware(&target.id) {
                self.observe(&target.id, &version);
            }
        }
    }

    /// Look up camera host names whose answer is missing or older than
    /// [`DNS_TTL`] (all of them when `force`).
    async fn resolve_hosts(&self, targets: &[Target], force: bool) {
        let mut names: Vec<&str> = targets
            .iter()
            .flat_map(|target| target.hosts.iter().map(String::as_str))
            .filter(|host| net::classify_literal(host) == HostClass::Unknown)
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let stale = force
                || self
                    .inner()
                    .dns
                    .get(name)
                    .is_none_or(|(at, _)| at.elapsed() >= DNS_TTL);
            if !stale {
                continue;
            }
            let class = lookup(name).await;
            self.looked_up(name, class);
        }
    }

    /// Keep a lookup's answer. A failed one keeps the last answer: a public
    /// address does not become unknown because DNS is down for a moment.
    fn looked_up(&self, name: &str, class: HostClass) {
        let mut inner = self.inner();
        let last = inner.dns.get(name).map(|(_, class)| *class);
        let class = match (class, last) {
            (HostClass::Unknown, Some(last)) => last,
            (class, _) => class,
        };
        inner.dns.insert(name.to_owned(), (Instant::now(), class));
    }

    /// Forget unused host names, and cameras no longer configured (`held`:
    /// the ids of those the camera limit stopped, which may return).
    fn prune(&self, cameras: &[CameraConfig], held: &[String]) {
        let ids: Vec<&str> = cameras
            .iter()
            .map(|camera| camera.id.as_str())
            .chain(held.iter().map(String::as_str))
            .collect();
        let hosts: Vec<String> = cameras.iter().flat_map(checks::hosts).collect();
        let mut inner = self.inner();
        inner.dns.retain(|host, _| hosts.contains(host));
        inner.onvif_read.retain(|id, _| ids.contains(&id.as_str()));
        let forgot = inner.firmware.retain(|id| ids.contains(&id));
        inner.unsaved |= forgot;
    }

    /// Write the firmware log if it holds something new, off the async
    /// threads; a failure is logged and the log stays in memory.
    async fn save_news(&self) {
        let Some(path) = self.store.get().cloned() else {
            return;
        };
        let log = {
            let mut inner = self.inner();
            if !std::mem::take(&mut inner.unsaved) {
                return;
            }
            inner.firmware.clone()
        };
        match tokio::task::spawn_blocking(move || log.save(&path)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "Could not save the camera firmware log"),
            Err(error) => tracing::warn!(%error, "Could not save the camera firmware log"),
        }
    }

    /// Load the firmware log saved at `path`, keeping anything seen since.
    async fn load(&self, path: PathBuf) {
        let _ = self.store.set(path.clone());
        let saved = tokio::task::spawn_blocking(move || FirmwareLog::load(&path))
            .await
            .unwrap_or_default();
        let mut inner = self.inner();
        let seen = std::mem::replace(&mut inner.firmware, saved);
        inner.firmware.absorb(&seen);
    }
}

/// The class of a host name from DNS; [`HostClass::Unknown`] when it does
/// not resolve within [`DNS_TIMEOUT`].
async fn lookup(host: &str) -> HostClass {
    match tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, 0))).await {
        Ok(Ok(found)) => {
            let addresses: Vec<std::net::IpAddr> = found.map(|address| address.ip()).collect();
            net::classify_resolved(&addresses)
        }
        _ => HostClass::Unknown,
    }
}

/// The camera's firmware version from one `GetDeviceInformation`, with at
/// most one request carrying the password (none retried) and timeouts.
async fn read_firmware(device_url: &str, credentials: Option<&Credentials>) -> Option<String> {
    let budget = Arc::new(AuthBudget::new(1, None));
    let mut client = SoapClient::new().ok()?.with_budget(budget, 1);
    // The device's clock, asked without the password, so a digest is accepted.
    let _ = tokio::time::timeout(ONVIF_TIMEOUT, client.sync_clock(device_url)).await;
    let reply = tokio::time::timeout(
        ONVIF_TIMEOUT,
        client.call(device_url, "<tds:GetDeviceInformation/>", credentials),
    )
    .await
    .ok()?
    .ok()?;
    crate::camera_identity::parse_firmware(&reply)
}

/// Keep the firmware log and DNS answers current until shutdown (see the
/// module). `store`: where the firmware log is saved (`None`: memory only).
pub async fn run(
    state: Arc<RwLock<AppState>>,
    security: Arc<CameraSecurity>,
    store: Option<PathBuf>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    if let Some(path) = store {
        security.load(path).await;
    }
    loop {
        let (cameras, held, identities) = {
            let st = state.read().await;
            let held: Vec<String> = st
                .config
                .cameras_over_limit
                .iter()
                .map(|camera| camera.id.clone())
                .collect();
            (st.config.cameras.clone(), held, Arc::clone(&st.identities))
        };
        let targets = targets(&cameras, None);
        security.copy_identities(&identities, &targets);
        security.resolve_hosts(&targets, false).await;
        security.prune(&cameras, &held);
        security.save_news().await;
        tokio::select! {
            _ = shutdown.recv() => return,
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}
