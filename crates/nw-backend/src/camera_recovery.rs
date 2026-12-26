//! Find my camera again: an offline network camera found at another IP
//! address by its hardware identity (`CameraConfig::hardware`, saved by
//! [`crate::camera_identity`] while it streamed), then suggested to an
//! administrator or, for a camera that follows its address
//! (`CameraConfig::auto_follow_ip`), moved there. The camera keeps its id, so
//! everything kept per camera stays with it (`nw_core::camera_move`).
//!
//! Kept apart from live view and recording, and quiet:
//! - Only enabled network cameras configured by IPv4 address that are
//!   unreachable (offline, refusing their login, or presenting another
//!   certificate) for [`OFFLINE_GRACE`] are looked for; a streaming camera's
//!   connection is never touched, and the move restarts only the moved one.
//! - One search serves every camera that is offline at the time, at most
//!   every [`SWEEP_COOLDOWN`], and each camera at most every
//!   [`CAMERA_COOLDOWN`]. A search multicasts one WS-Discovery probe and one
//!   SADP inquiry, asks the devices that answered who they are without a
//!   password, and reads this computer's neighbour (ARP) table; every step
//!   has a time limit, shutdown stops it, and failures only end it.
//! - A device is the camera only by its normalized serial number or MAC
//!   address, never by maker or model; when both are known to both sides,
//!   both must agree. Exactly one device may match, at an address no healthy
//!   camera uses: none or several, and nothing happens.
//! - A camera with a saved login has the one match check it with at most one
//!   request carrying the password (an RTSP `DESCRIBE`, else ONVIF
//!   `GetDeviceInformation`, both by digest). A refusal is remembered and the
//!   password is not sent there again; nothing is ever retried.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hash, Hasher};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nw_core::camera::{CameraConfig, CameraId, HardwareIdentity};
use nw_core::camera_move::{
    url_ipv4, AppliedMove, FindResult, FindStatus, MatchedBy, MoveList, MoveSuggestion,
};
use nw_core::event::{EventKind, EventSource};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::camera_identity::normalize_mac;
use crate::discovery::onvif::{self, Credentials, OnvifError, SoapClient};
use crate::events::NewEvent;
use crate::viewer::ViewerManager;

/// Unreachable this long before a camera is looked for: its own reconnects
/// had their chance.
pub const OFFLINE_GRACE: Duration = Duration::from_secs(60);
/// One automatic search per camera this often at most.
pub const CAMERA_COOLDOWN: Duration = Duration::from_secs(5 * 60);
/// Between two automatic searches, whatever cameras they were for.
pub const SWEEP_COOLDOWN: Duration = Duration::from_secs(2 * 60);
/// How often the cameras' states are looked at (no traffic).
const TICK: Duration = Duration::from_secs(15);
/// How long a search listens for answers to its probes.
const LISTEN: Duration = Duration::from_secs(3);
/// Longest the devices that answered are asked who they are.
const ASK_LIMIT: Duration = Duration::from_secs(10);
/// Longest one device is asked.
const ASK_ONE: Duration = Duration::from_secs(6);
/// Devices asked per search, and at once.
const MAX_ASKED: usize = 32;
const ASK_AT_ONCE: usize = 4;
/// Most devices one search keeps.
const MAX_DEVICES: usize = 512;
/// Longest a whole search may take.
const SWEEP_LIMIT: Duration = Duration::from_secs(25);
/// Longest the check of the one match may take.
const VERIFY_LIMIT: Duration = Duration::from_secs(10);
/// A search asked for by hand waits this long for one already running.
const FIND_WAIT: Duration = Duration::from_secs(30);
/// A refused login is not offered again by hand for this long (and never by
/// the automatic search while the camera keeps that login).
const REFUSED_FOR: Duration = Duration::from_secs(10 * 60);
/// Recent moves kept for `camera.relocate.list`.
const MAX_MOVED: usize = 8;

/// A camera whose connection works (as health events read it).
pub(crate) fn is_online(state: &str) -> bool {
    matches!(state, "streaming" | "recording_ready")
}

/// A camera that cannot be reached at its saved address: offline, or
/// answered by something that refuses its login or presents another
/// certificate (perhaps another device that took its address).
pub(crate) fn is_unreachable(state: &str) -> bool {
    matches!(
        state,
        "offline"
            | crate::pipeline::supervisor::UNAUTHORIZED
            | crate::pipeline::supervisor::CERTIFICATE_CHANGED
    )
}

// ---------------------------------------------------------------------------
// Matching (pure)
// ---------------------------------------------------------------------------

/// Serial numbers devices report when they have none.
const PLACEHOLDER_SERIALS: &[&str] = &[
    "UNKNOWN",
    "NONE",
    "NULL",
    "DEFAULT",
    "N/A",
    "SERIAL",
    "SERIALNUMBER",
    "0123456789",
    "123456789",
    "1234567890",
    "TOBEFILLEDBYO.E.M.",
];

/// A serial number compared as upper case without spaces; None for one that
/// identifies nothing (too short, a placeholder, one repeated character).
pub fn normalize_serial(text: &str) -> Option<String> {
    let serial: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect::<String>()
        .to_uppercase();
    let meaningful = serial.chars().filter(char::is_ascii_alphanumeric).count();
    let mut chars = serial.chars();
    let repeated = chars.next().is_some_and(|first| chars.all(|c| c == first));
    if meaningful < 4 || repeated || PLACEHOLDER_SERIALS.contains(&serial.as_str()) {
        return None;
    }
    Some(serial)
}

/// What identifies a camera, normalized for comparison.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub serial: Option<String>,
    pub mac: Option<String>,
}

impl Identity {
    /// From a saved identity; None when neither a serial nor a MAC is usable.
    pub fn of(hardware: &HardwareIdentity) -> Option<Self> {
        let identity = Self {
            serial: hardware.serial.as_deref().and_then(normalize_serial),
            mac: hardware.mac.as_deref().and_then(normalize_mac),
        };
        (identity.serial.is_some() || identity.mac.is_some()).then_some(identity)
    }
}

/// One device a search found, with what it reveals about itself without a
/// password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub ip: Ipv4Addr,
    pub serial: Option<String>,
    pub mac: Option<String>,
    /// Its ONVIF device service, pinned to `ip`.
    pub device_url: Option<String>,
}

impl Device {
    fn new(ip: Ipv4Addr) -> Self {
        Self {
            ip,
            serial: None,
            mac: None,
            device_url: None,
        }
    }
}

/// A hardware identity a client sent (a camera added from a network
/// search), in the saved form: the MAC normalized, texts trimmed and
/// bounded; None when it identifies nothing.
pub fn cleaned_hardware(hardware: HardwareIdentity) -> Option<HardwareIdentity> {
    let text = |value: Option<String>| {
        value
            .map(|v| {
                v.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect::<String>()
            })
            .filter(|v| !v.is_empty())
    };
    let cleaned = HardwareIdentity {
        mac: hardware.mac.as_deref().and_then(normalize_mac),
        serial: text(hardware.serial).filter(|serial| normalize_serial(serial).is_some()),
        manufacturer: text(hardware.manufacturer),
        model: text(hardware.model),
    };
    cleaned.identifies().then_some(cleaned)
}

/// Devices merged per address: what any method learned about it, the first
/// report of each detail kept.
pub fn merge_by_address(devices: impl IntoIterator<Item = Device>) -> Vec<Device> {
    let mut merged: Vec<Device> = Vec::new();
    for device in devices {
        let room = merged.len() < MAX_DEVICES;
        match merged.iter_mut().find(|known| known.ip == device.ip) {
            Some(known) => {
                known.serial = known.serial.take().or(device.serial);
                known.mac = known.mac.take().or(device.mac);
                known.device_url = known.device_url.take().or(device.device_url);
            }
            None if room => merged.push(device),
            None => {}
        }
    }
    merged
}

/// Whether `device` is the camera `identity` names, and by what. A detail
/// both know and that differs rules the device out; one only one side knows
/// proves nothing either way; at least one must agree.
pub fn matched_by(identity: &Identity, device: &Device) -> Option<MatchedBy> {
    let compare = |ours: &Option<String>, theirs: Option<String>| match (ours, theirs) {
        (Some(ours), Some(theirs)) => Some(*ours == theirs),
        _ => None,
    };
    let serial = compare(
        &identity.serial,
        device.serial.as_deref().and_then(normalize_serial),
    );
    let mac = compare(&identity.mac, device.mac.as_deref().and_then(normalize_mac));
    match (serial, mac) {
        (Some(false), _) | (_, Some(false)) | (None, None) => None,
        (Some(true), Some(true)) => Some(MatchedBy::SerialAndMac),
        (Some(true), None) => Some(MatchedBy::Serial),
        (None, Some(true)) => Some(MatchedBy::Mac),
    }
}

/// What a search found for one camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    NotFound,
    /// Devices at this many addresses match.
    Ambiguous(usize),
    One(Device, MatchedBy),
}

/// The one device matching `identity`, at an address not `excluded`.
pub fn find_unique(
    identity: &Identity,
    devices: &[Device],
    excluded: &HashSet<Ipv4Addr>,
) -> Lookup {
    let mut found: Vec<(&Device, MatchedBy)> = Vec::new();
    for device in devices.iter().filter(|d| !excluded.contains(&d.ip)) {
        if let Some(by) = matched_by(identity, device) {
            if !found.iter().any(|(known, _)| known.ip == device.ip) {
                found.push((device, by));
            }
        }
    }
    match found.as_slice() {
        [] => Lookup::NotFound,
        [(device, by)] => Lookup::One((*device).clone(), *by),
        many => Lookup::Ambiguous(many.len()),
    }
}

// ---------------------------------------------------------------------------
// The network
// ---------------------------------------------------------------------------

/// The check of the one match.
#[derive(Debug, Clone)]
pub struct Check {
    pub ip: Ipv4Addr,
    /// The camera's main stream at the new address.
    pub stream_url: String,
    /// Its ONVIF device service at the new address, if known.
    pub device_url: Option<String>,
    pub credentials: Option<Credentials>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// The device accepted the camera's login (or, without one, answered);
    /// with the serial number it gave when asked.
    Accepted { serial: Option<String> },
    /// The device refused the login: it is not sent there again.
    Refused,
    /// No clear answer: nothing is suggested.
    Inconclusive,
}

/// What a search needs from the network; tests stand in for it.
#[async_trait]
pub trait Lan: Send + Sync {
    /// The devices on this computer's network, with what they tell without a
    /// password. Never sends a password.
    async fn sweep(&self) -> Vec<Device>;
    /// Check the one match, sending the password at most once.
    async fn verify(&self, check: &Check) -> Verification;
}

/// The real network: WS-Discovery, SADP, ONVIF without a password and the
/// neighbour table for [`Lan::sweep`]; one RTSP or ONVIF request with the
/// password for [`Lan::verify`].
pub struct RealLan;

/// One datagram from `socket` (none: never ready).
async fn receive(
    socket: Option<&tokio::net::UdpSocket>,
    buf: &mut [u8],
) -> Option<(usize, Ipv4Addr)> {
    let Some(socket) = socket else {
        return std::future::pending().await;
    };
    match socket.recv_from(buf).await {
        Ok((len, SocketAddr::V4(from))) => Some((len, *from.ip())),
        Ok(_) => None,
        Err(_) => {
            // Windows reports an ICMP "port unreachable" as a receive error.
            tokio::time::sleep(Duration::from_millis(5)).await;
            None
        }
    }
}

fn device_service(ip: Ipv4Addr, port: u16) -> String {
    if port == 80 {
        format!("http://{ip}/onvif/device_service")
    } else {
        format!("http://{ip}:{port}/onvif/device_service")
    }
}

/// Multicast one WS-Discovery probe (for video devices and for any ONVIF
/// device) and one SADP inquiry on `iface`, and listen for [`LISTEN`].
async fn listen(iface: Ipv4Addr) -> (Vec<(Ipv4Addr, onvif::ProbeMatch)>, Vec<Device>) {
    use crate::discovery::sadp;
    let ids = vec![
        sadp::new_uuid().to_lowercase(),
        sadp::new_uuid().to_lowercase(),
    ];
    let ws = crate::discovery::probe_socket(Some(iface)).ok();
    let inquiry_socket = crate::discovery::probe_socket(Some(iface)).ok();
    // SADP devices may answer to the group instead of the sender.
    let group = sadp::listener(iface, sadp::SADP_PORT).ok();
    let inquiry = sadp::inquiry(&sadp::new_uuid());
    if let Some(socket) = &ws {
        for (id, video) in ids.iter().zip([true, false]) {
            let _ = socket
                .send_to(
                    onvif::probe_message(id, video).as_bytes(),
                    (onvif::WS_DISCOVERY_GROUP, onvif::WS_DISCOVERY_PORT),
                )
                .await;
        }
    }
    if let Some(socket) = &inquiry_socket {
        let _ = socket
            .send_to(inquiry.as_bytes(), (sadp::SADP_GROUP, sadp::SADP_PORT))
            .await;
    }
    let mut probes: Vec<(Ipv4Addr, onvif::ProbeMatch)> = Vec::new();
    let mut sadp_devices: Vec<Device> = Vec::new();
    let mut ws_buf = vec![0u8; 65_536];
    let mut sadp_buf = vec![0u8; 16 * 1024];
    let mut group_buf = vec![0u8; 16 * 1024];
    let deadline = tokio::time::Instant::now() + LISTEN;
    let sadp_device = |bytes: &[u8], from: Ipv4Addr| {
        let found = sadp::parse_reply(bytes)?;
        let ip = found.address.unwrap_or(from);
        Some(Device {
            ip,
            serial: found.serial,
            mac: found.mac,
            device_url: found.http_port.map(|port| device_service(ip, port)),
        })
    };
    while probes.len() + sadp_devices.len() < MAX_DEVICES {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => break,
            heard = receive(ws.as_ref(), &mut ws_buf) => {
                if let Some((len, from)) = heard {
                    let bytes = ws_buf.get(..len).unwrap_or_default();
                    if let Some(found) = onvif::parse_probe_match(bytes, from, &ids) {
                        probes.push((from, found));
                    }
                }
            }
            heard = receive(inquiry_socket.as_ref(), &mut sadp_buf) => {
                if let Some(device) = heard.and_then(|(len, from)| sadp_device(sadp_buf.get(..len).unwrap_or_default(), from)) {
                    sadp_devices.push(device);
                }
            }
            heard = receive(group.as_ref(), &mut group_buf) => {
                if let Some(device) = heard.and_then(|(len, from)| sadp_device(group_buf.get(..len).unwrap_or_default(), from)) {
                    sadp_devices.push(device);
                }
            }
        }
    }
    (probes, sadp_devices)
}

/// Ask the devices that answered WS-Discovery who they are, without a
/// password: a few at a time, within [`ASK_LIMIT`].
async fn ask_devices(probes: Vec<(Ipv4Addr, onvif::ProbeMatch)>) -> Vec<Device> {
    let semaphore = Arc::new(tokio::sync::Semaphore::new(ASK_AT_ONCE));
    let mut asking = tokio::task::JoinSet::new();
    let mut seen = HashSet::new();
    for (ip, probe) in probes {
        if seen.len() >= MAX_ASKED || !seen.insert(ip) {
            continue;
        }
        let Some(url) = probe.device_urls.first().cloned() else {
            continue;
        };
        let semaphore = Arc::clone(&semaphore);
        asking.spawn(async move {
            let _permit = semaphore.acquire().await.ok()?;
            let hardware =
                tokio::time::timeout(ASK_ONE, crate::camera_identity::ask_onvif(&url, None))
                    .await
                    .ok()
                    .flatten()
                    .map(|(hardware, _)| hardware);
            Some(Device {
                ip,
                serial: hardware.as_ref().and_then(|h| h.serial.clone()),
                mac: hardware.and_then(|h| h.mac),
                device_url: Some(url),
            })
        });
    }
    let deadline = tokio::time::Instant::now() + ASK_LIMIT;
    let mut devices = Vec::new();
    while let Ok(Some(joined)) = tokio::time::timeout_at(deadline, asking.join_next()).await {
        if let Ok(Some(device)) = joined {
            devices.push(device);
        }
    }
    asking.abort_all();
    devices
}

/// `(port, path and query)` of a plain `rtsp://` URL (what one `DESCRIBE`
/// can check); None for anything else.
fn plain_rtsp(url: &str) -> Option<(u16, String)> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("rtsp") {
        return None;
    }
    let path_at = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = rest.get(..path_at)?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let port = match host_port.rsplit_once(':') {
        Some((_, port)) => port.parse().ok()?,
        None => 554,
    };
    let tail = rest.get(path_at..).unwrap_or_default();
    let path = if tail.starts_with('/') {
        tail.to_owned()
    } else {
        format!("/{tail}")
    };
    Some((port, path))
}

#[async_trait]
impl Lan for RealLan {
    async fn sweep(&self) -> Vec<Device> {
        let primary = crate::discovery::net::interfaces()
            .into_iter()
            .find(|iface| iface.primary)
            .and_then(|iface| iface.address.parse::<Ipv4Addr>().ok());
        let (probes, sadp_devices) = match primary {
            Some(iface) => listen(iface).await,
            None => (Vec::new(), Vec::new()),
        };
        let asked = ask_devices(probes).await;
        // Read last: talking to the devices above filled the table in.
        let neighbours = crate::camera_identity::neighbours()
            .into_iter()
            .map(|(ip, mac)| Device {
                mac: Some(mac),
                ..Device::new(ip)
            });
        merge_by_address(sadp_devices.into_iter().chain(asked).chain(neighbours))
    }

    async fn verify(&self, check: &Check) -> Verification {
        use crate::discovery::detect::budget::{AuthBudget, Service};
        use crate::discovery::detect::rtsp_client::{self, Describe, PortCheck, SignIn, Timeouts};
        let timeouts = Timeouts {
            connect: Duration::from_secs(2),
            reply: Duration::from_secs(4),
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        let rtsp = plain_rtsp(&check.stream_url);
        let Some(credentials) = check
            .credentials
            .as_ref()
            .filter(|credentials| !credentials.username.is_empty())
        else {
            // Nothing to sign in with: the device answering is the check.
            if let Some((port, _)) = rtsp {
                if matches!(
                    rtsp_client::options(check.ip, port, &timeouts, &cancel).await,
                    PortCheck::Rtsp { .. } | PortCheck::Open
                ) {
                    return Verification::Accepted { serial: None };
                }
            }
            if let Some(url) = &check.device_url {
                if let Some((hardware, _)) = crate::camera_identity::ask_onvif(url, None).await {
                    return Verification::Accepted {
                        serial: hardware.serial,
                    };
                }
            }
            return Verification::Inconclusive;
        };
        // One request carrying the password, over both services together.
        let budget = Arc::new(AuthBudget::new(1, None));
        if let Some((port, path)) = rtsp {
            let reply = rtsp_client::describe(
                check.ip,
                port,
                &path,
                SignIn {
                    credentials: Some(credentials),
                    allow_password_text: false,
                    budget: Some(budget.as_ref()),
                },
                &timeouts,
                &cancel,
            )
            .await;
            match reply.outcome {
                Describe::Ok { .. } => return Verification::Accepted { serial: None },
                // The path is not there, but the password was taken.
                Describe::NotFound if reply.sent_credentials => {
                    return Verification::Accepted { serial: None }
                }
                Describe::Rejected { .. } | Describe::HeldBack => return Verification::Refused,
                _ if reply.sent_credentials => return Verification::Inconclusive,
                _ => {}
            }
        }
        let Some(url) = &check.device_url else {
            return Verification::Inconclusive;
        };
        let Ok(client) = SoapClient::new() else {
            return Verification::Inconclusive;
        };
        let mut client = client.with_budget(Arc::clone(&budget), 1);
        client.sync_clock(url).await;
        match client
            .call(url, "<tds:GetDeviceInformation/>", Some(credentials))
            .await
        {
            Ok(reply) if budget.is_accepted(Service::Onvif) => Verification::Accepted {
                serial: crate::camera_identity::parse_device_identity(&reply).serial,
            },
            Err(OnvifError::Unauthorized) if budget.tally().onvif_refused > 0 => {
                Verification::Refused
            }
            // Answered without the password (which was then never checked),
            // or no clear answer.
            _ => Verification::Inconclusive,
        }
    }
}

// ---------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------

/// Why a search runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Automatic,
    /// An administrator asked (`camera.relocate.find`).
    ByHand,
}

/// What to do about one camera after a search.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Nothing,
    Suggest(MoveSuggestion),
    Apply(Ipv4Addr),
}

#[derive(Default)]
struct Inner {
    /// One per camera at most.
    pending: Vec<MoveSuggestion>,
    /// `(camera, new address)` an administrator dismissed.
    dismissed: HashSet<(CameraId, String)>,
    /// Since when each camera has been unreachable.
    offline_since: HashMap<CameraId, Instant>,
    /// When each camera was last searched for.
    searched_at: HashMap<CameraId, Instant>,
    /// When the last automatic search ran.
    last_sweep: Option<Instant>,
    /// `(camera, address)` that refused the camera's login, with a keyed hash
    /// of that login (never the password) and when.
    refused: HashMap<(CameraId, Ipv4Addr), (u64, Instant)>,
    moved: VecDeque<AppliedMove>,
    revision: u64,
}

/// Find my camera again for one recorder: what was found and the search.
pub struct CameraRecovery {
    lan: Arc<dyn Lan>,
    inner: Mutex<Inner>,
    /// One search at a time.
    sweeping: tokio::sync::Mutex<()>,
    /// Random keys for this process: the login hashes mean nothing elsewhere.
    keys: RandomState,
}

impl Default for CameraRecovery {
    fn default() -> Self {
        Self::with_lan(Arc::new(RealLan))
    }
}

/// A camera a search can be for: a network camera with an IPv4 address.
fn old_ip(camera: &CameraConfig) -> Option<Ipv4Addr> {
    url_ipv4(&camera.url)
}

impl CameraRecovery {
    pub fn with_lan(lan: Arc<dyn Lan>) -> Self {
        Self {
            lan,
            inner: Mutex::new(Inner::default()),
            sweeping: tokio::sync::Mutex::new(()),
            keys: RandomState::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn login_key(&self, credentials: &Credentials) -> u64 {
        let mut hasher = self.keys.build_hasher();
        credentials.username.hash(&mut hasher);
        credentials.password.hash(&mut hasher);
        hasher.finish()
    }

    /// `camera.relocate.list`.
    pub fn list(&self) -> MoveList {
        let inner = self.lock();
        MoveList {
            pending: inner.pending.clone(),
            moved: inner.moved.iter().cloned().collect(),
            revision: inner.revision,
        }
    }

    /// Never suggest `new_ip` for the camera again (a search by hand may).
    pub fn dismiss(&self, camera_id: &str, new_ip: Ipv4Addr) {
        let mut inner = self.lock();
        inner
            .pending
            .retain(|s| !(s.camera_id == camera_id && s.new_ip == new_ip.to_string()));
        inner
            .dismissed
            .insert((camera_id.to_owned(), new_ip.to_string()));
        tracing::info!(cam_id = %camera_id, new_ip = %new_ip, "Camera address suggestion dismissed");
    }

    /// Take a waiting suggestion: the camera's addresses move to `new_ip`.
    pub async fn apply(
        &self,
        state: &Arc<RwLock<AppState>>,
        viewers: Option<&ViewerManager>,
        camera_id: &str,
        new_ip: Ipv4Addr,
    ) -> Result<AppliedMove, String> {
        let suggestion = self
            .lock()
            .pending
            .iter()
            .find(|s| s.camera_id == camera_id && s.new_ip == new_ip.to_string())
            .cloned()
            .ok_or_else(|| {
                "That address change is no longer suggested. Search for the camera again."
                    .to_owned()
            })?;
        let old: Ipv4Addr = suggestion
            .old_ip
            .parse()
            .map_err(|_| "The suggestion is not valid.".to_owned())?;
        let applied = self
            .move_camera(state, viewers, camera_id, old, new_ip, false)
            .await;
        if applied.is_err() {
            // The camera changed since: the suggestion means nothing now.
            self.lock().pending.retain(|s| s.camera_id != camera_id);
        }
        applied
    }

    /// Search for one unreachable camera now (`camera.relocate.find`).
    pub async fn find(
        &self,
        state: &Arc<RwLock<AppState>>,
        viewers: Option<&ViewerManager>,
        camera_id: &str,
    ) -> Result<FindResult, String> {
        let (camera, excluded) = {
            let st = state.read().await;
            let camera = st
                .config
                .cameras
                .iter()
                .find(|c| c.id == camera_id)
                .cloned()
                .ok_or_else(|| "Camera not found".to_owned())?;
            if old_ip(&camera).is_none() {
                return Err(
                    "Only network cameras configured by IP address can be searched for.".to_owned(),
                );
            }
            let states = st.supervisor_states();
            if states.get(camera_id).is_some_and(|s| is_online(s)) {
                return Err(format!(
                    "Camera '{}' is online at its saved address.",
                    camera.name
                ));
            }
            (camera, excluded_addresses(&st.config.cameras, &states))
        };
        let _searching = tokio::time::timeout(FIND_WAIT, self.sweeping.lock())
            .await
            .map_err(|_| "Another search is running. Try again in a moment.".to_owned())?;
        self.lock()
            .searched_at
            .insert(camera.id.clone(), Instant::now());
        let devices = match camera.hardware.as_ref().and_then(Identity::of) {
            // Nothing to search with: no traffic.
            None => Vec::new(),
            Some(_) => tokio::time::timeout(SWEEP_LIMIT, self.lan.sweep())
                .await
                .unwrap_or_default(),
        };
        let (result, action) = self
            .decide(&camera, &devices, &excluded, Trigger::ByHand)
            .await;
        Ok(self.act(state, viewers, &camera, result, action).await)
    }

    /// One look at the cameras: note which are unreachable, and search for
    /// those due (see the module).
    async fn tick(
        &self,
        state: &Arc<RwLock<AppState>>,
        viewers: Option<&ViewerManager>,
        now: Instant,
    ) {
        let (due, excluded) = {
            let st = state.read().await;
            let states = st.supervisor_states();
            let mut inner = self.lock();
            let configured: HashSet<&str> =
                st.config.cameras.iter().map(|c| c.id.as_str()).collect();
            inner
                .offline_since
                .retain(|id, _| configured.contains(id.as_str()));
            inner
                .searched_at
                .retain(|id, _| configured.contains(id.as_str()));
            inner
                .pending
                .retain(|s| configured.contains(s.camera_id.as_str()));
            let mut due = Vec::new();
            for camera in &st.config.cameras {
                let Some(state) = states.get(&camera.id) else {
                    continue;
                };
                if is_online(state) {
                    // Back at its saved address: nothing to suggest.
                    inner.offline_since.remove(&camera.id);
                    inner.pending.retain(|s| s.camera_id != camera.id);
                    continue;
                }
                if !is_unreachable(state) {
                    // Connecting between attempts: still as it was.
                    continue;
                }
                let since = *inner.offline_since.entry(camera.id.clone()).or_insert(now);
                let searched_lately = inner
                    .searched_at
                    .get(&camera.id)
                    .is_some_and(|at| now.duration_since(*at) < CAMERA_COOLDOWN);
                let suggested = inner.pending.iter().any(|s| s.camera_id == camera.id);
                let identified = camera.hardware.as_ref().and_then(Identity::of).is_some();
                if now.duration_since(since) >= OFFLINE_GRACE
                    && !searched_lately
                    && !suggested
                    && identified
                    && old_ip(camera).is_some()
                {
                    due.push(camera.clone());
                }
            }
            let cooling = inner
                .last_sweep
                .is_some_and(|at| now.duration_since(at) < SWEEP_COOLDOWN);
            if due.is_empty() || cooling {
                return;
            }
            (due, excluded_addresses(&st.config.cameras, &states))
        };
        // A search by hand is running: this one waits for the next look.
        let Ok(_searching) = self.sweeping.try_lock() else {
            return;
        };
        {
            let mut inner = self.lock();
            inner.last_sweep = Some(now);
            for camera in &due {
                inner.searched_at.insert(camera.id.clone(), now);
            }
        }
        tracing::debug!(
            cameras = due.len(),
            "Looking for offline cameras on the network"
        );
        let devices = tokio::time::timeout(SWEEP_LIMIT, self.lan.sweep())
            .await
            .unwrap_or_default();
        for camera in &due {
            let (result, action) = self
                .decide(camera, &devices, &excluded, Trigger::Automatic)
                .await;
            let result = self.act(state, viewers, camera, result, action).await;
            tracing::debug!(cam_id = %camera.id, status = ?result.status, "Offline camera looked for");
        }
    }

    /// What a search's `devices` mean for `camera`.
    async fn decide(
        &self,
        camera: &CameraConfig,
        devices: &[Device],
        excluded: &HashSet<Ipv4Addr>,
        trigger: Trigger,
    ) -> (FindResult, Action) {
        let name = &camera.name;
        let report = |status: FindStatus, message: String| FindResult {
            status,
            camera_id: camera.id.clone(),
            message,
            new_ip: None,
            matched_by: None,
        };
        let Some(identity) = camera.hardware.as_ref().and_then(Identity::of) else {
            return (
                report(
                    FindStatus::NoIdentity,
                    format!(
                        "Nothing identifies camera '{name}' yet: its MAC address or serial number \
                         is learned while it streams. Check its address in the camera settings."
                    ),
                ),
                Action::Nothing,
            );
        };
        let Some(old) = old_ip(camera) else {
            return (
                report(
                    FindStatus::NotFound,
                    format!("Camera '{name}' has no IP address to search from."),
                ),
                Action::Nothing,
            );
        };
        let mut excluded = excluded.clone();
        excluded.insert(old);
        let (device, by) = match find_unique(&identity, devices, &excluded) {
            Lookup::NotFound => {
                return (
                    report(
                        FindStatus::NotFound,
                        format!("Camera '{name}' was not found on the network."),
                    ),
                    Action::Nothing,
                )
            }
            Lookup::Ambiguous(count) => {
                return (
                    report(
                        FindStatus::Ambiguous,
                        format!(
                            "{count} devices on the network match camera '{name}'; \
                             its address was not changed."
                        ),
                    ),
                    Action::Nothing,
                )
            }
            Lookup::One(device, by) => (device, by),
        };
        let new_ip = device.ip.to_string();
        let found = |status: FindStatus, message: String| FindResult {
            new_ip: Some(new_ip.clone()),
            matched_by: Some(by),
            ..report(status, message)
        };
        {
            let inner = self.lock();
            let key = (camera.id.clone(), new_ip.clone());
            if trigger == Trigger::Automatic && inner.dismissed.contains(&key) {
                return (
                    found(
                        FindStatus::Found,
                        format!("Camera '{name}' is at {new_ip}; that change was dismissed."),
                    ),
                    Action::Nothing,
                );
            }
            if let Some(waiting) = inner
                .pending
                .iter()
                .find(|s| s.camera_id == camera.id && s.new_ip == new_ip)
            {
                // Already checked and suggested: not checked again.
                return (found(FindStatus::Found, waiting.prompt()), Action::Nothing);
            }
        }
        let credentials = crate::onvif_events::credentials(camera)
            .filter(|credentials| !credentials.username.is_empty());
        let key = credentials.as_ref().map(|c| self.login_key(c));
        let refused = || {
            found(
                FindStatus::AuthRefused,
                format!(
                    "A device at {new_ip} matches camera '{name}' but refused its saved username \
                     and password; it was not asked again. Check the camera's login."
                ),
            )
        };
        if let Some(key) = key {
            let inner = self.lock();
            if let Some((refused_key, at)) = inner.refused.get(&(camera.id.clone(), device.ip)) {
                let remembered = trigger == Trigger::Automatic || at.elapsed() < REFUSED_FOR;
                if *refused_key == key && remembered {
                    return (refused(), Action::Nothing);
                }
            }
        }
        let Ok(moved) = camera.moved_to(device.ip) else {
            return (
                report(
                    FindStatus::NotFound,
                    format!("Camera '{name}' cannot be moved to {new_ip}."),
                ),
                Action::Nothing,
            );
        };
        let check = Check {
            ip: device.ip,
            stream_url: moved.url.clone(),
            device_url: device
                .device_url
                .clone()
                .or_else(|| moved.onvif.as_ref().map(|o| o.device_url.clone())),
            credentials,
        };
        let verification = tokio::time::timeout(VERIFY_LIMIT, self.lan.verify(&check))
            .await
            .unwrap_or(Verification::Inconclusive);
        match verification {
            Verification::Refused => {
                if let Some(key) = key {
                    self.lock()
                        .refused
                        .insert((camera.id.clone(), device.ip), (key, Instant::now()));
                }
                tracing::warn!(cam_id = %camera.id, address = %device.ip, "A device matching an offline camera refused its login; not asking again");
                (refused(), Action::Nothing)
            }
            Verification::Inconclusive => (
                found(
                    FindStatus::Unverified,
                    format!(
                        "A device at {new_ip} matches camera '{name}' by {}, but it did not \
                         answer the check. Nothing was changed.",
                        by.describe()
                    ),
                ),
                Action::Nothing,
            ),
            Verification::Accepted { serial }
                if matches!(
                    (&identity.serial, serial.as_deref().and_then(normalize_serial)),
                    (Some(ours), Some(theirs)) if *ours != theirs
                ) =>
            {
                (
                    found(
                        FindStatus::Unverified,
                        format!(
                            "The device at {new_ip} gave another serial number than camera \
                             '{name}'. Nothing was changed."
                        ),
                    ),
                    Action::Nothing,
                )
            }
            Verification::Accepted { .. } if camera.auto_follow_ip => (
                found(
                    FindStatus::Updated,
                    format!("Camera '{name}' moved to {new_ip} (updated automatically)."),
                ),
                Action::Apply(device.ip),
            ),
            Verification::Accepted { .. } => {
                let suggestion = MoveSuggestion {
                    camera_id: camera.id.clone(),
                    camera_name: name.clone(),
                    old_ip: old.to_string(),
                    new_ip: new_ip.clone(),
                    matched_by: by,
                    detected_at: crate::events::now_ms(),
                };
                (
                    found(FindStatus::Found, suggestion.prompt()),
                    Action::Suggest(suggestion),
                )
            }
        }
    }

    /// Carry out a decision; the result as it turned out.
    async fn act(
        &self,
        state: &Arc<RwLock<AppState>>,
        viewers: Option<&ViewerManager>,
        camera: &CameraConfig,
        result: FindResult,
        action: Action,
    ) -> FindResult {
        match action {
            Action::Nothing => result,
            Action::Suggest(suggestion) => {
                {
                    let mut inner = self.lock();
                    inner
                        .dismissed
                        .remove(&(suggestion.camera_id.clone(), suggestion.new_ip.clone()));
                    inner
                        .pending
                        .retain(|s| s.camera_id != suggestion.camera_id);
                    inner.pending.push(suggestion.clone());
                }
                tracing::info!(
                    cam_id = %suggestion.camera_id,
                    old_ip = %suggestion.old_ip,
                    new_ip = %suggestion.new_ip,
                    matched_by = ?suggestion.matched_by,
                    "Offline camera found at another address; waiting for confirmation"
                );
                let hub = Arc::clone(&state.read().await.events);
                hub.instant(
                    NewEvent::new(
                        Some(suggestion.camera_id.clone()),
                        EventKind::CameraMoved,
                        EventSource::System,
                    )
                    .detail(format!(
                        "Camera '{}' found at {} (saved address {}); waiting for confirmation",
                        suggestion.camera_name, suggestion.new_ip, suggestion.old_ip
                    )),
                    crate::events::now_ms(),
                );
                result
            }
            Action::Apply(new_ip) => {
                let Some(old) = old_ip(camera) else {
                    return result;
                };
                match self
                    .move_camera(state, viewers, &camera.id, old, new_ip, true)
                    .await
                {
                    Ok(_) => result,
                    Err(message) => FindResult {
                        status: FindStatus::Unverified,
                        message,
                        ..result
                    },
                }
            }
        }
    }

    /// Move the camera from `old` to `new`: saved first (a failed save
    /// changes nothing), then only this camera restarts.
    async fn move_camera(
        &self,
        state: &Arc<RwLock<AppState>>,
        viewers: Option<&ViewerManager>,
        camera_id: &str,
        old: Ipv4Addr,
        new: Ipv4Addr,
        automatic: bool,
    ) -> Result<AppliedMove, String> {
        let (applied, hub) = {
            let mut st = state.write().await;
            let index = st
                .config
                .cameras
                .iter()
                .position(|c| c.id == camera_id)
                .ok_or_else(|| "Camera not found".to_owned())?;
            let current = st
                .config
                .cameras
                .get(index)
                .cloned()
                .ok_or_else(|| "Camera not found".to_owned())?;
            if old_ip(&current) != Some(old) {
                return Err(format!(
                    "Camera '{}' no longer uses {old}. Search for it again.",
                    current.name
                ));
            }
            let moved = current.moved_to(new).map_err(|e| e.to_string())?;
            let mut next = st.config.clone();
            if let Some(slot) = next.cameras.get_mut(index) {
                *slot = moved.clone();
            }
            next.save(&st.config_path)
                .map_err(|e| format!("The camera's new address could not be saved: {e}"))?;
            st.config = next;
            crate::camera_tls::sync(&moved);
            st.stop_supervisor(&moved.id);
            st.clear_live_stream(&moved.id);
            st.spawn_supervisor(&moved);
            // Camera events follow the camera to its new address.
            st.onvif_events.kick();
            let applied = AppliedMove {
                camera_id: moved.id.clone(),
                camera_name: moved.name.clone(),
                old_ip: old.to_string(),
                new_ip: new.to_string(),
                automatic,
                at: crate::events::now_ms(),
            };
            (applied, Arc::clone(&st.events))
        };
        if let Some(viewers) = viewers {
            // A desktop showing it attaches again, to the new address.
            viewers.detach_camera(camera_id);
        }
        {
            let mut inner = self.lock();
            inner.pending.retain(|s| s.camera_id != camera_id);
            inner.dismissed.retain(|(id, _)| id != camera_id);
            inner.offline_since.remove(camera_id);
            inner.refused.retain(|(id, _), _| id != camera_id);
            inner.moved.push_back(applied.clone());
            while inner.moved.len() > MAX_MOVED {
                inner.moved.pop_front();
            }
            inner.revision = inner.revision.wrapping_add(1);
        }
        tracing::info!(
            cam_id = %applied.camera_id,
            old_ip = %applied.old_ip,
            new_ip = %applied.new_ip,
            automatic,
            "Camera moved to its new address"
        );
        hub.instant(
            NewEvent::new(
                Some(applied.camera_id.clone()),
                EventKind::CameraMoved,
                EventSource::System,
            )
            .detail(applied.describe()),
            applied.at,
        );
        Ok(applied)
    }
}

/// Addresses no search may suggest: those of other configured cameras that
/// are streaming.
fn excluded_addresses(
    cameras: &[CameraConfig],
    states: &HashMap<CameraId, String>,
) -> HashSet<Ipv4Addr> {
    cameras
        .iter()
        .filter(|camera| states.get(&camera.id).is_some_and(|s| is_online(s)))
        .flat_map(|camera| {
            std::iter::once(camera.url.as_str())
                .chain(camera.sub_url.as_deref())
                .chain(camera.streams.iter().map(|s| s.url.as_str()))
                .filter_map(url_ipv4)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Look for unreachable cameras until shutdown (see the module). Errors end a
/// search quietly; the next look tries again when due.
pub async fn run(
    state: Arc<RwLock<AppState>>,
    viewers: Option<Arc<ViewerManager>>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    let recovery = Arc::clone(&state.read().await.relocation);
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.recv() => return,
            _ = tick.tick() => {}
        }
        tokio::select! {
            _ = shutdown.recv() => return,
            () = recovery.tick(&state, viewers.as_deref(), Instant::now()) => {}
        }
    }
}

#[cfg(test)]
mod tests;
