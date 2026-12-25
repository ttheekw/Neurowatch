//! Turning a camera's local RTSP (and ONVIF) on with its own sign-in, when
//! the operator asks for it in the Add Camera dialog.
//!
//! Some consumer cameras ship with RTSP off: Reolink (turned on through its
//! HTTP(S) JSON API, `reolink`) and EZVIZ (through its command port 8000,
//! `ezviz`). Nothing here runs by itself: a job starts only from an explicit,
//! confirmed request for one camera (`camera.setup.start`, desktop only, an
//! administrator's), and it changes only the RTSP and ONVIF switches, every
//! other setting is written back as read.
//!
//! Like a stream check (`detect`), a job runs in the background, isolated
//! from live view and recording: it returns at once, is polled for its steps
//! (`camera.setup.status`), stops when asked (`camera.setup.cancel`), when
//! nobody polls it for a while, or at its deadline, and every request is
//! bounded in time. It fails closed: on any error nothing more is sent.
//!
//! Lockout safety: the sign-in counts against the same budget as a stream
//! check of the same address and password ([`budget::AuthBudget`], remembered
//! for ten minutes), so ONVIF, RTSP and this sign-in together never send a
//! password the camera does not accept more than twice. One job or check per
//! address at a time. Credentials stay in the job; statuses, messages and logs
//! never carry a password, verification code, token or session key.

pub(crate) mod brands;
pub(crate) mod common;
pub(crate) mod crypto;
pub(crate) mod ezviz;
pub(crate) mod reolink;

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::detect::budget::{self, AuthBudget, Tally};
use super::onvif::Credentials;
use super::progress::{Step, StepStatus, Steps};
use super::{lock, opaque_id, prune as prune_all, resolve, DiscoveryError, DiscoveryService};
use super::{Inner, Result, CACHE_TTL};
pub use brands::SetupKind;
use common::{Limits, SetupError};

/// Jobs running at the same time on one recorder.
const MAX_RUNNING: usize = 1;
/// Finished jobs kept for their status.
const MAX_FINISHED: usize = 4;

/// What the operator asked for.
#[derive(Clone)]
pub struct SetupRequest {
    pub address: String,
    pub kind: SetupKind,
    pub credentials: Option<Credentials>,
    /// Reolink: sign in over plain HTTP when HTTPS does not answer (the
    /// dialog's "Allow sending the password unencrypted").
    pub allow_http: bool,
}

/// Never shows the password (nor the username).
impl std::fmt::Debug for SetupRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupRequest")
            .field("address", &self.address)
            .field("kind", &self.kind)
            .field(
                "credentials",
                &self.credentials.as_ref().map(|_| "<redacted>"),
            )
            .field("allow_http", &self.allow_http)
            .finish()
    }
}

/// Ports, time limits and budgets. Tests use loopback ports and short times.
#[derive(Debug, Clone)]
pub(crate) struct SetupConfig {
    pub reolink: reolink::Ports,
    pub ezviz_port: u16,
    /// Where RTSP is waited for when the camera does not name its port.
    pub rtsp_port: u16,
    pub limits: Limits,
    /// How long to wait for the RTSP port to open after the change.
    pub reolink_wait: Duration,
    pub ezviz_wait: Duration,
    pub poll: Duration,
    pub max_auth_failures: u32,
    pub deadline: Duration,
    /// Without a status poll for this long (the dialog closed), it stops.
    pub idle_abandon: Duration,
}

impl SetupConfig {
    pub(crate) fn real() -> Self {
        Self {
            reolink: reolink::Ports::REAL,
            ezviz_port: ezviz::PORT,
            rtsp_port: 554,
            limits: Limits::REAL,
            reolink_wait: Duration::from_secs(5),
            ezviz_wait: Duration::from_secs(10),
            poll: Duration::from_millis(500),
            max_auth_failures: 2,
            deadline: Duration::from_secs(45),
            idle_abandon: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SetupOutcome {
    /// Turned on, and the RTSP port answers.
    Enabled,
    /// It was on already (the RTSP port answers).
    AlreadyEnabled,
    /// Turned on (or on already), but the RTSP port did not open in time.
    EnabledNotReady,
    CredentialsRejected,
    /// The password got no clear answer.
    SignInUnconfirmed,
    /// Reolink: HTTPS does not answer and plain HTTP was not allowed.
    EncryptionUnavailable,
    /// The camera is not the maker asked for.
    NotThisBrand,
    Unsupported,
    ChangeFailed,
    Unreachable,
    Failed,
    Cancelled,
    TimedOut,
}

/// A job as a UI sees it. Never carries credentials.
#[derive(Debug, Serialize, Clone)]
pub struct SetupStatus {
    pub setup_id: String,
    /// `running` or `done`.
    pub status: &'static str,
    /// `reolink` or `ezviz`.
    pub brand: &'static str,
    pub label: &'static str,
    pub steps: Vec<Step>,
    pub outcome: Option<SetupOutcome>,
    pub message: String,
    /// What the operator can do next, when it did not work.
    pub hint: Option<String>,
    /// The RTSP port answered after the change.
    pub rtsp_ready: bool,
    /// The camera's RTSP port (from its settings, else the usual 554).
    pub rtsp_port: Option<u16>,
    /// Sign-ins the camera did not accept, this job and the checks of the
    /// last ten minutes with the same password.
    pub sign_ins_unaccepted: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Cancelled,
    Abandoned,
    Deadline,
}

/// One job in the registry.
pub(crate) struct SetupJob {
    id: String,
    pub(super) ip: Ipv4Addr,
    kind: SetupKind,
    pub(super) running: bool,
    steps: Steps,
    outcome: Option<SetupOutcome>,
    message: String,
    hint: Option<String>,
    rtsp_ready: bool,
    rtsp_port: Option<u16>,
    budget: Arc<AuthBudget>,
    cancel: CancellationToken,
    stop: Option<StopReason>,
    last_poll: Instant,
    started: Instant,
}

/// Drop finished jobs that are old, or too many.
pub(super) fn prune(inner: &mut Inner) {
    let now = Instant::now();
    inner
        .setups
        .retain(|_, job| job.running || now.duration_since(job.started) < CACHE_TTL);
    let mut finished: Vec<(Instant, String)> = inner
        .setups
        .values()
        .filter(|job| !job.running)
        .map(|job| (job.started, job.id.clone()))
        .collect();
    finished.sort();
    let excess = finished.len().saturating_sub(MAX_FINISHED);
    for (_, id) in finished.into_iter().take(excess) {
        inner.setups.remove(&id);
    }
}

/// Is a setup job running for `ip`? (A stream check waits for it.)
pub(super) fn running_for(inner: &Inner, ip: Ipv4Addr) -> bool {
    inner.setups.values().any(|job| job.running && job.ip == ip)
}

fn plan(kind: SetupKind) -> Steps {
    match kind {
        SetupKind::Reolink => Steps::new(&[
            ("connect", "Connecting to the camera's web API"),
            ("sign_in", "Signing in"),
            ("read", "Reading the camera's port settings"),
            ("enable", "Turning on RTSP and ONVIF"),
            ("wait", "Waiting for the RTSP port to open"),
        ]),
        SetupKind::Ezviz => Steps::new(&[
            ("connect", "Connecting to the camera's port 8000"),
            ("sign_in", "Signing in with the verification code"),
            ("read", "Reading the camera's service switches"),
            ("enable", "Turning on RTSP"),
            ("wait", "Waiting for the RTSP port to open"),
        ]),
    }
}

impl DiscoveryService {
    /// Start turning RTSP (and ONVIF) on for one camera. Returns at once;
    /// poll [`Self::setup_status`]. The caller has the operator's
    /// confirmation.
    pub async fn setup_start(&self, request: SetupRequest) -> Result<SetupStatus> {
        let ip = resolve(&request.address, false, self.allow_loopback).await?;
        let Some(credentials) = request.credentials.filter(|c| !c.username.is_empty()) else {
            return Err(DiscoveryError(
                "Enter the camera's username and password first.".into(),
            ));
        };
        let setup_id = opaque_id();
        let cancel = CancellationToken::new();
        let config = self.setup.clone();
        let max = config.max_auth_failures;
        let (budget, key, earlier_at) = {
            let mut inner = self.lock();
            prune_all(&mut inner);
            let busy =
                running_for(&inner, ip) || inner.detects.values().any(|job| job.is_running_for(ip));
            if busy {
                return Err(DiscoveryError(
                    "This camera is already being checked; wait for that check to finish.".into(),
                ));
            }
            if inner.setups.values().filter(|job| job.running).count() >= MAX_RUNNING {
                return Err(DiscoveryError(
                    "Another camera is being set up; wait for it to finish.".into(),
                ));
            }
            let key = inner.sign_ins.key(Some(&credentials));
            let earlier = inner.sign_ins.recall(ip, key);
            let budget = Arc::new(AuthBudget::new(max, earlier.map(|r| r.tally)));
            let spent = budget.tally();
            let now = Instant::now();
            let mut job = SetupJob {
                id: setup_id.clone(),
                ip,
                kind: request.kind,
                running: true,
                steps: plan(request.kind),
                outcome: None,
                message: format!("Turning on RTSP on this {} camera…", request.kind.label()),
                hint: None,
                rtsp_ready: false,
                rtsp_port: None,
                budget: Arc::clone(&budget),
                cancel: cancel.clone(),
                stop: None,
                last_poll: now,
                started: now,
            };
            // The same password was not accepted lately, as often as the
            // budget allows: it is not sent again.
            if spent.sent() >= max {
                let held = Tally {
                    held_back: true,
                    ..spent
                };
                job.running = false;
                job.outcome = Some(if held.refused() > 0 {
                    SetupOutcome::CredentialsRejected
                } else {
                    SetupOutcome::SignInUnconfirmed
                });
                job.message = budget::refused_message(&held, max);
                job.hint = Some(sign_in_hint(request.kind).into());
                job.steps.set(
                    "sign_in",
                    StepStatus::Failed,
                    Some("Not sent again, so the camera does not lock the account".into()),
                );
                job.steps.settle(StepStatus::Skipped, "Not started.");
                inner.setups.insert(setup_id.clone(), job);
                drop(inner);
                tracing::info!(
                    setup_id = %setup_id,
                    "Camera setup not started: the password was not accepted lately"
                );
                return self.setup_status(&setup_id);
            }
            inner.setups.insert(setup_id.clone(), job);
            (budget, key, earlier.map(|r| r.at))
        };
        tracing::info!(setup_id = %setup_id, brand = request.kind.id(), "Camera setup started");
        let job = Job {
            inner: Arc::clone(&self.inner),
            id: setup_id.clone(),
            ip,
            kind: request.kind,
            credentials,
            allow_http: request.allow_http,
            budget,
            sign_in_key: key,
            earlier_at,
            config,
            cancel,
        };
        tokio::spawn(job.run());
        self.setup_status(&setup_id)
    }

    /// A job's steps and result; also tells it someone is still waiting.
    pub fn setup_status(&self, setup_id: &str) -> Result<SetupStatus> {
        let mut inner = self.lock();
        prune_all(&mut inner);
        let Some(job) = inner.setups.get_mut(setup_id) else {
            return Err(DiscoveryError(
                "That camera setup has expired. Start it again.".into(),
            ));
        };
        job.last_poll = Instant::now();
        Ok(SetupStatus {
            setup_id: job.id.clone(),
            status: if job.running { "running" } else { "done" },
            brand: job.kind.id(),
            label: job.kind.label(),
            steps: job.steps.list(),
            outcome: job.outcome,
            message: job.message.clone(),
            hint: job.hint.clone(),
            rtsp_ready: job.rtsp_ready,
            rtsp_port: job.rtsp_port,
            sign_ins_unaccepted: job.budget.tally().sent(),
        })
    }

    /// Stop a job; it ends at its next step.
    pub fn setup_cancel(&self, setup_id: &str) -> Result<()> {
        let mut inner = self.lock();
        match inner.setups.get_mut(setup_id) {
            Some(job) => {
                if job.running && job.stop.is_none() {
                    job.stop = Some(StopReason::Cancelled);
                }
                job.cancel.cancel();
                Ok(())
            }
            None => Err(DiscoveryError("That camera setup has expired.".into())),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_setup_config(mut self, config: SetupConfig) -> Self {
        self.setup = config;
        self
    }
}

/// The plain words for what to do about a refused sign-in.
fn sign_in_hint(kind: SetupKind) -> &'static str {
    match kind {
        SetupKind::Reolink => {
            "Use the camera's own admin user and password (set in the Reolink app), not a Reolink cloud account."
        }
        SetupKind::Ezviz => {
            "Use the user name admin and the 6-letter verification code on the camera's label, not your EZVIZ account password."
        }
    }
}

/// How to turn RTSP on by hand, when NeuroWatch cannot.
fn manual_hint(kind: SetupKind) -> &'static str {
    match kind {
        SetupKind::Reolink => {
            "Turn RTSP and ONVIF on in the Reolink app (Settings → Network → Advanced → Server Settings), then Load Streams again."
        }
        SetupKind::Ezviz => {
            "Turn RTSP on in the EZVIZ app (camera → Settings → LAN Live View → Local Service Settings), then Load Streams again."
        }
    }
}

/// How a job ended.
struct Ending {
    outcome: SetupOutcome,
    message: String,
    hint: Option<String>,
}

impl Ending {
    fn new(outcome: SetupOutcome, message: impl Into<String>, hint: Option<&str>) -> Self {
        Self {
            outcome,
            message: message.into(),
            hint: hint.map(str::to_owned),
        }
    }
}

/// Everything the spawned job needs: no reference to the service, no lock
/// held across an await.
struct Job {
    inner: Arc<Mutex<Inner>>,
    id: String,
    ip: Ipv4Addr,
    kind: SetupKind,
    credentials: Credentials,
    allow_http: bool,
    budget: Arc<AuthBudget>,
    sign_in_key: Option<u64>,
    earlier_at: Option<Instant>,
    config: SetupConfig,
    cancel: CancellationToken,
}

impl Job {
    fn update(&self, change: impl FnOnce(&mut SetupJob)) {
        if let Some(job) = lock(&self.inner).setups.get_mut(&self.id) {
            change(job);
        }
    }

    fn step(&self, id: &str, status: StepStatus, detail: Option<String>) {
        self.update(|job| job.steps.set(id, status, detail));
    }

    /// Run one adapter call: it ends when the job is stopped, and within a
    /// bound of its own besides the adapter's.
    async fn guarded<T>(
        &self,
        work: impl Future<Output = std::result::Result<T, SetupError>>,
    ) -> std::result::Result<T, SetupError> {
        let limits = self.config.limits;
        let bound = limits.connect + limits.reply * 3;
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(SetupError::Cancelled),
            result = tokio::time::timeout(bound, work) => {
                result.unwrap_or_else(|_| Err(SetupError::Unreachable("no answer in time".into())))
            }
        }
    }

    async fn run(self) {
        let finished = CancellationToken::new();
        let watchdog = tokio::spawn(watch(
            Arc::clone(&self.inner),
            self.id.clone(),
            self.cancel.clone(),
            finished.clone(),
            self.config.idle_abandon,
            self.config.deadline,
        ));
        let ending = match self.kind {
            SetupKind::Reolink => self.reolink().await,
            SetupKind::Ezviz => self.ezviz().await,
        };
        finished.cancel();
        let _ = watchdog.await;
        self.finish(ending);
    }

    fn finish(&self, mut ending: Ending) {
        let mut guard = lock(&self.inner);
        let inner = &mut *guard;
        let stop = inner.setups.get(&self.id).and_then(|job| job.stop);
        let done = matches!(
            ending.outcome,
            SetupOutcome::Enabled | SetupOutcome::AlreadyEnabled | SetupOutcome::EnabledNotReady
        );
        match stop {
            Some(StopReason::Cancelled | StopReason::Abandoned) if !done => {
                ending = Ending::new(SetupOutcome::Cancelled, "Stopped.", None);
            }
            Some(StopReason::Deadline) if !done => {
                ending = Ending::new(
                    SetupOutcome::TimedOut,
                    "The camera took too long to answer.",
                    Some(manual_hint(self.kind)),
                );
            }
            _ => {}
        }
        // What the sign-in left unaccepted counts for the next check of this
        // address with this password; an accepted sign-in clears only itself.
        inner.sign_ins.record(
            self.ip,
            self.sign_in_key,
            self.budget.tally(),
            self.earlier_at,
            false,
        );
        if let Some(job) = inner.setups.get_mut(&self.id) {
            job.running = false;
            let (running_as, why) = match ending.outcome {
                SetupOutcome::Cancelled => (StepStatus::Skipped, "Stopped."),
                SetupOutcome::TimedOut => (StepStatus::Failed, "Took too long."),
                _ => (StepStatus::Failed, "Did not finish."),
            };
            job.steps.settle(running_as, why);
            job.outcome = Some(ending.outcome);
            job.message = ending.message;
            job.hint = ending.hint;
            tracing::info!(
                setup_id = %self.id,
                brand = self.kind.id(),
                outcome = ?ending.outcome,
                sign_ins_unaccepted = self.budget.tally().sent(),
                "Camera setup finished"
            );
        }
    }

    /// The ending of a failed step, with the step marked.
    fn failed(&self, step: &str, error: SetupError) -> Ending {
        let label = self.kind.label();
        let (outcome, detail, message, hint): (SetupOutcome, String, String, Option<&str>) =
            match error {
                SetupError::Cancelled => {
                    self.step(step, StepStatus::Skipped, Some("Stopped.".into()));
                    return Ending::new(SetupOutcome::Cancelled, "Stopped.", None);
                }
                SetupError::Unreachable(_) => (
                    SetupOutcome::Unreachable,
                    "The camera did not answer".into(),
                    format!("The {label} camera did not answer at this address."),
                    Some("Check the address, and that the camera is on and on this network."),
                ),
                SetupError::NotThisBrand(_) => (
                    SetupOutcome::NotThisBrand,
                    format!("This does not answer like a {label} camera"),
                    format!("This camera does not answer like a {label} camera, so nothing was changed."),
                    Some(manual_hint(self.kind)),
                ),
                SetupError::Refused | SetupError::NoClearAnswer(_) | SetupError::HeldBack => {
                    let tally = self.budget.tally();
                    let outcome = if tally.refused() > 0 {
                        SetupOutcome::CredentialsRejected
                    } else {
                        SetupOutcome::SignInUnconfirmed
                    };
                    let detail = if tally.refused() > 0 {
                        "The camera refused the username and password"
                    } else if tally.held_back {
                        "Not sent again, so the camera does not lock the account"
                    } else {
                        "No clear answer after the password was sent"
                    };
                    (
                        outcome,
                        detail.into(),
                        budget::refused_message(&tally, self.budget.max()),
                        Some(sign_in_hint(self.kind)),
                    )
                }
                SetupError::EncryptionUnavailable => (
                    SetupOutcome::EncryptionUnavailable,
                    "The camera's HTTPS port did not answer; nothing was sent".into(),
                    "The camera's encrypted web port (HTTPS) did not answer, so the password was not sent."
                        .into(),
                    Some("Tick 'Allow sending the password unencrypted' to sign in over plain HTTP on this network, or turn RTSP on in the Reolink app (Settings → Network → Advanced → Server Settings)."),
                ),
                SetupError::Unsupported(why) => (
                    SetupOutcome::Unsupported,
                    format!("Not offered by this camera ({why})"),
                    format!("This {label} camera does not offer to turn RTSP on this way."),
                    Some(manual_hint(self.kind)),
                ),
                SetupError::ChangeFailed(why) => (
                    SetupOutcome::ChangeFailed,
                    format!("The camera did not take the change ({why})"),
                    format!("The {label} camera did not take the change."),
                    Some(manual_hint(self.kind)),
                ),
                SetupError::Invalid(why) => (
                    SetupOutcome::Failed,
                    format!("The camera's answer could not be read ({why})"),
                    format!("The {label} camera's answer could not be read, so nothing more was changed."),
                    Some(manual_hint(self.kind)),
                ),
            };
        self.update(|job| {
            job.steps
                .set(step, StepStatus::Failed, Some(detail.clone()));
            if let Some(hint) = hint {
                job.steps
                    .set_with_hint(step, StepStatus::Failed, detail, hint.to_owned());
            }
        });
        Ending::new(outcome, message, hint)
    }

    /// Wait for the RTSP port to accept a connection, up to `wait`.
    async fn wait_for_rtsp(&self, port: u16, wait: Duration, changed: bool) -> Ending {
        self.step(
            "wait",
            StepStatus::Running,
            Some(format!("Port {port}, up to {} seconds", wait.as_secs())),
        );
        self.update(|job| job.rtsp_port = Some(port));
        let until = tokio::time::Instant::now() + wait;
        let addr = SocketAddr::from((self.ip, port));
        loop {
            if self.cancel.is_cancelled() {
                self.step("wait", StepStatus::Skipped, Some("Stopped.".into()));
                return Ending::new(SetupOutcome::Cancelled, "Stopped.", None);
            }
            let attempt = tokio::time::timeout(
                self.config.limits.connect.min(self.config.poll * 2),
                tokio::net::TcpStream::connect(addr),
            );
            if matches!(attempt.await, Ok(Ok(_))) {
                self.step(
                    "wait",
                    StepStatus::Ok,
                    Some(format!("RTSP answers on port {port}")),
                );
                self.update(|job| job.rtsp_ready = true);
                let label = self.kind.label();
                return if changed {
                    Ending::new(
                        SetupOutcome::Enabled,
                        format!("RTSP is on. Loading the {label} camera's streams…"),
                        None,
                    )
                } else {
                    Ending::new(
                        SetupOutcome::AlreadyEnabled,
                        format!("RTSP was already on. Loading the {label} camera's streams…"),
                        None,
                    )
                };
            }
            if tokio::time::Instant::now() >= until {
                break;
            }
            tokio::select! {
                () = self.cancel.cancelled() => {}
                () = tokio::time::sleep(self.config.poll) => {}
            }
        }
        self.update(|job| {
            job.steps.set_with_hint(
                "wait",
                StepStatus::Warning,
                format!("Port {port} did not open within {} seconds", wait.as_secs()),
                "Some cameras take a minute to start RTSP after the change; Load Streams again shortly, or restart the camera.",
            );
        });
        Ending::new(
            SetupOutcome::EnabledNotReady,
            "The setting was changed, but the camera's RTSP port did not open yet. Load Streams again in a minute.",
            Some("Some cameras need a minute, or a restart, before RTSP starts."),
        )
    }

    async fn reolink(&self) -> Ending {
        self.step("connect", StepStatus::Running, None);
        let connected = self
            .guarded(reolink::Reolink::connect(
                self.ip,
                self.config.reolink,
                self.allow_http,
                self.config.limits,
            ))
            .await;
        let mut api = match connected {
            Ok(api) => api,
            Err(error) => return self.failed("connect", error),
        };
        let over = match api.scheme() {
            reolink::Scheme::Https => format!("Over HTTPS (port {})", self.config.reolink.https),
            reolink::Scheme::Http => format!(
                "Over plain HTTP (port {}): the password is not encrypted",
                self.config.reolink.http
            ),
        };
        self.step("connect", StepStatus::Ok, Some(over));
        self.step("sign_in", StepStatus::Running, None);
        if let Err(error) = self
            .guarded(api.login(&self.credentials, &self.budget))
            .await
        {
            return self.failed("sign_in", error);
        }
        self.step("sign_in", StepStatus::Ok, Some("Signed in".into()));
        let ending = self.reolink_signed_in(&api).await;
        // Best effort, bounded; the session ends by itself anyway.
        let _ = tokio::time::timeout(self.config.limits.reply, api.logout()).await;
        ending
    }

    async fn reolink_signed_in(&self, api: &reolink::Reolink) -> Ending {
        self.step("read", StepStatus::Running, None);
        let settings = match self.guarded(api.net_port()).await {
            Ok(settings) => settings,
            Err(error) => return self.failed("read", error),
        };
        let port = reolink::rtsp_port(&settings);
        let onvif = reolink::onvif_port(&settings);
        self.step(
            "read",
            StepStatus::Ok,
            Some(format!(
                "RTSP port {port}, ONVIF port {onvif}; other settings are kept as they are"
            )),
        );
        self.step("enable", StepStatus::Running, None);
        let changed = match reolink::with_rtsp_and_onvif_on(&settings) {
            None => {
                self.step(
                    "enable",
                    StepStatus::Ok,
                    Some("RTSP and ONVIF were already on".into()),
                );
                false
            }
            Some(updated) => {
                if let Err(error) = self.guarded(api.set_net_port(&updated)).await {
                    return self.failed("enable", error);
                }
                self.step(
                    "enable",
                    StepStatus::Ok,
                    Some("RTSP and ONVIF turned on; nothing else changed".into()),
                );
                true
            }
        };
        self.wait_for_rtsp(port, self.config.reolink_wait, changed)
            .await
    }

    async fn ezviz(&self) -> Ending {
        let addr = SocketAddr::from((self.ip, self.config.ezviz_port));
        self.step("connect", StepStatus::Running, None);
        let reached = tokio::select! {
            () = self.cancel.cancelled() => Err(SetupError::Cancelled),
            open = tokio::time::timeout(self.config.limits.connect, tokio::net::TcpStream::connect(addr)) => {
                match open {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(e)) => Err(SetupError::Unreachable(e.kind().to_string())),
                    Err(_) => Err(SetupError::Unreachable("no answer in time".into())),
                }
            }
        };
        if let Err(error) = reached {
            return self.failed("connect", error);
        }
        self.step(
            "connect",
            StepStatus::Ok,
            Some(format!("Port {} answers", self.config.ezviz_port)),
        );
        self.step("sign_in", StepStatus::Running, None);
        let limits = self.config.limits;
        let session = match self
            .guarded(ezviz::login(addr, &self.credentials, &self.budget, limits))
            .await
        {
            Ok(session) => session,
            Err(error) => return self.failed("sign_in", error),
        };
        let signed_in = match session.serial() {
            "" => "Signed in".to_owned(),
            serial => format!("Signed in to {serial}"),
        };
        self.step("sign_in", StepStatus::Ok, Some(signed_in));
        self.step("read", StepStatus::Running, None);
        let current = match self
            .guarded(ezviz::services_switch(addr, &session, limits))
            .await
        {
            Ok(current) => current,
            Err(error) => return self.failed("read", error),
        };
        let updated = match ezviz::with_rtsp_on(&current) {
            Ok(updated) => updated,
            Err(error) => return self.failed("read", error),
        };
        self.step(
            "read",
            StepStatus::Ok,
            Some("Read; other switches are kept as they are".into()),
        );
        self.step("enable", StepStatus::Running, None);
        let changed = match updated {
            None => {
                self.step("enable", StepStatus::Ok, Some("RTSP was already on".into()));
                false
            }
            Some(body) => {
                let reply = match self
                    .guarded(ezviz::set_services_switch(addr, &session, &body, limits))
                    .await
                {
                    Ok(reply) => reply,
                    Err(error) => return self.failed("enable", error),
                };
                if !ezviz::put_accepted(&reply) {
                    // Read it back before calling it a failure.
                    let confirmed = self
                        .guarded(ezviz::services_switch(addr, &session, limits))
                        .await
                        .is_ok_and(|now| ezviz::rtsp_is_on(&now));
                    if !confirmed {
                        return self.failed(
                            "enable",
                            SetupError::ChangeFailed("it did not confirm the change".into()),
                        );
                    }
                }
                self.step(
                    "enable",
                    StepStatus::Ok,
                    Some("RTSP turned on; nothing else changed".into()),
                );
                true
            }
        };
        self.wait_for_rtsp(self.config.rtsp_port, self.config.ezviz_wait, changed)
            .await
    }
}

/// Stops the job when nobody polled it for `idle`, or at `deadline`.
async fn watch(
    inner: Arc<Mutex<Inner>>,
    id: String,
    cancel: CancellationToken,
    finished: CancellationToken,
    idle: Duration,
    deadline: Duration,
) {
    let until = tokio::time::Instant::now() + deadline;
    let tick = (idle / 4).clamp(Duration::from_millis(20), Duration::from_millis(250));
    loop {
        let stop = tokio::select! {
            () = finished.cancelled() => return,
            () = cancel.cancelled() => return,
            () = tokio::time::sleep_until(until) => Some(StopReason::Deadline),
            () = tokio::time::sleep(tick) => {
                let guard = lock(&inner);
                let idle_too_long = guard
                    .setups
                    .get(&id)
                    .is_none_or(|job| job.last_poll.elapsed() > idle);
                idle_too_long.then_some(StopReason::Abandoned)
            }
        };
        if let Some(reason) = stop {
            if let Some(job) = lock(&inner).setups.get_mut(&id) {
                job.stop.get_or_insert(reason);
            }
            tracing::info!(setup_id = %id, reason = ?reason, "Camera setup stopping");
            cancel.cancel();
            return;
        }
    }
}

#[cfg(test)]
mod tests;
