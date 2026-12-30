//! Giving a new Hikvision-family camera (EZVIZ and others too) its first admin
//! password, its "activation", for an operator who asked for it in the Add
//! Camera dialog.
//!
//! A module of its own beside `discovery`: it calls discovery's message
//! formats and keeps no state there. Nothing here runs by itself, holds the
//! recorder's state or touches live view and recording. One job at a time,
//! in the background, every wait bounded.
//!
//! Safeguards:
//! * The camera is asked for its state right before: it must answer at the
//!   given address, with the MAC address the operator confirmed, and say it
//!   has no password. Anything else, and nothing is sent.
//! * The password is sent once and never repeated. When the answer is lost,
//!   the camera's state is read again and the operator is told what is known;
//!   a second, different password is never tried.
//! * The password goes only into the encrypted request. Statuses, messages,
//!   `Debug` output and logs never carry it.

mod hikvision;
mod sadp;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::discovery::sadp::{SADP_GROUP, SADP_PORT};
use crate::discovery::{link, net};

/// How long finished jobs are kept for their status, and how many.
const KEEP: Duration = Duration::from_secs(10 * 60);
const MAX_FINISHED: usize = 4;
/// The user a new password belongs to.
pub const USERNAME: &str = "admin";
/// Why the RPC handler refuses this from anywhere else.
pub const LOCAL_ONLY: &str = "A camera's first password can only be set in the NeuroWatch desktop app on this recorder, by an administrator.";

/// The exchange a camera speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    /// Found by SADP; the password goes over the same protocol, or over its
    /// web interface when that is all it has.
    Hikvision,
}

impl Family {
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "hikvision" => Some(Self::Hikvision),
            _ => None,
        }
    }

    /// Shortest and longest password the maker takes.
    pub fn password_length(self) -> (usize, usize) {
        match self {
            Self::Hikvision => (8, 16),
        }
    }
}

/// Why a password cannot be used, in plain words, or `None`.
pub fn password_problem(family: Family, password: &str) -> Option<String> {
    let (min, max) = family.password_length();
    let length = password.chars().count();
    if !(min..=max).contains(&length) {
        return Some(format!("Use {min} to {max} characters."));
    }
    if !password.bytes().all(|b| b.is_ascii_graphic()) {
        return Some("Use letters, numbers and signs without accents or spaces.".into());
    }
    let kinds = [
        password.bytes().any(|b| b.is_ascii_lowercase()),
        password.bytes().any(|b| b.is_ascii_uppercase()),
        password.bytes().any(|b| b.is_ascii_digit()),
        password.bytes().any(|b| b.is_ascii_punctuation()),
    ];
    if kinds.iter().filter(|k| **k).count() < 2 {
        return Some(
            "Mix at least two of these: small letters, capital letters, numbers, signs.".into(),
        );
    }
    if password.to_ascii_lowercase().contains(USERNAME) {
        return Some("Leave the word “admin” out of the password.".into());
    }
    None
}

/// Why NeuroWatch does not set this camera's password.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// It has a password already.
    AlreadySet,
    /// It did not answer (switched off, moved, or a firewall in between).
    NoAnswer,
    /// Another device answers at that address now.
    OtherDevice,
    /// More than one device answers at that address (new cameras often leave
    /// the factory with the same one): the password could reach the wrong one.
    SharedAddress,
    /// Its address is on a network this recorder is not on.
    OtherNetwork,
    /// It has no web interface that sets a first password.
    NoWebInterface,
    /// It asks for an encryption NeuroWatch does not speak.
    OtherEncryption,
}

impl Reason {
    pub fn text(self) -> &'static str {
        match self {
            Self::AlreadySet => "This camera already has a password. Search again, then sign in with it.",
            Self::NoAnswer => "The camera did not answer. Check that it is on and connected, then search again.",
            Self::OtherDevice => "Another device answers at this address now. Search again.",
            Self::SharedAddress => "More than one device uses this address. New cameras often start with the same one: connect only this camera, then search again.",
            Self::OtherNetwork => "The camera's address is on another network than this recorder, so it cannot be reached. Connect it to this network first, then search again.",
            Self::NoWebInterface => "This camera has no web page that sets its first password.",
            Self::OtherEncryption => "This camera protects its first password in a way NeuroWatch does not know. Use its maker's tool.",
        }
    }
}

/// What NeuroWatch can do for one camera.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub can_set: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub username: &'static str,
    pub min_length: usize,
    pub max_length: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Running,
    /// The camera has the password.
    Succeeded,
    /// Nothing was set.
    Failed,
    /// The password was sent and it is not known whether the camera took it.
    Unsure,
    /// Stopped before anything was sent.
    Cancelled,
}

/// A job as a UI sees it. Never carries the password.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub job_id: String,
    pub state: State,
    pub address: String,
    pub mac: String,
    /// The password has left this computer.
    pub sent: bool,
    pub message: String,
}

/// What the operator confirmed.
pub struct Request {
    pub family: Family,
    pub address: Ipv4Addr,
    pub mac: String,
    pub password: Zeroizing<String>,
}

/// Never shows the password.
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("family", &self.family)
            .field("address", &self.address)
            .field("mac", &self.mac)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Ports and waits. Tests use loopback and short waits.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub sadp_port: u16,
    /// The web ports; none: the one the camera names, and 443.
    pub web_ports: Option<(u16, u16)>,
    /// Ask the group too and check the network. Tests on loopback do not.
    pub real_network: bool,
    /// The wait for one answer.
    pub answer: Duration,
    /// How long the camera's state is watched after the password was sent.
    pub confirm: Duration,
    pub poll: Duration,
}

impl Config {
    fn real() -> Self {
        Self {
            sadp_port: SADP_PORT,
            web_ports: None,
            real_network: true,
            answer: Duration::from_secs(4),
            confirm: Duration::from_secs(20),
            poll: Duration::from_secs(1),
        }
    }
}

/// What a camera says about itself.
#[derive(Debug, Clone)]
struct Seen {
    mac: Option<String>,
    /// Whether it has a password.
    set: Option<bool>,
    http_port: Option<u16>,
    /// Another device answered from the same address.
    shared: bool,
}

/// How sending the password ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Sent {
    Accepted,
    /// The camera said no, in its own words.
    Refused(String),
    /// No answer that says either.
    Unclear,
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Set,
    /// The camera said yes and has not answered since.
    SetNotSeen,
    /// Nothing was sent.
    NotSent(Reason),
    Refused(String),
    /// Sent, and the camera still has no password.
    NotTaken,
    Unsure,
    Cancelled,
}

impl Outcome {
    fn state(&self) -> State {
        match self {
            Self::Set | Self::SetNotSeen => State::Succeeded,
            Self::NotSent(_) | Self::Refused(_) | Self::NotTaken => State::Failed,
            Self::Unsure => State::Unsure,
            Self::Cancelled => State::Cancelled,
        }
    }

    fn message(&self) -> String {
        match self {
            Self::Set => "The camera has its password.".into(),
            Self::SetNotSeen => "The camera took the password and is still restarting. Search again in a minute.".into(),
            Self::NotSent(reason) => format!("Nothing was sent. {}", reason.text()),
            Self::Refused(words) if words.is_empty() => "The camera refused this password, so nothing was set. Try another one.".into(),
            Self::Refused(words) => format!("The camera refused this password (“{words}”), so nothing was set. Try another one."),
            Self::NotTaken => "The camera did not take the password: it still has none. Try again.".into(),
            Self::Unsure => "The password was sent, but the camera has not said whether it took it. Keep the password you saved, search again in a minute and sign in with it.".into(),
            Self::Cancelled => "Stopped. Nothing was sent to the camera.".into(),
        }
    }
}

struct Entry {
    status: Status,
    cancel: CancellationToken,
    sent: Arc<AtomicBool>,
    started: Instant,
}

impl Entry {
    fn shown(&self) -> Status {
        let mut status = self.status.clone();
        status.sent = self.sent.load(Ordering::Acquire);
        status
    }
}

type Jobs = Arc<Mutex<Vec<Entry>>>;

fn lock(jobs: &Mutex<Vec<Entry>>) -> MutexGuard<'_, Vec<Entry>> {
    jobs.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks a job that ended without a result (it panicked, or its runtime is
/// going down), so it never stays "running" and blocks the next one.
struct EndGuard {
    jobs: Jobs,
    id: String,
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        if let Some(entry) = lock(&self.jobs)
            .iter_mut()
            .find(|e| e.status.job_id == self.id)
        {
            if entry.status.state == State::Running {
                let sent = entry.sent.load(Ordering::Acquire);
                let outcome = if sent {
                    Outcome::Unsure
                } else {
                    Outcome::Cancelled
                };
                entry.status.state = outcome.state();
                entry.status.message = outcome.message();
            }
        }
    }
}

/// The first-password jobs of one recorder.
pub struct FirstPassword {
    config: Config,
    jobs: Jobs,
}

impl Default for FirstPassword {
    fn default() -> Self {
        Self::with(Config::real())
    }
}

impl FirstPassword {
    pub(crate) fn with(config: Config) -> Self {
        Self {
            config,
            jobs: Jobs::default(),
        }
    }

    /// Whether NeuroWatch can set this camera's password, asking the camera
    /// but changing nothing.
    pub async fn plan(&self, family: Family, address: Ipv4Addr, mac: &str) -> Plan {
        let exchange = Exchange::new(&self.config, family, address, mac);
        let reason = exchange.ready().await.err();
        let (min_length, max_length) = family.password_length();
        Plan {
            can_set: reason.is_none(),
            reason,
            message: reason.map(|r| r.text().to_owned()),
            username: USERNAME,
            min_length,
            max_length,
        }
    }

    /// Start a confirmed job. Returns at once; poll [`Self::status`].
    pub fn start(&self, request: Request) -> Result<Status, String> {
        if let Some(problem) = password_problem(request.family, &request.password) {
            return Err(problem);
        }
        let mac = link::normalized_mac(&request.mac)
            .ok_or("The camera's MAC address is missing. Search again.")?;
        let cancel = CancellationToken::new();
        let sent = Arc::new(AtomicBool::new(false));
        let status = Status {
            job_id: crate::discovery::sadp::new_uuid(),
            state: State::Running,
            address: request.address.to_string(),
            mac: mac.clone(),
            sent: false,
            message: "Checking the camera…".into(),
        };
        {
            let mut jobs = lock(&self.jobs);
            prune(&mut jobs);
            if jobs.iter().any(|e| e.status.state == State::Running) {
                return Err(
                    "Another camera's password is being set. Wait for it to finish.".into(),
                );
            }
            jobs.push(Entry {
                status: status.clone(),
                cancel: cancel.clone(),
                sent: Arc::clone(&sent),
                started: Instant::now(),
            });
        }
        tracing::info!(job_id = %status.job_id, mac = %mac, family = ?request.family, "Setting a camera's first password");
        let exchange = Exchange::new(&self.config, request.family, request.address, &mac);
        let guard = EndGuard {
            jobs: Arc::clone(&self.jobs),
            id: status.job_id.clone(),
        };
        tokio::spawn(async move {
            let outcome = exchange.run(&request.password, &sent, &cancel).await;
            tracing::info!(job_id = %guard.id, outcome = ?outcome.state(), "A camera's first password: finished");
            let mut jobs = lock(&guard.jobs);
            if let Some(entry) = jobs.iter_mut().find(|e| e.status.job_id == guard.id) {
                entry.status.state = outcome.state();
                entry.status.message = outcome.message();
            }
            drop(jobs);
        });
        Ok(status)
    }

    pub fn status(&self, job_id: &str) -> Option<Status> {
        let mut jobs = lock(&self.jobs);
        prune(&mut jobs);
        jobs.iter()
            .find(|e| e.status.job_id == job_id)
            .map(Entry::shown)
    }

    /// Stop a job. Once the password was sent it goes on, to say how it ended.
    pub fn cancel(&self, job_id: &str) -> bool {
        let jobs = lock(&self.jobs);
        let entry = jobs.iter().find(|e| e.status.job_id == job_id);
        if let Some(entry) = entry {
            entry.cancel.cancel();
        }
        entry.is_some()
    }
}

fn prune(jobs: &mut Vec<Entry>) {
    jobs.retain(|e| e.status.state == State::Running || e.started.elapsed() < KEEP);
    let finished = |e: &Entry| e.status.state != State::Running;
    while jobs.iter().filter(|e| finished(e)).count() > MAX_FINISHED {
        // Oldest first: jobs are pushed as they start.
        match jobs.iter().position(finished) {
            Some(index) => drop(jobs.remove(index)),
            None => break,
        }
    }
}

/// One camera being talked to.
struct Exchange {
    config: Config,
    family: Family,
    address: Ipv4Addr,
    mac: String,
}

impl Exchange {
    fn new(config: &Config, family: Family, address: Ipv4Addr, mac: &str) -> Self {
        Self {
            config: config.clone(),
            family,
            address,
            mac: link::normalized_mac(mac).unwrap_or_default(),
        }
    }

    /// This computer's address on the camera's network.
    fn near(&self) -> Option<Ipv4Addr> {
        if !net::is_private(self.address) {
            return None;
        }
        addresses()
            .into_iter()
            .find(|(address, prefix)| net::Ipv4Net::new(*address, *prefix).contains(self.address))
            .map(|(address, _)| address)
    }

    /// Whether the camera's address can be reached from here.
    fn reachable(&self) -> bool {
        !self.config.real_network || self.near().is_some()
    }

    /// Where to ask: the camera's network, or for a camera on another one
    /// every network, for SADP needs no address.
    fn interfaces(&self) -> Vec<Option<Ipv4Addr>> {
        if !self.config.real_network {
            return vec![None];
        }
        match self.near() {
            Some(address) => vec![Some(address)],
            None => addresses().into_iter().map(|(a, _)| Some(a)).collect(),
        }
    }

    fn port_and_group(&self) -> (u16, Ipv4Addr) {
        match self.family {
            Family::Hikvision => (self.config.sadp_port, SADP_GROUP),
        }
    }

    fn link(&self, iface: Option<Ipv4Addr>) -> Option<Link> {
        let (port, group) = self.port_and_group();
        Link::open(iface, self.address, port, group)
    }

    /// The camera's own answer about itself, and the network it came from.
    async fn look(&self) -> Result<(Option<Ipv4Addr>, Seen), Reason> {
        let asked = self.interfaces().into_iter().map(|iface| async move {
            let seen = self.look_on(iface).await?;
            Some((iface, seen))
        });
        let mut found: Vec<_> = futures_util::future::join_all(asked)
            .await
            .into_iter()
            .flatten()
            .collect();
        let ours = found.iter().position(|(_, seen)| self.is_ours(seen));
        if found.is_empty() {
            return Err(Reason::NoAnswer);
        }
        Ok(found.swap_remove(ours.unwrap_or(0)))
    }

    /// `None` without an answer in time.
    async fn look_on(&self, iface: Option<Ipv4Addr>) -> Option<Seen> {
        let link = self.link(iface)?;
        let (port, _) = self.port_and_group();
        let question = match self.family {
            Family::Hikvision => hikvision::question(),
        };
        let ask = async {
            // Datagrams get lost: asked again while there is no answer.
            loop {
                link.send(&question).await;
                // Some answer only what is sent to the group, some only this.
                link.send_to(&question, SocketAddr::from((self.address, port)))
                    .await;
                tokio::time::sleep(self.config.answer / 4).await;
            }
        };
        let deadline = tokio::time::sleep(self.config.answer);
        tokio::pin!(ask, deadline);
        let mut found: Option<Seen> = None;
        loop {
            let seen = tokio::select! {
                seen = link.hear(|bytes| self.read(bytes)) => seen,
                () = &mut ask => return found,
                () = &mut deadline => return found,
            };
            let first = found.is_none();
            found = Some(match found.take() {
                Some(known) if known.mac == seen.mac => known,
                // The confirmed camera is the one that counts.
                Some(known) => Seen {
                    shared: true,
                    ..if self.is_ours(&seen) { seen } else { known }
                },
                None => seen,
            });
            if first {
                // A moment more, for another device at the same address.
                deadline
                    .as_mut()
                    .reset(tokio::time::Instant::now() + self.config.answer / 4);
            }
        }
    }

    fn is_ours(&self, seen: &Seen) -> bool {
        let mac = seen.mac.as_deref().and_then(link::normalized_mac);
        !self.mac.is_empty() && mac.as_deref() == Some(self.mac.as_str())
    }

    /// An answer of the device at this address.
    fn read(&self, bytes: &[u8]) -> Option<Seen> {
        let (address, seen) = match self.family {
            Family::Hikvision => hikvision::read(bytes)?,
        };
        (address == self.address).then_some(seen)
    }

    /// Is it the confirmed camera, without a password, speaking an exchange
    /// NeuroWatch knows? Nothing is changed. Also: the network it is on.
    async fn ready(&self) -> Result<(Option<Ipv4Addr>, Ready), Reason> {
        let (iface, seen) = self.look().await?;
        if !self.is_ours(&seen) {
            return Err(Reason::OtherDevice);
        }
        match seen.set {
            Some(false) => {}
            Some(true) => return Err(Reason::AlreadySet),
            None => return Err(Reason::OtherEncryption),
        }
        let wait = self.config.answer;
        let ready = match self.family {
            Family::Hikvision => {
                // By MAC address: other devices at its address do not matter.
                let link = self.link(iface).ok_or(Reason::NoAnswer)?;
                match sadp::Device::ask(link, &self.mac, wait).await {
                    Ok(device) => Ready::Sadp(device),
                    Err(_) if !self.reachable() => return Err(Reason::OtherNetwork),
                    Err(_) if seen.shared => return Err(Reason::SharedAddress),
                    Err(_) => {
                        let named = (seen.http_port.unwrap_or(80), 443);
                        let ports = self.config.web_ports.unwrap_or(named);
                        Ready::Web(hikvision::Web::find(self.address, ports, wait).await?)
                    }
                }
            }
        };
        Ok((iface, ready))
    }

    async fn run(&self, password: &str, sent: &AtomicBool, cancel: &CancellationToken) -> Outcome {
        // Everything up to here only reads: it can be stopped at any point.
        let prepared = tokio::select! {
            () = cancel.cancelled() => return Outcome::Cancelled,
            prepared = self.prepare(password) => prepared,
        };
        let (iface, prepared) = match prepared {
            Ok(prepared) => prepared,
            Err(reason) => return Outcome::NotSent(reason),
        };
        if cancel.is_cancelled() {
            return Outcome::Cancelled;
        }
        sent.store(true, Ordering::Release);
        let answer = match prepared {
            Prepared::Sadp(device, body) => device.send(&body).await,
            Prepared::Web(web, body) => web.send(body, password).await,
        };
        self.settle(iface, answer).await
    }

    /// The encrypted request, ready to go.
    async fn prepare(&self, password: &str) -> Result<(Option<Ipv4Addr>, Prepared), Reason> {
        let (iface, ready) = self.ready().await?;
        let prepared = match ready {
            Ready::Sadp(device) => {
                let body = device.request(password)?;
                Prepared::Sadp(device, body)
            }
            Ready::Web(web) => {
                let body = web.request(password).await?;
                Prepared::Web(web, body)
            }
        };
        Ok((iface, prepared))
    }

    /// The confirmed camera's word on whether it has a password.
    async fn has_password(&self, iface: Option<Ipv4Addr>) -> Option<bool> {
        let seen = self.look_on(iface).await?;
        self.is_ours(&seen).then_some(seen.set)?
    }

    /// What became of the password, from the camera's answer and its state.
    async fn settle(&self, iface: Option<Ipv4Addr>, answer: Sent) -> Outcome {
        if let Sent::Refused(words) = answer {
            return match self.has_password(iface).await {
                Some(true) => Outcome::Unsure,
                _ => Outcome::Refused(words),
            };
        }
        let deadline = Instant::now() + self.config.confirm;
        let mut last = None;
        while Instant::now() < deadline {
            last = self.has_password(iface).await.or(last);
            if last == Some(true) {
                return Outcome::Set;
            }
            tokio::time::sleep(self.config.poll).await;
        }
        match (answer, last) {
            (Sent::Accepted, None) => Outcome::SetNotSeen,
            (Sent::Unclear, Some(false)) => Outcome::NotTaken,
            _ => Outcome::Unsure,
        }
    }
}

enum Ready {
    Sadp(sadp::Device),
    Web(hikvision::Web),
}

enum Prepared {
    Sadp(sadp::Device, String),
    Web(hikvision::Web, String),
}

/// This computer's addresses, with their prefix.
fn addresses() -> Vec<(Ipv4Addr, u8)> {
    net::interfaces()
        .into_iter()
        .filter_map(|i| Some((i.address.parse().ok()?, i.prefix)))
        .collect()
}

/// Sockets for a maker's discovery protocol on one network.
struct Link {
    socket: UdpSocket,
    /// Cameras answer to the sender or to the group.
    group: Option<UdpSocket>,
    target: SocketAddr,
}

impl Link {
    /// Without `iface` (tests), to `address` alone.
    fn open(
        iface: Option<Ipv4Addr>,
        address: Ipv4Addr,
        port: u16,
        group: Ipv4Addr,
    ) -> Option<Self> {
        let target = if iface.is_some() { group } else { address };
        Some(Self {
            socket: link::sender(iface).ok()?,
            group: iface.and_then(|iface| link::listener(Some(group), iface, port).ok()),
            target: SocketAddr::from((target, port)),
        })
    }

    async fn send(&self, bytes: &[u8]) {
        self.send_to(bytes, self.target).await;
    }

    async fn send_to(&self, bytes: &[u8], target: SocketAddr) {
        // Lost or refused, it is the same: no answer comes.
        let _ = self.socket.send_to(bytes, target).await;
    }

    /// The first datagram `wanted` makes something of.
    async fn hear<T>(&self, wanted: impl Fn(&[u8]) -> Option<T>) -> T {
        let (mut direct, mut grouped) = (vec![0u8; 16 * 1024], vec![0u8; 16 * 1024]);
        loop {
            let bytes = tokio::select! {
                got = self.socket.recv_from(&mut direct) => got.ok().and_then(|(n, _)| direct.get(..n)),
                got = receive(self.group.as_ref(), &mut grouped) => got.and_then(|n| grouped.get(..n)),
            };
            match bytes.map(&wanted) {
                Some(Some(found)) => return found,
                Some(None) => {}
                // An ICMP error comes back at once on some systems.
                None => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    }
}

async fn receive(socket: Option<&UdpSocket>, buf: &mut [u8]) -> Option<usize> {
    match socket {
        Some(socket) => socket.recv_from(buf).await.ok().map(|(n, _)| n),
        None => std::future::pending().await,
    }
}

/// Camera text made safe to show: without the password, short, one line.
fn shown(text: &str, password: &str) -> String {
    text.replace(password, "…")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests;
