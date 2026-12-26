//! Giving a camera on the wrong subnet an address on the recorder's network
//! ("Fix IP / Set DHCP"), over its maker's own discovery protocol, the way
//! the maker's tool does it: Hikvision SADP `update` (fixed address or DHCP)
//! and the Xiongmai message 1532 (fixed address), both addressed to the
//! camera by its MAC address over multicast or broadcast, so they reach it
//! whatever its current address.
//!
//! Safeguards:
//! * Never automatic: the RPC handler serves it only to a local desktop
//!   administrator (never the web portal, an assistant or another computer),
//!   and the request must echo the MAC address the operator confirmed.
//! * Dahua-family cameras are found but not changed (not verified on enough
//!   hardware yet); cameras not activated or initialised are refused.
//! * Every copy of the password sent counts against the camera's sign-in
//!   budget shared with camera checks ([`super::detect::budget`]), and
//!   copies a camera did not accept are capped per camera whatever the
//!   password. One copy is sent at a time: the next only without an answer.
//! * An address is proposed, and later given, only when nothing on the
//!   network answers for it ([`AddressProbe`]): not only cameras count.
//! * One change at a time, in a background job with a bounded wait, that
//!   can be cancelled; its sockets close when it ends. Nothing here touches
//!   live viewing, recording or the UI.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nw_core::camera::CameraConfig;
use nw_core::camera_discovery::{IpFixMode, IpFixPlan, IpFixState, IpFixStatus, ScanStatus};
use tokio_util::sync::CancellationToken;

use super::detect::budget::{self, AuthBudget, Service, Tally, REMEMBER_FOR};
use super::net::Ipv4Net;
use super::onvif::Credentials;
use super::sadp::{self, SadpDevice};
use super::xiongmai::{self, XmDevice};
use super::{
    link, link_details, lock, opaque_id, prune, Candidate, DiscoveryError, DiscoveryService, Inner,
    Ports, Recorder, Result, CACHE_TTL,
};

/// How long a change waits for the camera's answer.
pub(crate) const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// Finished changes kept for their status.
const MAX_FINISHED: usize = 8;
/// Copies of a change (any password) a camera did not accept within
/// [`REMEMBER_FOR`] before NeuroWatch stops asking it.
const MAX_UNACCEPTED_PER_CAMERA: u32 = 3;
/// Addresses asked for at once when looking for an unused one, and rounds.
const PROBE_BATCH: usize = 16;
const PROBE_ROUNDS: usize = 4;
/// How long devices have to answer for their addresses (ARP: milliseconds
/// on a local network).
const PROBE_WAIT: Duration = Duration::from_millis(800);
/// Addresses tried when looking for a free one.
const MAX_PROPOSAL_TRIES: u32 = 4096;

/// Why the RPC handler refuses an address change from anywhere but the
/// recorder's own desktop.
pub const LOCAL_ONLY: &str = "A camera's address can only be changed in the NeuroWatch desktop app on this recorder, by an administrator.";
/// Why a Dahua-family camera's address is not changed.
pub const DAHUA_DISCOVERY_ONLY: &str = "NeuroWatch finds Dahua, Amcrest, Lorex and Imou cameras on another subnet, but cannot change their address yet (one-click changes for them are not enabled until tested on more cameras). Give it an address on this network with the maker's configuration tool or its web page, then search again.";
const NOT_ACTIVATED: &str = "This camera is not activated yet. Activate it first (set its admin password with Hikvision SADP), then NeuroWatch can give it an address on this network.";
const NOT_INITIALISED: &str = "This camera is not initialised yet (its admin password was never set). Initialise it first with the maker's configuration tool.";
const OTHER_MAKERS: &str = "NeuroWatch can change the address of Hikvision / Annke / EZVIZ and Xiongmai / XMeye / iCSee cameras it found on the wrong subnet. Give this one an address on this network with its maker's tool or web page, then search again.";

/// The camera families whose address NeuroWatch changes.
#[derive(Debug, Clone)]
enum Target {
    Hikvision(SadpDevice),
    Xiongmai(XmDevice),
}

impl Target {
    fn family(&self) -> &'static str {
        match self {
            Target::Hikvision(_) => "Hikvision / Annke / EZVIZ",
            Target::Xiongmai(_) => "Xiongmai / XMeye / iCSee",
        }
    }

    /// Xiongmai's message carries no DHCP switch: a fixed address only.
    fn modes(&self) -> Vec<IpFixMode> {
        match self {
            Target::Hikvision(_) => vec![IpFixMode::Static, IpFixMode::Dhcp],
            Target::Xiongmai(_) => vec![IpFixMode::Static],
        }
    }

    fn how(&self) -> &'static str {
        match self {
            Target::Hikvision(_) => "NeuroWatch sends the change to the camera by its MAC address over Hikvision SADP (UDP 37020), with the admin password, the same way Hikvision's own tool does. Anyone on this local network could see that message.",
            Target::Xiongmai(_) => "NeuroWatch broadcasts the change to the camera by its MAC address over the Xiongmai discovery protocol (UDP 34569), with the user name and the password in the maker's hashed form, the same way the maker's own tool does.",
        }
    }
}

/// Address changes: running and finished jobs, and refusals per camera.
#[derive(Default)]
pub(crate) struct Fixes {
    jobs: HashMap<String, FixJob>,
    /// Copies sent and not accepted per MAC address, whatever the password.
    unaccepted: HashMap<String, (u32, Instant)>,
}

struct FixJob {
    status: IpFixStatus,
    cancel: CancellationToken,
    started: Instant,
}

impl FixJob {
    fn running(&self) -> bool {
        self.status.state == IpFixState::Running
    }
}

pub(crate) fn prune_fixes(fixes: &mut Fixes) {
    let now = Instant::now();
    fixes
        .unaccepted
        .retain(|_, (_, at)| now.duration_since(*at) < REMEMBER_FOR);
    fixes
        .jobs
        .retain(|_, job| job.running() || now.duration_since(job.started) < CACHE_TTL);
    let mut finished: Vec<(Instant, String)> = fixes
        .jobs
        .iter()
        .filter(|(_, job)| !job.running())
        .map(|(id, job)| (job.started, id.clone()))
        .collect();
    finished.sort();
    let excess = finished.len().saturating_sub(MAX_FINISHED);
    for (_, id) in finished.into_iter().take(excess) {
        fixes.jobs.remove(&id);
    }
}

/// What the operator confirmed.
#[derive(Clone)]
pub struct IpFixRequest {
    pub candidate_id: String,
    /// The MAC address shown in the confirmation: it must be the camera's.
    pub confirm_mac: String,
    pub mode: IpFixMode,
    pub address: Option<Ipv4Addr>,
    pub subnet_mask: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    pub credentials: Credentials,
}

/// Never shows the password (nor the user name).
impl std::fmt::Debug for IpFixRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpFixRequest")
            .field("candidate_id", &self.candidate_id)
            .field("confirm_mac", &self.confirm_mac)
            .field("mode", &self.mode)
            .field("address", &self.address)
            .field("credentials", &"<redacted>")
            .finish()
    }
}

fn refuse<T>(message: impl Into<String>) -> Result<T> {
    Err(DiscoveryError(message.into()))
}

/// The protocol, MAC address and recorder network a change of `candidate`
/// would use, or why it cannot be changed.
fn target_of(candidate: &Candidate) -> Result<(Target, String, Recorder)> {
    if !candidate.outside_network {
        return refuse("This camera is already on this recorder's network: add it instead.");
    }
    let mac = link_details(candidate).mac;
    if let Some(device) = &candidate.sadp {
        if device.activated == Some(false) {
            return refuse(NOT_ACTIVATED);
        }
        let mac = mac.ok_or_else(|| {
            DiscoveryError("The camera did not report its MAC address, so it cannot be named safely. Use Hikvision SADP or its web page.".into())
        })?;
        let recorder = recorder_of(candidate)?;
        return Ok((Target::Hikvision(device.clone()), mac, recorder));
    }
    if let Some(device) = &candidate.xiongmai {
        let mac = mac.ok_or_else(|| {
            DiscoveryError("The camera did not report its MAC address, so it cannot be named safely. Use the maker's tool or its web page.".into())
        })?;
        let recorder = recorder_of(candidate)?;
        return Ok((Target::Xiongmai(device.clone()), mac, recorder));
    }
    if let Some(device) = &candidate.dahua {
        if device.initialized == Some(false) {
            return refuse(format!("{NOT_INITIALISED} {DAHUA_DISCOVERY_ONLY}"));
        }
        return refuse(DAHUA_DISCOVERY_ONLY);
    }
    refuse(OTHER_MAKERS)
}

fn recorder_of(candidate: &Candidate) -> Result<Recorder> {
    candidate.recorder.ok_or_else(|| {
        DiscoveryError("This recorder's own address on that network is not known. Search this recorder's network, then try again.".into())
    })
}

/// The IPv4 host of a camera address (`rtsp://user@10.0.0.5:554/…`).
fn host_of(url: &str) -> Option<Ipv4Addr> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()?
        .parse::<Ipv4Addr>()
        .ok()
}

/// Addresses in use: every device searches found, every configured camera.
fn taken_addresses(inner: &Inner, cameras: &[CameraConfig]) -> HashSet<Ipv4Addr> {
    let mut taken: HashSet<Ipv4Addr> = inner.candidates.values().map(|c| c.address).collect();
    for camera in cameras {
        let urls = std::iter::once(camera.url.as_str())
            .chain(camera.sub_url.as_deref())
            .chain(camera.streams.iter().map(|s| s.url.as_str()))
            .chain(camera.onvif.as_ref().map(|o| o.device_url.as_str()));
        taken.extend(urls.filter_map(host_of));
    }
    taken
}

fn broadcast_of(net: Ipv4Net) -> Ipv4Addr {
    let mask = u32::from(link::mask_of(net.prefix));
    Ipv4Addr::from(u32::from(net.network) | !mask)
}

/// The gateway to give a camera: the recorder's, else the first address of
/// its network (when that is not the recorder itself).
fn gateway_for(recorder: &Recorder) -> Option<Ipv4Addr> {
    let net = recorder.net();
    recorder
        .gateway
        .filter(|g| net.contains(*g) && *g != recorder.address)
        .or_else(|| {
            let first = Ipv4Addr::from(u32::from(net.network).wrapping_add(1));
            (first != recorder.address).then_some(first)
        })
}

/// The next free address after the recorder's on its network (wrapping
/// round), never the recorder, the gateway, the network or broadcast
/// address, nor an address in use.
pub(crate) fn propose(recorder: &Recorder, taken: &HashSet<Ipv4Addr>) -> Option<Ipv4Addr> {
    if !(8..=30).contains(&recorder.prefix) {
        return None;
    }
    let net = recorder.net();
    let gateway = gateway_for(recorder);
    let first = u32::from(net.network) + 1;
    let last = u32::from(broadcast_of(net)) - 1;
    let count = last - first + 1;
    let start = u32::from(recorder.address).saturating_sub(first);
    (1..=count.min(MAX_PROPOSAL_TRIES))
        .map(|step| Ipv4Addr::from(first + (start + step) % count))
        .find(|a| *a != recorder.address && Some(*a) != gateway && !taken.contains(a))
}

/// Can the camera be given `address`/`mask` with `gateway` and still reach
/// the recorder?
fn check_static(
    recorder: &Recorder,
    address: Ipv4Addr,
    mask: Ipv4Addr,
    gateway: Ipv4Addr,
    taken: &HashSet<Ipv4Addr>,
) -> Result<()> {
    let Some(prefix) = link::prefix_of(mask).filter(|p| (8..=30).contains(p)) else {
        return refuse(format!(
            "{mask} is not a usable subnet mask (use e.g. 255.255.255.0)."
        ));
    };
    let net = Ipv4Net::new(address, prefix);
    if !recorder.net().contains(address) {
        return refuse(format!(
            "{address} is not on this recorder's network ({}). Choose an address on it.",
            recorder.label()
        ));
    }
    if !net.contains(recorder.address) {
        return refuse(format!(
            "With the subnet mask {mask}, the camera at {address} could not reach this recorder at {}.",
            recorder.address
        ));
    }
    if address == net.network || address == broadcast_of(net) {
        return refuse(format!(
            "{address} is the network's own address, not one a camera can have."
        ));
    }
    if address == recorder.address {
        return refuse(format!(
            "{address} is this recorder's own address. Choose another address."
        ));
    }
    if !net.contains(gateway) || gateway == address {
        return refuse(format!(
            "The gateway {gateway} must be another address on the camera's network."
        ));
    }
    if taken.contains(&address) {
        return refuse(format!(
            "Another device or camera already uses {address}. Choose another address."
        ));
    }
    Ok(())
}

/// Which addresses devices on the local network already use. A search only
/// finds cameras; a computer, printer or phone holds an address too.
#[derive(Debug, Clone, Default)]
pub(crate) enum AddressProbe {
    /// Send each address one empty datagram, so this computer asks the link
    /// who has it (ARP), and read who answered. Firewalled devices answer too.
    #[default]
    Network,
    /// Tests: these are in use; nothing is sent.
    #[cfg(test)]
    Fixed(HashSet<Ipv4Addr>),
}

impl AddressProbe {
    /// Those of `addresses` a device other than the camera `own_mac` has.
    async fn used(
        &self,
        iface: Option<Ipv4Addr>,
        addresses: &[Ipv4Addr],
        own_mac: &str,
    ) -> HashSet<Ipv4Addr> {
        match self {
            #[cfg(test)]
            Self::Fixed(used) => addresses
                .iter()
                .copied()
                .filter(|address| used.contains(address))
                .collect(),
            Self::Network => {
                /// The discard port: nothing answers it, nothing is changed.
                const DISCARD: u16 = 9;
                if let Ok(socket) = link::sender(iface) {
                    for address in addresses {
                        // An error is an address nobody answers for.
                        let _ = socket.send_to(&[], (*address, DISCARD)).await;
                    }
                }
                tokio::time::sleep(PROBE_WAIT).await;
                addresses
                    .iter()
                    .copied()
                    .filter(|address| {
                        crate::camera_identity::neighbour_mac(*address)
                            .is_some_and(|mac| mac != own_mac)
                    })
                    .collect()
            }
        }
    }
}

/// How a change ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Accepted,
    Refused,
    Locked,
    Failed(String),
    NoAnswer,
    /// The password was not sent again: the budget was spent.
    HeldBack,
    Cancelled,
    NotSent(String),
    /// Another device answers for the new address: nothing was sent.
    AddressInUse(Ipv4Addr),
}

impl DiscoveryService {
    /// What a change of a wrong-subnet camera would set: the next free
    /// address on the recorder's network, its mask and gateway. Refused for
    /// a camera that cannot be changed, with the reason.
    pub async fn ip_fix_plan(
        &self,
        candidate_id: &str,
        cameras: &[CameraConfig],
    ) -> Result<IpFixPlan> {
        let candidate = self.candidate(candidate_id)?;
        let (target, mac, recorder) = target_of(&candidate)?;
        let taken = taken_addresses(&self.lock(), cameras);
        let proposed = self
            .unused_address(&recorder, taken, candidate.link_iface, &mac)
            .await
            .ok_or_else(|| {
                DiscoveryError(format!(
                    "No free address was found on this recorder's network ({}).",
                    recorder.label()
                ))
            })?;
        let gateway = gateway_for(&recorder).unwrap_or(Ipv4Addr::UNSPECIFIED);
        Ok(IpFixPlan {
            candidate_id: candidate.id.clone(),
            family: target.family().to_owned(),
            model: candidate.info.model.clone(),
            mac,
            current_address: candidate.address.to_string(),
            recorder_network: recorder.label(),
            proposed_address: proposed.to_string(),
            subnet_mask: link::mask_of(recorder.prefix).to_string(),
            gateway: gateway.to_string(),
            modes: target.modes(),
            max_attempts: self.detect.max_auth_failures,
            how: target.how().to_owned(),
        })
    }

    /// The next free address nothing on the network answers for.
    async fn unused_address(
        &self,
        recorder: &Recorder,
        mut taken: HashSet<Ipv4Addr>,
        iface: Option<Ipv4Addr>,
        own_mac: &str,
    ) -> Option<Ipv4Addr> {
        for _ in 0..PROBE_ROUNDS {
            let mut batch = Vec::new();
            while batch.len() < PROBE_BATCH {
                let Some(next) = propose(recorder, &taken) else {
                    break;
                };
                taken.insert(next);
                batch.push(next);
            }
            if batch.is_empty() {
                return None;
            }
            let used = self.address_probe.used(iface, &batch, own_mac).await;
            if let Some(free) = batch.into_iter().find(|address| !used.contains(address)) {
                return Some(free);
            }
        }
        None
    }

    /// Start a confirmed change. Returns at once; poll [`Self::ip_fix_status`].
    pub fn ip_fix_start(
        &self,
        request: IpFixRequest,
        cameras: &[CameraConfig],
    ) -> Result<IpFixStatus> {
        let candidate = self.candidate(&request.candidate_id)?;
        let (target, mac, recorder) = target_of(&candidate)?;
        if link::normalized_mac(&request.confirm_mac).as_deref() != Some(mac.as_str()) {
            return refuse(format!(
                "The confirmation does not name this camera (MAC {mac}). Search again and confirm the camera to change."
            ));
        }
        if !target.modes().contains(&request.mode) {
            return refuse("Xiongmai cameras take a fixed address from NeuroWatch. Once it is reachable, switch it to DHCP on its web page if you want.");
        }
        let credentials = request.credentials.clone();
        if credentials.password.is_empty() {
            return refuse("Enter the camera's admin password.");
        }
        let new = match request.mode {
            IpFixMode::Dhcp => sadp::NewAddress::Dhcp,
            IpFixMode::Static => {
                let (Some(address), Some(mask), Some(gateway)) =
                    (request.address, request.subnet_mask, request.gateway)
                else {
                    return refuse("Enter the new address, subnet mask and gateway.");
                };
                let taken = taken_addresses(&self.lock(), cameras);
                check_static(&recorder, address, mask, gateway, &taken)?;
                sadp::NewAddress::Static {
                    address,
                    mask,
                    gateway,
                }
            }
        };
        let max = self.detect.max_auth_failures;
        let fix_id = opaque_id();
        let cancel = CancellationToken::new();
        let new_address = match new {
            sadp::NewAddress::Static { address, .. } => Some(address.to_string()),
            sadp::NewAddress::Dhcp => None,
        };
        let mut status = IpFixStatus {
            fix_id: fix_id.clone(),
            state: IpFixState::Running,
            mac: mac.clone(),
            mode: request.mode,
            new_address,
            message: "Sending the change to the camera…".into(),
        };
        let (budget, key, earlier_at, copies_left) = {
            let mut inner = self.lock();
            prune(&mut inner);
            if inner
                .scans
                .values()
                .any(|scan| scan.status == ScanStatus::Running)
            {
                return refuse(
                    "A network search is running. Wait for it to finish, then try again.",
                );
            }
            if inner.fixes.jobs.values().any(FixJob::running) {
                return refuse("Another camera's address is being changed. Wait for it to finish.");
            }
            let unaccepted = inner.fixes.unaccepted.get(&mac).map_or(0, |(n, _)| *n);
            let copies_left = MAX_UNACCEPTED_PER_CAMERA.saturating_sub(unaccepted);
            if copies_left == 0 {
                return refuse(format!(
                    "This camera did not accept the change {MAX_UNACCEPTED_PER_CAMERA} times in the last 10 minutes. NeuroWatch stops there so the camera does not lock its account. Check its admin password and try again later."
                ));
            }
            let key = inner.sign_ins.key(Some(&credentials));
            let earlier = inner.sign_ins.recall(candidate.address, key);
            let budget = Arc::new(AuthBudget::new(max, earlier.map(|r| r.tally)));
            let spent = budget.tally();
            if spent.sent() >= max {
                // The same password was not accepted lately, as often as the
                // budget allows: it is not sent again.
                let held = Tally {
                    held_back: true,
                    ..spent
                };
                status.state = IpFixState::Refused;
                status.message = budget::refused_message(&held, max);
                inner.fixes.jobs.insert(
                    fix_id.clone(),
                    FixJob {
                        status: status.clone(),
                        cancel,
                        started: Instant::now(),
                    },
                );
                return Ok(status);
            }
            inner.fixes.jobs.insert(
                fix_id.clone(),
                FixJob {
                    status: status.clone(),
                    cancel: cancel.clone(),
                    started: Instant::now(),
                },
            );
            (budget, key, earlier.map(|r| r.at), copies_left)
        };
        tracing::info!(fix_id = %fix_id, mac = %mac, mode = ?request.mode, family = target.family(), "Camera address change started");
        let job = Job {
            ports: self.ports,
            iface: candidate.link_iface,
            target,
            mac,
            credentials,
            new,
            budget,
            timeout: self.fix_timeout,
            cancel,
            copies_left,
            copies_sent: AtomicU32::new(0),
            probe: self.address_probe.clone(),
        };
        let inner = Arc::clone(&self.inner);
        let address = candidate.address;
        tokio::spawn(async move {
            let outcome = job.run().await;
            let tally = job.budget.tally();
            let message = message_of(&outcome, &job, max);
            let state = match outcome {
                Outcome::Accepted => IpFixState::Succeeded,
                Outcome::Refused | Outcome::Locked | Outcome::HeldBack => IpFixState::Refused,
                Outcome::Cancelled => IpFixState::Cancelled,
                Outcome::Failed(_)
                | Outcome::NoAnswer
                | Outcome::NotSent(_)
                | Outcome::AddressInUse(_) => IpFixState::Failed,
            };
            tracing::info!(fix_id = %fix_id, outcome = ?outcome, "Camera address change finished");
            let mut guard = lock(&inner);
            let inner = &mut *guard;
            inner.sign_ins.record(
                address,
                key,
                tally,
                earlier_at,
                outcome == Outcome::Accepted,
            );
            let copies = job.copies_sent.load(Ordering::Relaxed);
            if copies > 0 && outcome != Outcome::Accepted {
                let entry = inner
                    .fixes
                    .unaccepted
                    .entry(job.mac.clone())
                    .or_insert((0, Instant::now()));
                entry.0 += copies;
                entry.1 = Instant::now();
            }
            if let Some(fix) = inner.fixes.jobs.get_mut(&fix_id) {
                fix.status.state = state;
                fix.status.message = message;
            }
        });
        Ok(status)
    }

    pub fn ip_fix_status(&self, fix_id: &str) -> Result<IpFixStatus> {
        let mut inner = self.lock();
        prune(&mut inner);
        inner
            .fixes
            .jobs
            .get(fix_id)
            .map(|job| job.status.clone())
            .ok_or_else(|| DiscoveryError("That address change has expired.".into()))
    }

    /// Stop a change: it stops waiting at once and closes its sockets. A
    /// change the camera already received may still take effect.
    pub fn ip_fix_cancel(&self, fix_id: &str) -> Result<()> {
        let inner = self.lock();
        match inner.fixes.jobs.get(fix_id) {
            Some(job) => {
                job.cancel.cancel();
                Ok(())
            }
            None => refuse("That address change has expired."),
        }
    }
}

/// The plain words for how a change ended.
fn message_of(outcome: &Outcome, job: &Job, max: u32) -> String {
    let mac = &job.mac;
    match outcome {
        Outcome::Accepted => match job.new {
            sadp::NewAddress::Static { address, .. } => format!(
                "Done: the camera (MAC {mac}) took the address {address}. It can take up to a minute to answer there; NeuroWatch searches again so you can add it."
            ),
            sadp::NewAddress::Dhcp => format!(
                "Done: the camera (MAC {mac}) now asks this network's DHCP server for an address. NeuroWatch searches again so you can add it."
            ),
        },
        Outcome::Refused | Outcome::HeldBack => {
            let mut tally = job.budget.tally();
            tally.held_back |= *outcome == Outcome::HeldBack;
            budget::refused_message(&tally, max)
        }
        Outcome::Locked => "The camera has locked its admin account after too many wrong passwords. Wait for it to unlock (often 30 minutes), then try again with the right password.".into(),
        Outcome::Failed(word) => format!(
            "The camera did not take the change (it answered “{word}”). Try again, or use the maker's tool."
        ),
        Outcome::NoAnswer => {
            let port = match job.target {
                Target::Hikvision(_) => sadp::SADP_PORT,
                Target::Xiongmai(_) => xiongmai::XIONGMAI_PORT,
            };
            format!(
                "The camera did not answer the change. Its firmware may need the maker's own tool, or this computer's firewall may block answers on UDP {port}. Search again to see whether its address changed."
            )
        }
        Outcome::Cancelled => "Stopped. The camera may already have taken the change: search again to see where it is.".into(),
        Outcome::NotSent(error) => format!("The change could not be sent: {error}."),
        Outcome::AddressInUse(address) => format!(
            "Another device on this network already uses {address}. Nothing was sent to the camera: choose another address."
        ),
    }
}

/// One address change as it runs.
struct Job {
    ports: Ports,
    iface: Option<Ipv4Addr>,
    target: Target,
    mac: String,
    credentials: Credentials,
    new: sadp::NewAddress,
    budget: Arc<AuthBudget>,
    timeout: Duration,
    cancel: CancellationToken,
    /// Copies this camera may still be sent, and those sent.
    copies_left: u32,
    copies_sent: AtomicU32,
    probe: AddressProbe,
}

/// What a camera answered, whichever protocol.
enum Answer {
    Accepted,
    Refused,
    Locked,
    Failed(String),
}

async fn recv_opt(
    socket: Option<&tokio::net::UdpSocket>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    match socket {
        Some(socket) => socket.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

impl Job {
    async fn run(&self) -> Outcome {
        let (target, listen, group) = match self.target {
            Target::Hikvision(_) => (
                self.ports.sadp,
                self.ports.sadp_listen,
                Some(sadp::SADP_GROUP),
            ),
            Target::Xiongmai(_) => (self.ports.xiongmai, self.ports.xiongmai_listen, None),
        };
        let Some(target) = target else {
            return Outcome::NotSent("this maker's discovery is off".into());
        };
        if let sadp::NewAddress::Static { address, .. } = self.new {
            // Asked again right before sending: it may have been typed, or
            // taken since it was proposed.
            let wanted = [address];
            let used = tokio::select! {
                () = self.cancel.cancelled() => return Outcome::Cancelled,
                used = self.probe.used(self.iface, &wanted, &self.mac) => used,
            };
            if used.contains(&address) {
                return Outcome::AddressInUse(address);
            }
        }
        let socket = match link::sender(self.iface) {
            Ok(socket) => socket,
            Err(error) => return Outcome::NotSent(error.to_string()),
        };
        // The camera answers to the group or by broadcast: listen there too.
        let listener = match (listen, self.iface) {
            (Some(port), Some(iface)) => link::listener(group, iface, port).ok(),
            _ => None,
        };
        let mut targets = vec![target];
        let broadcast = SocketAddr::from((link::BROADCAST, target.port()));
        if self.ports.broadcast && self.iface.is_some() && !targets.contains(&broadcast) {
            targets.push(broadcast);
        }
        let message = self.message();
        let started = tokio::time::Instant::now();
        let deadline = started + self.timeout;
        // One copy of the password at a time: a camera that hears both routes
        // would count two wrong passwords. Without an answer by half time,
        // once more on the other route, while the budgets allow.
        for (round, until) in [(0, started + self.timeout / 2), (1, deadline)] {
            let Some(route) = targets.get(round).or_else(|| targets.first()) else {
                break;
            };
            if self.copies_sent.load(Ordering::Relaxed) >= self.copies_left {
                break;
            }
            let Some(spend) = self.budget.spend(Service::AddressChange, u32::MAX) else {
                if round == 0 {
                    return Outcome::HeldBack;
                }
                break;
            };
            self.copies_sent.fetch_add(1, Ordering::Relaxed);
            if let Err(error) = socket.send_to(&message, route).await {
                tracing::debug!(%error, "Address change could not be sent on one route");
            }
            match self.answer(&socket, listener.as_ref(), until).await {
                Some(Ok(answer)) => {
                    return match answer {
                        Answer::Accepted => {
                            self.budget.accepted(spend);
                            Outcome::Accepted
                        }
                        Answer::Refused => {
                            self.budget.refused(spend);
                            Outcome::Refused
                        }
                        Answer::Locked => {
                            self.budget.refused(spend);
                            Outcome::Locked
                        }
                        Answer::Failed(word) => Outcome::Failed(word),
                    };
                }
                Some(Err(())) => return Outcome::Cancelled,
                None => {}
            }
        }
        Outcome::NoAnswer
    }

    fn message(&self) -> Vec<u8> {
        match (&self.target, self.new) {
            (Target::Hikvision(device), new) => sadp::update(
                &sadp::new_uuid(),
                &self.mac,
                &self.credentials.password,
                new,
                device,
            )
            .into_bytes(),
            (
                Target::Xiongmai(device),
                sadp::NewAddress::Static {
                    address,
                    mask,
                    gateway,
                },
            ) => xiongmai::set_network(
                device,
                &self.mac,
                self.credentials.username.trim(),
                &self.credentials.password,
                address,
                mask,
                gateway,
            ),
            // Refused before a job starts (see `Target::modes`).
            (Target::Xiongmai(_), sadp::NewAddress::Dhcp) => Vec::new(),
        }
    }

    fn parse(&self, bytes: &[u8]) -> Option<Answer> {
        match self.target {
            Target::Hikvision(_) => sadp::parse_update_reply(bytes, &self.mac).map(|r| match r {
                sadp::UpdateReply::Accepted => Answer::Accepted,
                sadp::UpdateReply::Refused => Answer::Refused,
                sadp::UpdateReply::Failed(word) => Answer::Failed(word),
            }),
            Target::Xiongmai(_) => xiongmai::parse_set_reply(bytes, &self.mac).map(|r| match r {
                xiongmai::SetReply::Accepted => Answer::Accepted,
                xiongmai::SetReply::Refused => Answer::Refused,
                xiongmai::SetReply::Locked => Answer::Locked,
                xiongmai::SetReply::Failed(code) => Answer::Failed(format!("code {code}")),
            }),
        }
    }

    /// The camera's answer by `until`; `Err` when cancelled, `None` when
    /// nothing came.
    async fn answer(
        &self,
        socket: &tokio::net::UdpSocket,
        listener: Option<&tokio::net::UdpSocket>,
        until: tokio::time::Instant,
    ) -> Option<std::result::Result<Answer, ()>> {
        let mut direct = vec![0u8; 16 * 1024];
        let mut group = vec![0u8; 16 * 1024];
        loop {
            tokio::select! {
                () = self.cancel.cancelled() => return Some(Err(())),
                () = tokio::time::sleep_until(until) => return None,
                got = socket.recv_from(&mut direct) => {
                    if let Ok((len, _)) = got {
                        if let Some(answer) = self.parse(direct.get(..len).unwrap_or_default()) {
                            return Some(Ok(answer));
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
                got = recv_opt(listener, &mut group) => {
                    if let Ok((len, _)) = got {
                        if let Some(answer) = self.parse(group.get(..len).unwrap_or_default()) {
                            return Some(Ok(answer));
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
