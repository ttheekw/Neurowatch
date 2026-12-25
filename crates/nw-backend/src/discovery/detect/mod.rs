//! Finding a typed-in camera's streams from its address and credentials.
//!
//! ONVIF first: when the camera answers ONVIF on one of the usual HTTP ports
//! (or the typed one), its own profiles are used and no RTSP request is
//! made. Otherwise the usual RTSP ports are checked (an `OPTIONS` that an
//! RTSP server answers), and on each one that answers, the usual stream paths
//! of camera makers are asked with `DESCRIBE`, the maker the camera names
//! first. The first path that answers with video is the main stream; its
//! maker's grid stream is asked next.
//!
//! Lockout safety: one sign-in budget ([`budget::AuthBudget`]) covers both
//! stages. Every request that carries the password (each SOAP attempt, each
//! `DESCRIBE` answer, re-sent ones included) is counted before it is sent,
//! until the camera has accepted the password over that service; at
//! [`DetectConfig::max_auth_failures`] nothing more is sent. The ONVIF stage
//! may spend all but one of it, so RTSP keeps a try (ONVIF may have its own
//! users). Paths are asked one at a time until RTSP accepted the password.
//! What a check spent is remembered per address for ten minutes, and one
//! address is checked by one check at a time. Everything is bounded: the
//! number of `DESCRIBE`s, how many run at once, each step's time and the
//! whole check's. A check nobody polls for a while stops by itself.
//!
//! Credentials stay in the job and the candidate cache, as for `profiles`;
//! statuses, messages and logs never carry them. Stream URLs carry no
//! credentials and are pinned to the camera's address and port.
//!
//! While it runs, a check reports its steps (reachability, the maker, ONVIF,
//! RTSP ports, stream addresses, audio and PTZ) for the dialog to show. When
//! no RTSP port answers, a short look at the camera's other ports
//! (`setup::brands::probe`, no credentials) names its maker where it can, so
//! the dialog can give that maker's help and, for Reolink and EZVIZ, offer to
//! turn RTSP on (`setup`, only when the operator asks).

pub(crate) mod budget;
pub(crate) mod pairing;
pub(crate) mod rtsp_client;
pub(crate) mod sdp;
pub(crate) mod templates;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nw_core::camera::CameraConfig;
use nw_core::camera_discovery::{DiscoveryCandidate, StreamChoice};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::onvif::{self, Credentials, MediaProfile, OnvifError};
use super::progress::{Step, StepStatus, Steps};
use super::rtsp::RtspDevice;
use super::setup::brands::{self, Fingerprint, Known, ProbePorts};
use super::setup::common::Limits;
use super::{
    fetch_onvif_streams, locate, lock, opaque_id, present, prune as prune_all, resolve,
    stream_choice, suggested_streams, CachedStream, Candidate, DiscoveryError, DiscoveryService,
    Fetched, Inner, Origin, Reach, Result, CACHE_TTL,
};
use budget::{AuthBudget, Service, Tally};
use pairing::{Found, Role};
use rtsp_client::{Describe, PortCheck, SignIn, Timeouts};
use templates::Brand;

/// Checks running at the same time on one recorder.
const MAX_RUNNING: usize = 2;
/// Finished checks kept for their status.
const MAX_FINISHED: usize = 8;
/// A port whose camera stops answering this many times in a row is left.
const MAX_SILENT_PER_PORT: u32 = 3;
/// Web ports: a typed one is the ONVIF port, never asked over RTSP.
const HTTP_PORTS: &[u16] = &[80, 443];

/// What the operator typed.
#[derive(Clone)]
pub struct DetectRequest {
    pub address: String,
    pub port: Option<u16>,
    pub credentials: Option<Credentials>,
    pub from_portal: bool,
}

/// Never shows the password (nor the username).
impl std::fmt::Debug for DetectRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetectRequest")
            .field("address", &self.address)
            .field("port", &self.port)
            .field(
                "credentials",
                &self.credentials.as_ref().map(|_| "<redacted>"),
            )
            .field("from_portal", &self.from_portal)
            .finish()
    }
}

/// Ports, time limits and budgets. Tests use loopback ports and short times.
#[derive(Debug, Clone)]
pub(crate) struct DetectConfig {
    pub onvif_ports: Vec<u16>,
    pub rtsp_ports: Vec<u16>,
    pub port_connect: Duration,
    /// For the whole ONVIF stage.
    pub onvif_budget: Duration,
    pub rtsp: Timeouts,
    /// `DESCRIBE`s at the same time once the credentials were accepted.
    pub concurrency: usize,
    /// Requests carrying the password the camera may not accept, across
    /// ONVIF and RTSP (and the checks of the last ten minutes), before
    /// nothing more is sent.
    pub max_auth_failures: u32,
    pub max_describes: u32,
    pub deadline: Duration,
    /// Without a status poll for this long (the dialog closed), it stops.
    pub idle_abandon: Duration,
    /// Where to look for the maker when no RTSP port answers; none: no look.
    pub brand_probe: Option<ProbePorts>,
    pub probe_limits: Limits,
}

impl DetectConfig {
    pub(crate) fn real() -> Self {
        Self {
            onvif_ports: onvif::FALLBACK_PORTS.to_vec(),
            rtsp_ports: vec![554, 8554, 5544, 10554, 5554],
            port_connect: Duration::from_millis(700),
            onvif_budget: Duration::from_secs(12),
            rtsp: Timeouts {
                connect: Duration::from_secs(1),
                reply: Duration::from_millis(2500),
            },
            concurrency: 4,
            max_auth_failures: 2,
            max_describes: 60,
            deadline: Duration::from_secs(40),
            idle_abandon: Duration::from_secs(15),
            brand_probe: Some(ProbePorts::REAL),
            probe_limits: Limits {
                connect: Duration::from_millis(700),
                reply: Duration::from_millis(1500),
            },
        }
    }
}

/// The steps a check reports, in order.
fn plan() -> Steps {
    Steps::new(&[
        ("reach", "Checking the camera answers at this address"),
        ("identify", "Identifying the camera's brand"),
        ("onvif", "Asking over ONVIF"),
        ("rtsp_ports", "Checking RTSP ports"),
        ("rtsp_paths", "Trying main and grid stream addresses"),
        ("media", "Checking audio and PTZ"),
    ])
}

/// NeuroWatch can turn this camera's RTSP on with its local sign-in
/// (`camera.setup.start`), if the operator asks.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct AutoEnable {
    /// `reolink` or `ezviz`.
    pub brand: &'static str,
    pub label: &'static str,
    /// The camera named its maker, or its API answered; else only its ports
    /// look like that maker's.
    pub confirmed: bool,
    /// How the maker was identified, in plain words.
    pub how: String,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DetectStage {
    Onvif,
    Ports,
    Paths,
    Finished,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DetectOutcome {
    Found,
    CredentialsRejected,
    /// The password got no clear answer (the camera stopped answering, or
    /// answered with an error) until the sign-in budget was spent.
    SignInUnconfirmed,
    CredentialsNeeded,
    PasswordTextNeeded,
    /// The camera asks for a sign-in NeuroWatch cannot answer.
    UnsupportedSignIn,
    NoRtspPort,
    NoStreamFound,
    Unreachable,
    Cancelled,
    TimedOut,
}

/// A check as a UI sees it. Never carries credentials.
#[derive(Debug, Serialize, Clone)]
pub struct DetectStatus {
    pub detect_id: String,
    /// `running` or `done`.
    pub status: &'static str,
    pub stage: DetectStage,
    pub done: u32,
    pub total: u32,
    pub message: String,
    pub outcome: Option<DetectOutcome>,
    /// `onvif` or `rtsp`, when streams were found.
    pub method: Option<&'static str>,
    pub brand: Option<String>,
    pub open_ports: Vec<u16>,
    /// The ONVIF device service, when it gave its streams or accepted the
    /// password (never one that refused it).
    pub onvif_device_url: Option<String>,
    /// ONVIF did not accept the password (it refused it, or it was not sent
    /// again): the camera should not be set up to use ONVIF with it.
    pub onvif_rejected: bool,
    /// Requests carrying the password the camera did not accept, this
    /// check and the checks of the last ten minutes with the same password.
    pub sign_ins_unaccepted: u32,
    pub candidate: Option<DiscoveryCandidate>,
    pub streams: Vec<StreamChoice>,
    pub main_stream_id: Option<String>,
    pub sub_stream_id: Option<String>,
    /// What the check did so far, step by step.
    pub steps: Vec<Step>,
    /// The maker identified, as a key of the desktop's brand help.
    pub brand_id: Option<&'static str>,
    /// Offered when no RTSP port answered on a camera whose RTSP NeuroWatch
    /// can turn on.
    pub auto_enable: Option<AutoEnable>,
    /// The main stream's sound, when found.
    pub audio_codec: Option<String>,
    pub audio_sample_rate: Option<u32>,
    /// From the camera's ONVIF profiles; unknown when found without ONVIF.
    pub ptz_supported: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Cancelled,
    Abandoned,
    Deadline,
}

/// One check in the registry.
pub(super) struct DetectJob {
    id: String,
    /// The camera's address: one check per address at a time.
    ip: Ipv4Addr,
    running: bool,
    stage: DetectStage,
    done: u32,
    total: u32,
    message: String,
    outcome: Option<DetectOutcome>,
    method: Option<&'static str>,
    brand: Option<String>,
    open_ports: Vec<u16>,
    onvif_device_url: Option<String>,
    onvif_rejected: bool,
    candidate_id: Option<String>,
    main_stream_id: Option<String>,
    sub_stream_id: Option<String>,
    /// Shared by the ONVIF and RTSP stages.
    budget: Arc<AuthBudget>,
    cancel: CancellationToken,
    stop: Option<StopReason>,
    last_poll: Instant,
    started: Instant,
    steps: Steps,
    brand_id: Option<&'static str>,
    auto_enable: Option<AutoEnable>,
    ptz: Option<bool>,
}

impl DetectJob {
    /// Still checking `ip` (a setup of that camera waits for it).
    pub(crate) fn is_running_for(&self, ip: Ipv4Addr) -> bool {
        self.running && self.ip == ip
    }
}

/// Drop finished checks that are old, or too many.
pub(super) fn prune(inner: &mut Inner) {
    let now = Instant::now();
    inner
        .detects
        .retain(|_, job| job.running || now.duration_since(job.started) < CACHE_TTL);
    let mut finished: Vec<(Instant, String)> = inner
        .detects
        .values()
        .filter(|job| !job.running)
        .map(|job| (job.started, job.id.clone()))
        .collect();
    finished.sort();
    let excess = finished.len().saturating_sub(MAX_FINISHED);
    for (_, id) in finished.into_iter().take(excess) {
        inner.detects.remove(&id);
    }
}

impl DiscoveryService {
    /// Start finding the streams of a typed-in camera. Returns at once; poll
    /// [`Self::detect_status`].
    pub async fn detect_start(
        &self,
        request: DetectRequest,
        cameras: &[CameraConfig],
    ) -> Result<DetectStatus> {
        let ip = resolve(&request.address, request.from_portal, self.allow_loopback).await?;
        let credentials = request.credentials.filter(|c| !c.username.is_empty());
        let detect_id = opaque_id();
        let cancel = CancellationToken::new();
        let max = self.detect.max_auth_failures;
        let (budget, key, earlier_at) = {
            let mut inner = self.lock();
            prune_all(&mut inner);
            if inner.detects.values().any(|job| job.is_running_for(ip))
                || super::setup::running_for(&inner, ip)
            {
                return Err(DiscoveryError(
                    "This camera is already being checked; wait for that check to finish.".into(),
                ));
            }
            if inner.detects.values().filter(|job| job.running).count() >= MAX_RUNNING {
                return Err(DiscoveryError(
                    "Another camera is being checked; wait for it to finish.".into(),
                ));
            }
            let key = inner.sign_ins.key(credentials.as_ref());
            let earlier = inner.sign_ins.recall(ip, key);
            let budget = Arc::new(AuthBudget::new(max, earlier.map(|r| r.tally)));
            let now = Instant::now();
            let spent = budget.tally();
            // The same password was not accepted lately, as often as the
            // budget allows: it is not sent again.
            let refused_lately = credentials.is_some() && spent.sent() >= max;
            let mut job = DetectJob {
                id: detect_id.clone(),
                ip,
                running: true,
                stage: DetectStage::Onvif,
                done: 0,
                total: 0,
                message: "Checking ONVIF…".into(),
                outcome: None,
                method: None,
                brand: None,
                open_ports: Vec::new(),
                onvif_device_url: None,
                onvif_rejected: false,
                candidate_id: None,
                main_stream_id: None,
                sub_stream_id: None,
                budget: Arc::clone(&budget),
                cancel: cancel.clone(),
                stop: None,
                last_poll: now,
                started: now,
                steps: plan(),
                brand_id: None,
                auto_enable: None,
                ptz: None,
            };
            job.steps.set("reach", StepStatus::Running, None);
            if refused_lately {
                let held = Tally {
                    held_back: true,
                    ..spent
                };
                job.running = false;
                job.stage = DetectStage::Finished;
                job.outcome = Some(if held.refused() > 0 {
                    DetectOutcome::CredentialsRejected
                } else {
                    DetectOutcome::SignInUnconfirmed
                });
                job.message = budget::refused_message(&held, max);
                job.steps.set_with_hint(
                    "onvif",
                    StepStatus::Failed,
                    "The password was not sent again, so the camera does not lock the account",
                    "Check the username and password; another password starts afresh.",
                );
                job.steps.settle(StepStatus::Skipped, "Not started.");
                inner.detects.insert(detect_id.clone(), job);
                drop(inner);
                tracing::info!(
                    detect_id = %detect_id,
                    "Camera stream detection not started: the password was not accepted lately"
                );
                return self.detect_status(&detect_id, cameras);
            }
            inner.detects.insert(detect_id.clone(), job);
            (budget, key, earlier.map(|r| r.at))
        };
        tracing::info!(detect_id = %detect_id, "Camera stream detection started");
        let job = Job {
            inner: Arc::clone(&self.inner),
            id: detect_id.clone(),
            ip,
            port: request.port.filter(|p| *p > 0),
            credentials,
            budget,
            sign_in_key: key,
            earlier_at,
            ws_discovery: self.ports.ws_discovery,
            config: self.detect.clone(),
            cancel,
        };
        tokio::spawn(job.run());
        self.detect_status(&detect_id, cameras)
    }

    /// A check's progress or result; also tells it someone is still waiting.
    pub fn detect_status(&self, detect_id: &str, cameras: &[CameraConfig]) -> Result<DetectStatus> {
        let mut inner = self.lock();
        prune_all(&mut inner);
        let inner = &mut *inner;
        let Some(job) = inner.detects.get_mut(detect_id) else {
            return Err(DiscoveryError(
                "That camera check has expired. Load the streams again.".into(),
            ));
        };
        job.last_poll = Instant::now();
        let candidate = job
            .candidate_id
            .as_ref()
            .and_then(|id| inner.candidates.get(id));
        let main = candidate.and_then(|c| {
            c.streams
                .iter()
                .find(|s| Some(&s.stream_id) == job.main_stream_id.as_ref())
        });
        Ok(DetectStatus {
            detect_id: job.id.clone(),
            status: if job.running { "running" } else { "done" },
            stage: job.stage,
            done: job.done,
            total: job.total,
            message: job.message.clone(),
            outcome: job.outcome,
            method: job.method,
            brand: job.brand.clone(),
            open_ports: job.open_ports.clone(),
            onvif_device_url: job.onvif_device_url.clone(),
            onvif_rejected: job.onvif_rejected,
            sign_ins_unaccepted: job.budget.tally().sent(),
            candidate: candidate.map(|c| present(c, cameras)),
            streams: candidate
                .map(|c| c.streams.iter().map(|s| stream_choice(s, true)).collect())
                .unwrap_or_default(),
            main_stream_id: candidate.and(job.main_stream_id.clone()),
            sub_stream_id: candidate.and(job.sub_stream_id.clone()),
            steps: job.steps.list(),
            brand_id: job.brand_id,
            auto_enable: job.auto_enable.clone(),
            audio_codec: main.and_then(|s| s.profile.audio_codec.clone()),
            audio_sample_rate: main.and_then(|s| s.profile.audio_sample_rate),
            ptz_supported: candidate.and(job.ptz),
        })
    }

    /// Stop a check; it ends at its next step.
    pub fn detect_cancel(&self, detect_id: &str) -> Result<()> {
        let mut inner = self.lock();
        match inner.detects.get_mut(detect_id) {
            Some(job) => {
                if job.running && job.stop.is_none() {
                    job.stop = Some(StopReason::Cancelled);
                }
                job.cancel.cancel();
                Ok(())
            }
            None => Err(DiscoveryError("That camera check has expired.".into())),
        }
    }

    /// A service whose detection tries only `rtsp_ports` on loopback, with
    /// short time limits (for tests elsewhere in the crate).
    #[cfg(test)]
    pub(crate) fn for_detect_test(rtsp_ports: Vec<u16>) -> Self {
        let free = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map_or(9, |a| a.port());
        Self::for_test(free).with_detect_config(DetectConfig {
            onvif_ports: vec![free],
            rtsp_ports,
            port_connect: Duration::from_millis(200),
            onvif_budget: Duration::from_secs(5),
            rtsp: Timeouts {
                connect: Duration::from_millis(300),
                reply: Duration::from_millis(300),
            },
            concurrency: 4,
            max_auth_failures: 2,
            max_describes: 60,
            deadline: Duration::from_secs(8),
            idle_abandon: Duration::from_secs(5),
            brand_probe: None,
            probe_limits: Limits {
                connect: Duration::from_millis(200),
                reply: Duration::from_millis(300),
            },
        })
    }

    #[cfg(test)]
    pub(crate) fn with_detect_config(mut self, config: DetectConfig) -> Self {
        self.detect = config;
        self
    }

    /// Requests carrying the password the camera did not accept.
    #[cfg(test)]
    pub(crate) fn detect_auth_failures(&self, detect_id: &str) -> Option<u32> {
        self.lock()
            .detects
            .get(detect_id)
            .map(|j| j.budget.tally().sent())
    }

    /// Make what checks of `ip` spent older (as if `by` had passed).
    #[cfg(test)]
    pub(crate) fn age_sign_ins_for_test(&self, ip: Ipv4Addr, by: Duration) {
        self.lock().sign_ins.age_for_test(ip, by);
    }
}

/// How a check ended, before its stop reason is applied.
struct Ending {
    outcome: DetectOutcome,
    message: String,
    method: Option<&'static str>,
    candidate: Option<Candidate>,
    main: Option<String>,
    sub: Option<String>,
}

impl Ending {
    fn plain(outcome: DetectOutcome, message: impl Into<String>) -> Self {
        Self {
            outcome,
            message: message.into(),
            method: None,
            candidate: None,
            main: None,
            sub: None,
        }
    }
}

/// Everything the spawned check needs: no reference to the service, no
/// lock held across an await.
struct Job {
    inner: Arc<Mutex<Inner>>,
    id: String,
    ip: Ipv4Addr,
    port: Option<u16>,
    credentials: Option<Credentials>,
    /// Shared by both stages; also in the registry's job.
    budget: Arc<AuthBudget>,
    /// The keyed hash of the credentials, to remember what this check spent.
    sign_in_key: Option<u64>,
    /// When the checks before this one last sent the password unaccepted.
    earlier_at: Option<Instant>,
    ws_discovery: u16,
    config: DetectConfig,
    cancel: CancellationToken,
}

/// What the ONVIF stage learned when it found no streams.
#[derive(Default)]
struct OnvifLeads {
    any_port_open: bool,
    /// The ONVIF ports that accepted a connection.
    open_ports: Vec<u16>,
    /// The ONVIF device service answered (with or without the password).
    answered: bool,
    /// ONVIF did not accept the password (refused, or not sent: budget).
    rejected: bool,
    needs_credentials: bool,
    brand_hint: Option<String>,
    candidate: Option<Box<Candidate>>,
}

/// The RTSP paths stage's running totals.
struct PathsState {
    describes: u32,
    total: u32,
}

/// What stopped the paths stage early.
enum PathsStop {
    /// The sign-in budget is spent: nothing more carries the password.
    SignInSpent,
    NeedsCredentials,
    NeedsPasswordText,
    Unsupported,
    Cancelled,
}

impl Job {
    fn update(&self, change: impl FnOnce(&mut DetectJob)) {
        if let Some(job) = lock(&self.inner).detects.get_mut(&self.id) {
            change(job);
        }
    }

    fn progress(&self, stage: DetectStage, done: u32, total: u32, message: String) {
        self.update(|job| {
            job.stage = stage;
            job.done = done;
            job.total = total;
            job.message = message;
        });
    }

    fn steps(&self, change: impl FnOnce(&mut Steps)) {
        self.update(|job| change(&mut job.steps));
    }

    fn step(&self, id: &str, status: StepStatus, detail: Option<String>) {
        self.steps(|steps| steps.set(id, status, detail));
    }

    /// The maker is known: the identify step says so (once).
    fn identified(&self, brand: &'static brands::Brand, how: &str) {
        let detail = format!("{} ({how})", brand.label);
        self.update(|job| {
            if job.brand_id.is_none() {
                job.brand_id = Some(brand.id);
                job.steps.set("identify", StepStatus::Ok, Some(detail));
            }
        });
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
        let ending = self.detect().await;
        finished.cancel();
        let _ = watchdog.await;
        self.finish(ending);
    }

    fn finish(&self, mut ending: Ending) {
        let mut guard = lock(&self.inner);
        let inner = &mut *guard;
        let stop = inner.detects.get(&self.id).and_then(|job| job.stop);
        let found_main = ending.candidate.is_some() && ending.main.is_some();
        match stop {
            Some(StopReason::Cancelled | StopReason::Abandoned) => {
                ending = Ending::plain(DetectOutcome::Cancelled, "Stopped.");
            }
            Some(StopReason::Deadline) if !found_main => {
                ending = Ending::plain(
                    DetectOutcome::TimedOut,
                    "The camera took too long to answer. Check the address, or enter the stream URL under Stream URLs.",
                );
            }
            _ => {}
        }
        inner.sign_ins.record(
            self.ip,
            self.sign_in_key,
            self.budget.tally(),
            self.earlier_at,
            ending.outcome == DetectOutcome::Found,
        );
        let candidate_id = ending.candidate.map(|candidate| {
            let id = candidate.id.clone();
            inner.candidates.insert(id.clone(), candidate);
            id
        });
        let media = candidate_id
            .as_ref()
            .and_then(|id| inner.candidates.get(id))
            .map(|candidate| {
                let main = candidate
                    .streams
                    .iter()
                    .find(|s| Some(&s.stream_id) == ending.main.as_ref());
                (
                    media_summary(main.map(|s| &s.profile), candidate.ptz),
                    candidate.ptz,
                )
            });
        if let Some(job) = inner.detects.get_mut(&self.id) {
            job.running = false;
            job.stage = DetectStage::Finished;
            match (&media, ending.outcome) {
                (Some((summary, ptz)), DetectOutcome::Found) => {
                    job.ptz = *ptz;
                    job.steps
                        .set("media", StepStatus::Ok, Some(summary.clone()));
                }
                _ => job.steps.set("media", StepStatus::Skipped, None),
            }
            if job.brand_id.is_none() && job.steps.status("identify") != Some(StepStatus::Warning) {
                job.steps.set(
                    "identify",
                    StepStatus::Skipped,
                    Some("The camera did not name its maker".into()),
                );
            }
            let (running_as, why) = match ending.outcome {
                DetectOutcome::Cancelled => (StepStatus::Skipped, "Stopped."),
                DetectOutcome::TimedOut => (StepStatus::Failed, "The camera took too long."),
                _ => (StepStatus::Skipped, "Not needed."),
            };
            job.steps.settle(running_as, why);
            if ending.outcome != DetectOutcome::NoRtspPort {
                job.auto_enable = None;
            }
            job.outcome = Some(ending.outcome);
            job.message = ending.message;
            job.method = ending.method;
            job.candidate_id = candidate_id;
            job.main_stream_id = ending.main;
            job.sub_stream_id = ending.sub;
            tracing::info!(
                detect_id = %self.id,
                outcome = ?ending.outcome,
                method = ?ending.method,
                brand = ?job.brand,
                sign_ins_unaccepted = self.budget.tally().sent(),
                "Camera stream detection finished"
            );
        }
    }

    async fn detect(&self) -> Ending {
        let leads = match self.onvif_stage().await {
            Ok(found) => return found,
            Err(leads) => leads,
        };
        if self.cancel.is_cancelled() {
            return Ending::plain(DetectOutcome::Cancelled, "Stopped.");
        }
        self.rtsp_stages(leads).await
    }

    /// Ports in the order to try: the typed one first, then the list, each once.
    fn ports_with_typed(&self, list: &[u16], max: usize) -> Vec<u16> {
        let mut ports: Vec<u16> = self.port.into_iter().collect();
        for port in list {
            if !ports.contains(port) {
                ports.push(*port);
            }
        }
        ports.truncate(max);
        ports
    }

    /// The RTSP ports in the order to try. A typed web port (80, 443) is the
    /// ONVIF port: it is not asked over RTSP.
    fn rtsp_ports(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self
            .port
            .filter(|p| !HTTP_PORTS.contains(p))
            .into_iter()
            .collect();
        for port in &self.config.rtsp_ports {
            if !ports.contains(port) {
                ports.push(*port);
            }
        }
        ports.truncate(7);
        ports
    }

    fn stop_ending(&self, stop: PathsStop) -> Ending {
        match stop {
            PathsStop::SignInSpent => self.sign_in_ending(),
            PathsStop::NeedsCredentials => Ending::plain(
                DetectOutcome::CredentialsNeeded,
                "The camera asks for a username and password.",
            ),
            PathsStop::NeedsPasswordText => Ending::plain(
                DetectOutcome::PasswordTextNeeded,
                "This camera only accepts a password sent unencrypted.",
            ),
            PathsStop::Unsupported => Ending::plain(
                DetectOutcome::UnsupportedSignIn,
                "The camera asks for a kind of sign-in NeuroWatch cannot answer. Enter the stream URL under Stream URLs.",
            ),
            PathsStop::Cancelled => Ending::plain(DetectOutcome::Cancelled, "Stopped."),
        }
    }

    /// Why the check stopped on the password, in plain words.
    fn sign_in_ending(&self) -> Ending {
        let tally = self.budget.tally();
        let outcome = if tally.refused() > 0 {
            DetectOutcome::CredentialsRejected
        } else {
            DetectOutcome::SignInUnconfirmed
        };
        Ending::plain(outcome, budget::refused_message(&tally, self.budget.max()))
    }

    async fn onvif_stage(&self) -> std::result::Result<Ending, OnvifLeads> {
        let mut leads = OnvifLeads::default();
        let ports = self.ports_with_typed(&self.config.onvif_ports, 8);
        self.progress(DetectStage::Onvif, 0, 0, "Checking ONVIF…".into());
        let label = format!("Asking over ONVIF (ports {})", port_list(&ports));
        self.steps(|steps| {
            steps.relabel("onvif", label);
            steps.set("onvif", StepStatus::Running, None);
        });
        let open = open_ports(self.ip, &ports, self.config.port_connect, &self.cancel).await;
        tracing::info!(detect_id = %self.id, stage = "onvif", open = ?open, "Camera stream detection");
        if open.is_empty() {
            self.step(
                "onvif",
                StepStatus::Warning,
                Some("No ONVIF port answered".into()),
            );
            return Err(leads);
        }
        leads.any_port_open = true;
        leads.open_ports = open.clone();
        self.step(
            "reach",
            StepStatus::Ok,
            Some(format!("Answers on port {}", port_list(&open))),
        );
        let ask = async {
            let candidate = locate(self.ws_discovery, self.ip, self.port, Some(&open)).await;
            if !candidate.onvif_answered {
                return (candidate, None);
            }
            // ONVIF leaves one sign-in for RTSP: a camera may keep other
            // users for ONVIF.
            let stage_limit = self.budget.max().saturating_sub(1);
            let streams = fetch_onvif_streams(
                &candidate,
                self.credentials.as_ref(),
                Arc::clone(&self.budget),
                stage_limit,
            )
            .await;
            (candidate, Some(streams))
        };
        let asked = tokio::select! {
            () = self.cancel.cancelled() => None,
            asked = tokio::time::timeout(self.config.onvif_budget, ask) => asked.ok(),
        };
        let Some((mut candidate, streams)) = asked else {
            self.step(
                "onvif",
                StepStatus::Warning,
                Some("ONVIF did not answer in time".into()),
            );
            return Err(leads);
        };
        leads.brand_hint = candidate.info.manufacturer.clone();
        leads.answered = candidate.onvif_answered;
        if let Some(brand) = leads.brand_hint.as_deref().and_then(brands::identify) {
            self.identified(brand, "named over ONVIF");
        }
        // Only a device service that gave the streams (with the password, or
        // without one) is kept for the camera: one that refused the password
        // would be asked with it again and again (snapshots, events, PTZ).
        let device_url = (candidate.onvif_answered && matches!(streams, Some(Ok(_))))
            .then(|| candidate.device_urls.first().cloned())
            .flatten();
        self.update(|job| job.onvif_device_url = device_url);
        match streams {
            Some(Ok(Fetched { info, streams, ptz })) if !streams.is_empty() => {
                if info != onvif::DeviceInfo::default() {
                    candidate.info = info;
                }
                let found = format!("Found {} stream(s) over ONVIF", streams.len());
                candidate.streams = streams;
                candidate.ptz = ptz;
                candidate.credentials = self.credentials.clone();
                candidate.reach = Reach::Ready;
                candidate.expires = Instant::now() + CACHE_TTL;
                let (main, sub) = suggested_streams(&candidate.streams);
                let brand = candidate.info.manufacturer.clone();
                if let Some(known) = brand.as_deref().and_then(brands::identify) {
                    self.identified(known, "named over ONVIF");
                }
                self.update(|job| {
                    job.brand = brand;
                    job.steps.set("onvif", StepStatus::Ok, Some(found));
                    let not_needed = Some("Not needed: ONVIF gave the streams".to_owned());
                    job.steps
                        .set("rtsp_ports", StepStatus::Skipped, not_needed.clone());
                    job.steps.set("rtsp_paths", StepStatus::Skipped, not_needed);
                    job.steps.set("media", StepStatus::Running, None);
                });
                return Ok(Ending {
                    outcome: DetectOutcome::Found,
                    message: "Found over ONVIF. Check the streams, then add the camera.".into(),
                    method: Some("onvif"),
                    candidate: Some(candidate),
                    main,
                    sub,
                });
            }
            Some(Err(OnvifError::Unauthorized)) => {
                if self.credentials.is_some() {
                    leads.rejected = true;
                    self.update(|job| {
                        job.onvif_rejected = true;
                        job.steps.set_with_hint(
                            "onvif",
                            StepStatus::Failed,
                            "ONVIF did not accept the username and password",
                            "Check the username and password. Some cameras keep separate ONVIF users; the RTSP addresses are tried next.",
                        );
                    });
                } else {
                    leads.needs_credentials = true;
                    self.steps(|steps| {
                        steps.set_with_hint(
                            "onvif",
                            StepStatus::Warning,
                            "ONVIF asks for a username and password",
                            "Enter the camera's username and password, then Load Streams again.",
                        );
                    });
                }
            }
            Some(Err(OnvifError::Disabled)) => self.step(
                "onvif",
                StepStatus::Warning,
                Some("ONVIF is turned off on this camera".into()),
            ),
            Some(_) => self.step(
                "onvif",
                StepStatus::Warning,
                Some("ONVIF answered but gave no streams".into()),
            ),
            None => self.step(
                "onvif",
                StepStatus::Warning,
                Some(format!(
                    "No ONVIF service answered on port {}",
                    port_list(&open)
                )),
            ),
        }
        leads.candidate = Some(Box::new(candidate));
        Err(leads)
    }

    async fn rtsp_stages(&self, leads: OnvifLeads) -> Ending {
        let ports = self.rtsp_ports();
        let total = u32::try_from(ports.len()).unwrap_or(u32::MAX);
        self.progress(
            DetectStage::Ports,
            0,
            total,
            format!("Checking RTSP ports ({})…", port_list(&ports)),
        );
        let label = format!("Checking RTSP ports ({})", port_list(&ports));
        self.steps(|steps| {
            steps.relabel("rtsp_ports", label);
            steps.set("rtsp_ports", StepStatus::Running, None);
        });
        let checks = check_ports(self.ip, &ports, &self.config.rtsp, &self.cancel).await;
        if self.cancel.is_cancelled() {
            return Ending::plain(DetectOutcome::Cancelled, "Stopped.");
        }
        let any_open = leads.any_port_open
            || checks
                .iter()
                .any(|(_, check)| matches!(check, PortCheck::Rtsp { .. } | PortCheck::Open));
        let rtsp: Vec<(u16, Option<String>)> = checks
            .into_iter()
            .filter_map(|(port, check)| match check {
                PortCheck::Rtsp { server } => Some((port, server)),
                _ => None,
            })
            .collect();
        let open: Vec<u16> = rtsp.iter().map(|(port, _)| *port).collect();
        let hint = leads.brand_hint.clone().or_else(|| {
            rtsp.iter()
                .filter_map(|(_, server)| server.clone())
                .find(|server| {
                    templates::BRANDS
                        .iter()
                        .any(|b| templates::names(b, server))
                })
        });
        let open_for_job = open.clone();
        self.update(|job| {
            job.open_ports = open_for_job;
            job.done = total;
        });
        tracing::info!(detect_id = %self.id, stage = "ports", open = ?open, "Camera stream detection");
        if let Some(brand) = hint.as_deref().and_then(brands::identify) {
            let how = if leads.brand_hint.is_some() {
                "named over ONVIF"
            } else {
                "named by its RTSP server"
            };
            self.identified(brand, how);
        }
        if !open.is_empty() {
            self.step(
                "rtsp_ports",
                StepStatus::Ok,
                Some(format!("RTSP answers on port {}", port_list(&open))),
            );
            self.step(
                "reach",
                StepStatus::Ok,
                Some(format!("Answers on port {}", port_list(&open))),
            );
        }
        if open.is_empty() {
            self.steps(|steps| {
                steps.set_with_hint(
                    "rtsp_ports",
                    StepStatus::Failed,
                    format!("No RTSP port answered (tried {})", port_list(&ports)),
                    "RTSP may be turned off in the camera: turn it on in the camera's app or web page, or enter the stream URL under Stream URLs.",
                );
            });
            let (any_open, fingerprint) =
                self.look_for_maker(any_open, &leads, hint.as_deref()).await;
            if self.cancel.is_cancelled() {
                return Ending::plain(DetectOutcome::Cancelled, "Stopped.");
            }
            if leads.rejected {
                let mut ending = self.sign_in_ending();
                ending.message.push_str(" No RTSP port answered either.");
                return ending;
            }
            if leads.needs_credentials {
                return Ending::plain(
                    DetectOutcome::CredentialsNeeded,
                    "The camera asks for a username and password.",
                );
            }
            return if any_open {
                let offer = fingerprint.as_ref().and_then(|found| {
                    found.brand.setup.map(|kind| AutoEnable {
                        brand: kind.id(),
                        label: kind.label(),
                        confirmed: found.confirmed,
                        how: found.how.clone(),
                    })
                });
                let message = match (&offer, &fingerprint) {
                    (Some(offer), _) => format!(
                        "No RTSP port answered (tried {}). This looks like a {} camera with RTSP turned off: NeuroWatch can turn it on for you, or turn it on in the {} app.",
                        port_list(&ports),
                        offer.label,
                        offer.label
                    ),
                    (None, Some(found)) => format!(
                        "No RTSP port answered (tried {}). This looks like a {} camera: see its tips below, or enter the stream URL under Stream URLs.",
                        port_list(&ports),
                        found.brand.label
                    ),
                    (None, None) => format!(
                        "No RTSP port answered (tried {}). Check the address, or enter the stream URL under Stream URLs.",
                        port_list(&ports)
                    ),
                };
                self.update(|job| job.auto_enable = offer);
                Ending::plain(DetectOutcome::NoRtspPort, message)
            } else {
                self.steps(|steps| {
                    steps.set_with_hint(
                        "reach",
                        StepStatus::Failed,
                        "Nothing answered at this address",
                        "Check the address, and that the camera is on and on this network.",
                    );
                });
                Ending::plain(
                    DetectOutcome::Unreachable,
                    "The camera did not answer at that address. Check the address and that the camera is on.",
                )
            };
        }
        self.paths_stage(&open, &rtsp, hint.as_deref(), leads).await
    }

    async fn paths_stage(
        &self,
        open: &[u16],
        servers: &[(u16, Option<String>)],
        hint: Option<&str>,
        leads: OnvifLeads,
    ) -> Ending {
        let brands = templates::ordered(hint);
        let probes: Vec<(u16, &'static Brand, usize)> = open
            .iter()
            .flat_map(|port| {
                brands.iter().flat_map(move |brand| {
                    (0..brand.pairs.len()).map(move |index| (*port, *brand, index))
                })
            })
            .collect();
        let mut state = PathsState {
            describes: 0,
            total: u32::try_from(probes.len())
                .unwrap_or(u32::MAX)
                .min(self.config.max_describes),
        };
        let mut silent: std::collections::HashMap<u16, u32> = std::collections::HashMap::new();
        let mut next = 0;
        let mut stopped: Option<PathsStop> = None;
        let mut found_main: Option<(u16, &'static Brand, usize, Found)> = None;
        while next < probes.len() && found_main.is_none() && stopped.is_none() {
            if self.cancel.is_cancelled() {
                stopped = Some(PathsStop::Cancelled);
                break;
            }
            let left = self.config.max_describes.saturating_sub(state.describes) as usize;
            // One at a time until RTSP accepted the password.
            let width = if self.budget.is_accepted(Service::Rtsp) {
                self.config.concurrency.max(1)
            } else {
                1
            };
            let wave: Vec<(u16, &'static Brand, usize)> = probes
                .iter()
                .skip(next)
                .filter(|(port, _, _)| silent.get(port).copied().unwrap_or(0) < MAX_SILENT_PER_PORT)
                .take(width.min(left))
                .copied()
                .collect();
            if wave.is_empty() {
                break;
            }
            // Where this wave ends in the probe list (skipped ports included).
            let last = wave.last().copied();
            next = probes
                .iter()
                .position(|p| Some(*p) == last.map(|l| (l.0, l.1, l.2)))
                .map_or(probes.len(), |at| at + 1);
            if let Some((port, brand, _)) = wave.first() {
                let message = trying(brand, *port, state.describes + 1, state.total);
                self.step(
                    "rtsp_paths",
                    StepStatus::Running,
                    Some(message.trim_end_matches('…').to_owned()),
                );
                self.progress(DetectStage::Paths, state.describes, state.total, message);
            }
            let mut set = tokio::task::JoinSet::new();
            for (order, (port, brand, index)) in wave.iter().copied().enumerate() {
                let path = brand.pairs.get(index).map(|p| p.main).unwrap_or_default();
                let args = self.describe_args();
                set.spawn(async move {
                    let reply = args.describe(port, path).await;
                    (order, port, brand, index, reply)
                });
            }
            let mut replies = Vec::with_capacity(wave.len());
            while let Some(joined) = set.join_next().await {
                if let Ok(reply) = joined {
                    replies.push(reply);
                }
            }
            replies.sort_by_key(|(order, ..)| *order);
            for (_, port, brand, index, reply) in replies {
                state.describes += 1;
                match reply.outcome {
                    Describe::Ok { sdp } => {
                        silent.insert(port, 0);
                        if found_main.is_none() {
                            let path = brand.pairs.get(index).map(|p| p.main).unwrap_or_default();
                            found_main = Some((
                                port,
                                brand,
                                index,
                                Found {
                                    brand: brand.id,
                                    port,
                                    path,
                                    pair_main: path,
                                    role: Role::Main,
                                    info: sdp,
                                },
                            ));
                        }
                    }
                    Describe::NotFound | Describe::NotRtsp | Describe::Rejected { .. } => {
                        silent.insert(port, 0);
                    }
                    Describe::Timeout | Describe::Closed => {
                        *silent.entry(port).or_insert(0) += 1;
                    }
                    Describe::NeedsCredentials => {
                        stopped.get_or_insert(PathsStop::NeedsCredentials);
                    }
                    Describe::NeedsPasswordText => {
                        stopped.get_or_insert(PathsStop::NeedsPasswordText);
                    }
                    Describe::Unsupported => {
                        stopped.get_or_insert(PathsStop::Unsupported);
                    }
                    Describe::HeldBack => {
                        stopped.get_or_insert(PathsStop::SignInSpent);
                    }
                    Describe::Cancelled => {
                        stopped.get_or_insert(PathsStop::Cancelled);
                    }
                }
                if reply.sent_credentials && self.budget.is_spent(Service::Rtsp) {
                    stopped.get_or_insert(PathsStop::SignInSpent);
                }
            }
            let done = state.describes;
            self.update(|job| job.done = done.min(job.total));
            if state.describes >= self.config.max_describes {
                break;
            }
        }
        tracing::info!(
            detect_id = %self.id,
            stage = "paths",
            describes = state.describes,
            sign_ins_unaccepted = self.budget.tally().sent(),
            "Camera stream detection"
        );
        if let Some(stop) = stopped.filter(|_| found_main.is_none()) {
            let ending = self.stop_ending(stop);
            self.paths_failed(&ending);
            return ending;
        }
        let Some((port, brand, index, main)) = found_main else {
            if leads.rejected && !self.budget.is_accepted(Service::Rtsp) {
                // ONVIF refused the password; RTSP found nothing without it.
                let ending = self.sign_in_ending();
                self.paths_failed(&ending);
                return ending;
            }
            self.steps(|steps| {
                steps.set_with_hint(
                    "rtsp_paths",
                    StepStatus::Failed,
                    format!("None of the usual stream addresses answered on port {}", port_list(open)),
                    "Find the stream address in the camera's manual or web page and enter it under Stream URLs.",
                );
            });
            return Ending::plain(
                DetectOutcome::NoStreamFound,
                format!(
                    "RTSP answers on port {}, but none of the usual stream addresses worked. Enter the stream URL under Stream URLs.",
                    port_list(open)
                ),
            );
        };
        self.update(|job| job.brand = Some(brand.label.to_owned()));
        if let Some(known) = brands::identify(brand.label) {
            self.identified(known, "its stream addresses answered");
        }
        let found = self.companions(port, brand, index, main, &mut state).await;
        let ending = self.found(port, brand, found, servers, leads);
        let detail = if ending.sub.is_some() {
            format!(
                "Main and grid stream found ({} addresses on port {port})",
                label(brand)
            )
        } else {
            format!(
                "Main stream found, no separate grid stream ({} addresses on port {port})",
                label(brand)
            )
        };
        self.steps(|steps| {
            steps.set("rtsp_paths", StepStatus::Ok, Some(detail));
            steps.set("media", StepStatus::Running, None);
        });
        ending
    }

    /// The paths step ends with the reason the check stopped.
    fn paths_failed(&self, ending: &Ending) {
        let status = match ending.outcome {
            DetectOutcome::Cancelled => StepStatus::Skipped,
            DetectOutcome::CredentialsNeeded | DetectOutcome::PasswordTextNeeded => {
                StepStatus::Warning
            }
            _ => StepStatus::Failed,
        };
        let message = ending.message.clone();
        self.step("rtsp_paths", status, Some(message));
    }

    /// No RTSP port answered: look at the camera's other ports for its maker
    /// (no credentials, bounded). Returns whether any port of the camera
    /// answered, and the maker if one was found.
    async fn look_for_maker(
        &self,
        any_open: bool,
        leads: &OnvifLeads,
        hint: Option<&str>,
    ) -> (bool, Option<Fingerprint>) {
        let names: Vec<&str> = hint.into_iter().collect();
        let mut known = Known {
            names,
            rtsp_open: false,
            onvif_answered: leads.answered,
        };
        let mut evidence = brands::Evidence {
            tapo_open: leads.open_ports.contains(&2020),
            ..brands::Evidence::default()
        };
        if let Some(ports) = self.config.brand_probe {
            self.step(
                "identify",
                StepStatus::Running,
                Some("Looking at the camera's other ports".into()),
            );
            let looked =
                brands::probe(self.ip, ports, self.config.probe_limits, &self.cancel).await;
            evidence = brands::Evidence {
                tapo_open: looked.tapo_open || evidence.tapo_open,
                ..looked
            };
        }
        known.names.retain(|name| !name.trim().is_empty());
        let found = brands::fingerprint(&known, &evidence);
        let opened = any_open
            || evidence.http_open
            || evidence.https_open
            || evidence.ezviz_open
            || evidence.tapo_open;
        match &found {
            Some(found) if found.confirmed => self.identified(found.brand, &found.how),
            Some(found) => {
                let detail = format!("Probably {} ({})", found.brand.label, found.how);
                let id = found.brand.id;
                self.update(|job| {
                    job.brand_id.get_or_insert(id);
                    job.steps.set("identify", StepStatus::Warning, Some(detail));
                });
            }
            None => {
                self.update(|job| {
                    if job.brand_id.is_none() {
                        job.steps.set_with_hint(
                            "identify",
                            StepStatus::Warning,
                            "Not identified",
                            "Pick the camera's brand below for its sign-in and RTSP tips.",
                        );
                    }
                });
            }
        }
        (opened, found)
    }

    fn describe_args(&self) -> DescribeArgs {
        let allow_password_text = self
            .credentials
            .as_ref()
            .is_some_and(|c| c.allow_password_text)
            || crate::camera_auth::password_text_everywhere();
        DescribeArgs {
            ip: self.ip,
            credentials: self.credentials.clone(),
            allow_password_text,
            budget: Arc::clone(&self.budget),
            timeouts: self.config.rtsp,
            cancel: self.cancel.clone(),
        }
    }

    /// The grid stream of the main stream's pair, and the brand's other
    /// streams (more sensors), asked together.
    async fn companions(
        &self,
        port: u16,
        brand: &'static Brand,
        index: usize,
        main: Found,
        state: &mut PathsState,
    ) -> Vec<Found> {
        let pair_main = main.path;
        let mut asks: Vec<(&'static str, Role)> = Vec::new();
        if let Some(sub) = brand.pairs.get(index).and_then(|p| p.sub) {
            asks.push((sub, Role::Sub));
        }
        asks.extend(brand.extras.iter().map(|path| (*path, Role::Extra)));
        let left = self.config.max_describes.saturating_sub(state.describes) as usize;
        asks.truncate(left);
        let mut found = vec![main];
        if asks.is_empty() || self.cancel.is_cancelled() {
            return found;
        }
        self.progress(
            DetectStage::Paths,
            state.describes,
            state.total,
            format!(
                "Found the main stream; checking the {} grid stream on port {port}…",
                label(brand)
            ),
        );
        let mut replies = Vec::new();
        if self.budget.is_accepted(Service::Rtsp) {
            // The password is known good: a few at once.
            let permits = Arc::new(tokio::sync::Semaphore::new(self.config.concurrency.max(1)));
            let mut set = tokio::task::JoinSet::new();
            for (order, (path, role)) in asks.into_iter().enumerate() {
                let args = self.describe_args();
                let permits = Arc::clone(&permits);
                set.spawn(async move {
                    let _permit = permits.acquire_owned().await.ok();
                    let reply = args.describe(port, path).await;
                    (order, path, role, reply)
                });
            }
            while let Some(joined) = set.join_next().await {
                if let Ok(reply) = joined {
                    replies.push(reply);
                }
            }
            replies.sort_by_key(|(order, ..)| *order);
        } else {
            // Not yet accepted over RTSP (the main stream needed no
            // password): one at a time, each counted, until the budget ends.
            for (order, (path, role)) in asks.into_iter().enumerate() {
                if self.cancel.is_cancelled() {
                    break;
                }
                let reply = self.describe_args().describe(port, path).await;
                let spent = reply.outcome == Describe::HeldBack
                    || (reply.sent_credentials && self.budget.is_spent(Service::Rtsp));
                replies.push((order, path, role, reply));
                if spent {
                    break;
                }
            }
        }
        for (_, path, role, reply) in replies {
            state.describes += 1;
            if let Describe::Ok { sdp } = reply.outcome {
                found.push(Found {
                    brand: brand.id,
                    port,
                    path,
                    pair_main: if role == Role::Sub { pair_main } else { path },
                    role,
                    info: sdp,
                });
            }
        }
        found
    }

    /// The verified streams as a candidate ready to add.
    fn found(
        &self,
        port: u16,
        brand: &'static Brand,
        found: Vec<Found>,
        servers: &[(u16, Option<String>)],
        leads: OnvifLeads,
    ) -> Ending {
        let found = pairing::dedup(found);
        let (main_at, sub_at) = pairing::pair(&found);
        let streams: Vec<CachedStream> = found
            .iter()
            .enumerate()
            .map(|(at, stream)| CachedStream {
                stream_id: format!("s{}", at + 1),
                profile: MediaProfile {
                    token: format!("rtsp:{}:{}", stream.brand, stream.path),
                    name: stream_name(stream.role, brand),
                    width: stream.info.width,
                    height: stream.info.height,
                    encoding: stream.info.codec.clone(),
                    audio_codec: stream.info.audio_codec.clone(),
                    audio_sample_rate: stream.info.audio_sample_rate,
                },
                url: format!("rtsp://{}:{}{}", self.ip, stream.port, stream.path),
            })
            .collect();
        let id_at = |at: Option<usize>| {
            at.and_then(|at| streams.get(at))
                .map(|s| s.stream_id.clone())
        };
        let (main, sub) = (id_at(main_at), id_at(sub_at));
        let server = servers
            .iter()
            .find(|(p, _)| *p == port)
            .and_then(|(_, server)| server.clone());
        let mut candidate = match leads.candidate {
            Some(onvif) => *onvif,
            None => super::new_candidate(opaque_id(), self.ip, super::blank_probe(), Vec::new()),
        };
        candidate.id = opaque_id();
        candidate.origin = Origin::Rtsp;
        candidate.reach = Reach::Ready;
        candidate.streams = streams;
        candidate.credentials = self.credentials.clone();
        candidate.expires = Instant::now() + CACHE_TTL;
        if candidate.info.manufacturer.is_none() && brand.id != "generic" {
            candidate.info.manufacturer = Some(brand.label.to_owned());
        }
        candidate.rtsp = Some(RtspDevice {
            address: self.ip,
            port,
            server,
        });
        Ending {
            outcome: DetectOutcome::Found,
            message: format!(
                "Found over RTSP ({} addresses on port {port}). Check the streams, then add the camera.",
                label(brand)
            ),
            method: Some("rtsp"),
            candidate: Some(candidate),
            main,
            sub,
        }
    }
}

fn label(brand: &Brand) -> &'static str {
    if brand.id == "generic" {
        "common"
    } else {
        brand.label
    }
}

fn stream_name(role: Role, brand: &Brand) -> String {
    let kind = match role {
        Role::Main => "Main stream",
        Role::Sub => "Sub stream",
        Role::Extra => "Other stream",
    };
    format!("{kind} ({} address)", label(brand))
}

fn trying(brand: &Brand, port: u16, at: u32, total: u32) -> String {
    format!(
        "Trying the usual {} stream addresses on port {port} ({} of {total})…",
        label(brand),
        at.min(total)
    )
}

/// "Audio: AAC, 16 kHz · PTZ: supported", in plain words.
fn media_summary(main: Option<&MediaProfile>, ptz: Option<bool>) -> String {
    let audio = match main.and_then(|p| p.audio_codec.as_deref()) {
        Some(codec) => match main.and_then(|p| p.audio_sample_rate) {
            Some(rate) if rate % 1000 == 0 => format!("Audio: {codec}, {} kHz", rate / 1000),
            Some(rate) => format!("Audio: {codec}, {:.1} kHz", f64::from(rate) / 1000.0),
            None => format!("Audio: {codec}"),
        },
        None => "No audio track".to_owned(),
    };
    let ptz = match ptz {
        Some(true) => "PTZ: supported",
        Some(false) => "PTZ: not supported",
        None => "PTZ: unknown (no ONVIF)",
    };
    format!("{audio} · {ptz}")
}

fn port_list(ports: &[u16]) -> String {
    ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a spawned `DESCRIBE` needs, owned.
struct DescribeArgs {
    ip: Ipv4Addr,
    credentials: Option<Credentials>,
    allow_password_text: bool,
    budget: Arc<AuthBudget>,
    timeouts: Timeouts,
    cancel: CancellationToken,
}

impl DescribeArgs {
    async fn describe(&self, port: u16, path: &str) -> rtsp_client::Reply {
        let sign_in = SignIn {
            credentials: self.credentials.as_ref(),
            allow_password_text: self.allow_password_text,
            budget: Some(&self.budget),
        };
        rtsp_client::describe(self.ip, port, path, sign_in, &self.timeouts, &self.cancel).await
    }
}

/// The ports of `ports` that accept a TCP connection.
async fn open_ports(
    ip: Ipv4Addr,
    ports: &[u16],
    limit: Duration,
    cancel: &CancellationToken,
) -> Vec<u16> {
    let mut set = tokio::task::JoinSet::new();
    for (order, port) in ports.iter().copied().enumerate() {
        let cancel = cancel.clone();
        set.spawn(async move {
            let connect = tokio::net::TcpStream::connect(SocketAddr::from((ip, port)));
            let open = tokio::select! {
                () = cancel.cancelled() => false,
                result = tokio::time::timeout(limit, connect) => matches!(result, Ok(Ok(_))),
            };
            (order, port, open)
        });
    }
    let mut open = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok((order, port, true)) = joined {
            open.push((order, port));
        }
    }
    open.sort_unstable();
    open.into_iter().map(|(_, port)| port).collect()
}

/// `OPTIONS` on every port at once, in the ports' order.
async fn check_ports(
    ip: Ipv4Addr,
    ports: &[u16],
    timeouts: &Timeouts,
    cancel: &CancellationToken,
) -> Vec<(u16, PortCheck)> {
    let mut set = tokio::task::JoinSet::new();
    for (order, port) in ports.iter().copied().enumerate() {
        let (timeouts, cancel) = (*timeouts, cancel.clone());
        set.spawn(async move {
            (
                order,
                port,
                rtsp_client::options(ip, port, &timeouts, &cancel).await,
            )
        });
    }
    let mut checks = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(check) = joined {
            checks.push(check);
        }
    }
    checks.sort_by_key(|(order, ..)| *order);
    checks
        .into_iter()
        .map(|(_, port, check)| (port, check))
        .collect()
}

/// Stops the check when nobody polled it for `idle`, or at `deadline`.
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
                    .detects
                    .get(&id)
                    .is_none_or(|job| job.last_poll.elapsed() > idle);
                idle_too_long.then_some(StopReason::Abandoned)
            }
        };
        if let Some(reason) = stop {
            if let Some(job) = lock(&inner).detects.get_mut(&id) {
                job.stop.get_or_insert(reason);
            }
            tracing::info!(detect_id = %id, reason = ?reason, "Camera stream detection stopping");
            cancel.cancel();
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
