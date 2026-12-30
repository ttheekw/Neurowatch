//! Cloud Backup on the recorder: the cameras the portal says have a plan are
//! copied in real time to a backup ingest, encrypted here first.
//!
//! Every [`CHECK_INTERVAL`] the portal is asked which cameras have a plan
//! (`link::backup`). For each, a capture thread subscribes to the camera's
//! shared connection ([`SubscriberPolicy::cloud_backup`]: no new camera
//! connection, nothing decoded) and pushes its video, Annex-B, into a
//! `nw_backup_client` sealed track. The client seals it on this recorder
//! (fragmented MP4 in NWSEAL2 objects) to the public key the portal's ticket
//! names for the camera, and only then sends it, keeps what is unconfirmed
//! (the outage folder, sealed too), reconnects and renews. Without a valid
//! key nothing of the camera is backed up and its problem says so
//! ([`nw_backup_client::NO_KEY`]); a backup server that does not take sealed
//! footage gets nothing ([`nw_backup_client::NEEDS_UPDATE`]).
//!
//! Main is used when it fits the plan, else the sub stream. The plan's frame
//! rate is checked here, before sealing (the backup server cannot see inside
//! the objects): a faster stream is not backed up and says why. With sound
//! in the plan, the camera's sound goes into the same objects: AAC as it is,
//! other sound converted to AAC (`backup_sound`).
//!
//! A ticket names how each stream was when its plan was priced
//! (`CameraGrant::priced`); a stream that sends clearly more for
//! [`CHANGED_AFTER`] (bitrate, frame rate, size, H.265 → H.264) is still
//! backed up, and is reported (`CameraReport::stream_changed`, the
//! `backup_stream_changed` event) until it is back or priced again.
//!
//! A plan may back up only event clips (`CameraGrant::mode`
//! [`BackupMode::Events`]): the capture then follows the camera's motion and
//! detection events and sends only the clips around them, with their pre-
//! and post-roll ([`super::backup_events`]). A continuous plan (every ticket
//! without a mode) is copied as before: no pre-roll buffer, no events
//! followed. A renewed ticket can switch a camera between the two without
//! restarting its capture.
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nw_backup_client::{
    fmp4::AudioConfig, AssignFuture, Assigner, Assignment, Backup, Config as ClientConfig,
    SealKeyPolicy, SealedTrack, SealedTrackSpec,
};
use nw_backup_protocol::{
    frame::{flags, MediaKind, MediaUnit},
    limits::{Limits, Meter},
    messages::{Codec, TrackFormat, TrackKind},
    ticket::{self, BackupMode, CameraGrant, PricedStream, SeenStream},
};
use nw_core::encoded::VideoCodec;
use nw_core::event::{EventNotice, EventPhase, EventRecord};
use serde::Serialize;
use tokio::sync::{broadcast, watch, RwLock};

use super::approvals::Approvals;
use super::backup_events::{ClipSettings, EventGate, Output};
use super::backup_sound::{SoundFrame, SoundPath};
use super::link::backup::{parse_backup_reply, BackupAssignment};
use super::link::services::BACKUP_SERVICE;
use super::link::{CloudError, CloudNode, LinkPhase};
use crate::app_state::AppState;
use crate::streams::{annexb::AnnexB, Delivery, Media, Phase, SubscriberPolicy, Unit};

/// How often the portal is asked which cameras have a plan.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// After the portal says it offers no backup (an older portal).
const UNSUPPORTED_PAUSE: Duration = Duration::from_secs(300);
/// Status is refreshed this often.
const STATUS_INTERVAL: Duration = Duration::from_secs(2);
/// An assignment fetched for the plan check is handed to the client if it
/// asks within this long, instead of asking the portal again.
const FRESH: Duration = Duration::from_secs(15);
/// Per backed-up camera: units held in memory, then in the outage folder.
const MEMORY_PER_TRACK: usize = 32 * 1024 * 1024;
const DISK_PER_TRACK: u64 = 2 * 1024 * 1024 * 1024;

/// `<data_local_dir>/neurowatch/backup-outage` (a temporary folder in tests).
pub fn default_outage_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("nw-backup-outage-{}", std::process::id()));
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("neurowatch")
        .join("backup-outage")
}

/// What the backup loop needs from the backend.
#[derive(Clone)]
pub struct BackupSource {
    pub state: Arc<RwLock<AppState>>,
    /// Unconfirmed units during an outage.
    pub outage_dir: PathBuf,
    pub status: Arc<BackupStatus>,
    /// The key an owner approved: the only one footage is sealed to.
    pub approvals: Arc<Approvals>,
}

/// A camera not backed up for this long is failing (an event, a red symbol);
/// shorter troubles (a reconnect, a brief backlog) are not.
pub const FAIL_AFTER: Duration = Duration::from_secs(90);
/// Footage waiting to be confirmed longer than this is a backup not keeping up.
const BEHIND_FAILS_MS: i64 = 120_000;
/// A stream sending more than its plan was priced for this long is changed
/// (the bitrate is already a minute's average; a brief burst is not).
pub const CHANGED_AFTER: Duration = Duration::from_secs(300);

/// The latest status, for `cloud.backup_status`, `system.status` and the
/// recorder's health events.
#[derive(Default)]
pub struct BackupStatus {
    report: Mutex<StatusReport>,
    /// When each camera's current trouble began.
    troubled: Mutex<HashMap<String, std::time::Instant>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct StatusReport {
    /// "off", "connecting", "connected" or "retrying".
    pub state: String,
    /// Why it is off or not connected, in plain words.
    pub problem: Option<String>,
    pub ingest: Option<String>,
    pub transport: Option<String>,
    pub cameras: Vec<CameraReport>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CameraReport {
    pub camera_id: String,
    /// "main" or "sub".
    pub stream: String,
    /// Why it is not being backed up, if it is not.
    pub problem: Option<String>,
    pub unconfirmed_units: usize,
    pub disk_bytes: u64,
    /// How far the confirmed footage is behind now.
    pub behind_ms: i64,
    /// Not backed up for [`FAIL_AFTER`] or longer, and why.
    pub failing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trouble: Option<String>,
    /// The stream sends more than its plan was priced for (still backed up), and how.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_changed: Option<String>,
    /// Something to know that is not a problem: the camera's backup key
    /// changed (old and new fingerprints), or unencrypted outage footage of
    /// an earlier version was deleted unsent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// What of the camera is backed up: all of it (left out), or event clips.
    #[serde(skip_serializing_if = "BackupMode::is_continuous")]
    pub mode: BackupMode,
    /// Event clips: seconds kept before and after each event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_roll_s: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_roll_s: Option<u32>,
    /// A trip the owner set in the portal, going on now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trip: Option<TripReport>,
}

/// A trip named in a camera's grant (the owner is away).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TripReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// When it ends (ms since the Unix epoch), if set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ends_at_ms: Option<i64>,
}

/// Longest trip name shown.
const TRIP_NAME_CHARS: usize = 80;

impl TripReport {
    /// The trip a grant names, cleaned for showing (`None`: no trip).
    fn of(grant: &CameraGrant) -> Option<Self> {
        let name = grant
            .trip_name
            .as_deref()
            .map(|name| {
                name.chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect::<String>()
                    .trim()
                    .chars()
                    .take(TRIP_NAME_CHARS)
                    .collect::<String>()
            })
            .filter(|name| !name.is_empty());
        if name.is_none() && grant.trip_ends_at_ms.is_none() {
            return None;
        }
        Some(Self {
            name,
            ends_at_ms: grant.trip_ends_at_ms,
        })
    }

    /// Still going on at `now_ms` (a trip without an end is).
    fn going_on(&self, now_ms: i64) -> bool {
        self.ends_at_ms.is_none_or(|end| end > now_ms)
    }
}

/// Which backed-up streams have sent more than they were priced for, and
/// since when: a change counts once it lasted [`CHANGED_AFTER`].
#[derive(Default)]
struct ChangeWatch {
    since: HashMap<String, Instant>,
    shown: HashMap<String, String>,
}

impl ChangeWatch {
    /// `seen`: each backed-up camera's changes now (empty: none).
    fn observe(&mut self, seen: Vec<(String, Vec<String>)>, now: Instant) {
        let mut since = HashMap::new();
        let mut shown = HashMap::new();
        for (camera, changes) in seen {
            if changes.is_empty() {
                continue;
            }
            let began = self.since.get(&camera).copied().unwrap_or(now);
            since.insert(camera.clone(), began);
            if now.saturating_duration_since(began) >= CHANGED_AFTER {
                shown.insert(camera, changed_text(&changes));
            }
        }
        self.since = since;
        self.shown = shown;
    }

    fn changed(&self, camera: &str) -> Option<String> {
        self.shown.get(camera).cloned()
    }
}

fn changed_text(changes: &[String]) -> String {
    format!(
        "The stream now sends more than its backup was priced for: {}. It is still backed up; \
         set the camera back, or start its backup again in NeuroWatch Cloud to price it as it is.",
        changes.join(", ")
    )
}

/// What is wrong with a camera's backup now, if anything.
fn trouble(report: &StatusReport, camera: &CameraReport) -> Option<String> {
    if let Some(problem) = &camera.problem {
        return Some(problem.clone());
    }
    if report.state != "connected" {
        return Some(match &report.problem {
            Some(problem) => format!("Not connected to the backup server: {problem}"),
            None => "Not connected to the backup server.".to_owned(),
        });
    }
    (camera.behind_ms > BEHIND_FAILS_MS).then(|| {
        format!(
            "Footage is {} min behind: the internet upload is too slow for this camera's stream.",
            camera.behind_ms / 60_000
        )
    })
}

impl BackupStatus {
    pub fn report(&self) -> StatusReport {
        let report = self.report.lock().map(|r| r.clone()).unwrap_or_default();
        if report.state.is_empty() {
            return StatusReport {
                state: "off".into(),
                problem: Some("Cloud Backup has not started.".into()),
                ..StatusReport::default()
            };
        }
        report
    }

    fn set(&self, report: StatusReport) {
        self.set_at(report, std::time::Instant::now());
    }

    /// Record `report`, marking each camera troubled since [`FAIL_AFTER`]
    /// or longer as failing.
    fn set_at(&self, mut report: StatusReport, now: std::time::Instant) {
        if let Ok(mut troubled) = self.troubled.lock() {
            let mut seen = HashMap::new();
            let reasons: Vec<_> = report
                .cameras
                .iter()
                .map(|camera| trouble(&report, camera))
                .collect();
            for (camera, why) in report.cameras.iter_mut().zip(reasons) {
                if let Some(why) = why {
                    let since = troubled.get(&camera.camera_id).copied().unwrap_or(now);
                    seen.insert(camera.camera_id.clone(), since);
                    camera.failing = now.saturating_duration_since(since) >= FAIL_AFTER;
                    camera.trouble = Some(why);
                }
            }
            *troubled = seen;
        }
        if let Ok(mut current) = self.report.lock() {
            *current = report;
        }
    }
}

/// The portal, for the client: assignments, the plan check's if recent.
struct PortalAssigner {
    node: CloudNode,
    cached: Mutex<Option<(Instant, BackupAssignment)>>,
}

impl PortalAssigner {
    fn remember(&self, assignment: BackupAssignment) {
        if let Ok(mut cached) = self.cached.lock() {
            *cached = Some((Instant::now(), assignment));
        }
    }
}

impl Assigner for PortalAssigner {
    fn assign(&self) -> AssignFuture<'_> {
        Box::pin(async move {
            let recent = self
                .cached
                .lock()
                .ok()
                .and_then(|mut cached| cached.take())
                .filter(|(at, _)| at.elapsed() < FRESH)
                .map(|(_, assignment)| assignment);
            let assignment = match recent {
                Some(assignment) => assignment,
                None => fetch(&self.node)
                    .await?
                    .ok_or_else(|| "No camera has a backup plan.".to_owned())?,
            };
            Ok(Assignment {
                ticket: assignment.ticket,
                server_name: assignment.ingest.name,
                quic: assignment.ingest.quic,
                tcp: assignment.ingest.tcp,
                instance_key: assignment.ingest.public_key,
            })
        })
    }
}

/// The assignment: from the portal, or (debug builds) from the file
/// `NW_BACKUP_DEV_ASSIGNMENT` names, in the portal's reply format.
async fn fetch(node: &CloudNode) -> Result<Option<BackupAssignment>, String> {
    if let Some(path) = dev_assignment_file() {
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let reply: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        return parse_backup_reply(&reply).map_err(|e| e.to_string());
    }
    // An older portal has no `service-tickets`: ask the way it understands.
    if let Ok(entries) = node.hosted_services().await {
        return Ok(entries
            .into_iter()
            .find(|entry| entry.service == BACKUP_SERVICE)
            .map(BackupAssignment::from_service));
    }
    node.backup_assignment().await.map_err(|error| match error {
        CloudError::Network(message) if message == "HTTP 404 Not Found" => UNSUPPORTED.to_owned(),
        other => other.to_string(),
    })
}

const UNSUPPORTED: &str = "This cloud does not offer backup yet.";

fn dev_assignment_file() -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var_os("NW_BACKUP_DEV_ASSIGNMENT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

struct Running {
    backup: Arc<Backup>,
    assigner: Arc<PortalAssigner>,
    captures: HashMap<String, Capture>,
    /// Each camera's stream as its plan priced it (tickets that say).
    priced: HashMap<String, PricedStream>,
    changes: ChangeWatch,
    /// Cameras whose unencrypted outage footage (an earlier version's) was
    /// deleted at start, with what to say.
    discarded: HashMap<String, String>,
    /// Each camera's trip, from the newest ticket (grants that name one).
    trips: HashMap<String, TripReport>,
}

/// What to say about unencrypted outage footage an earlier version left,
/// deleted at start (`Backup::discarded`), by camera; logged as well.
fn discarded_notices(backup: &Backup) -> HashMap<String, String> {
    let mut notices = HashMap::new();
    for gone in backup.discarded() {
        tracing::warn!(
            camera = gone.camera_id.as_deref().unwrap_or("unknown"),
            units = gone.deleted.units,
            "Cloud Backup: outage footage an earlier version kept unencrypted was deleted, not sent"
        );
        if let Some(camera) = &gone.camera_id {
            notices.insert(
                camera.clone(),
                "Footage waiting from before this update was deleted, not sent: it was not \
                 encrypted. Backup goes on encrypted."
                    .to_owned(),
            );
        }
    }
    notices
}

pub(crate) async fn run_loop(
    node: CloudNode,
    source: BackupSource,
    mut stop: watch::Receiver<bool>,
) {
    let mut running: Option<Running> = None;
    let mut next_check = tokio::time::Instant::now();
    let mut off: Option<String> = None;
    let mut approved = source.approvals.changes();
    let mut key = source.approvals.backup_key();
    loop {
        // Approved, withdrawn or replaced (also by an unlink or a reset of
        // the device list): the client starts again under the new key.
        let now = source.approvals.backup_key();
        if now != key {
            key = now;
            stop_running(&mut running).await;
            next_check = tokio::time::Instant::now();
        }
        if tokio::time::Instant::now() >= next_check {
            next_check = tokio::time::Instant::now() + CHECK_INTERVAL;
            let linked =
                node.status().phase == LinkPhase::Linked || dev_assignment_file().is_some();
            let checked = if linked {
                fetch(&node).await
            } else {
                Err("Not linked to NeuroWatch Cloud.".into())
            };
            match checked {
                Ok(Some(assignment)) => {
                    off = None;
                    if let Err(problem) = apply(&node, &source, &mut running, assignment) {
                        off = Some(problem);
                    }
                }
                Ok(None) => {
                    off = Some("No camera has a backup plan.".into());
                    stop_running(&mut running).await;
                }
                Err(problem) => {
                    if problem == UNSUPPORTED {
                        next_check = tokio::time::Instant::now() + UNSUPPORTED_PAUSE;
                    }
                    if !linked || problem == UNSUPPORTED {
                        stop_running(&mut running).await;
                        off = Some(problem);
                    } else {
                        // A failed check keeps what runs: the client
                        // reconnects and renews on its own.
                        tracing::warn!(%problem, "Cloud Backup: the plan check failed");
                    }
                }
            }
        }
        if let Some(running) = running.as_mut() {
            let seen = seen_changes(&source.state, running).await;
            running.changes.observe(seen, Instant::now());
        }
        source.status.set(report(&running, off.as_deref()));
        tokio::select! {
            _ = tokio::time::sleep(STATUS_INTERVAL) => {}
            _ = approved.changed() => {}
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
        }
    }
    stop_running(&mut running).await;
}

/// Which key of a ticket footage may be sealed to: the approved one. A
/// development assignment file (debug builds) has no link to approve it on.
fn seal_keys(approvals: &Approvals) -> SealKeyPolicy {
    if dev_assignment_file().is_some() {
        SealKeyPolicy::portal_ticket()
    } else {
        SealKeyPolicy::approved(approvals.backup_key())
    }
}

/// Start or update backing up for an assignment's cameras.
fn apply(
    node: &CloudNode,
    source: &BackupSource,
    running: &mut Option<Running>,
    assignment: BackupAssignment,
) -> Result<(), String> {
    let claims =
        ticket::read_claims(&assignment.ticket).ok_or("The backup ticket could not be read.")?;
    source.approvals.offered_backup_key(
        claims
            .cameras
            .iter()
            .find_map(|grant| grant.seal_key.clone()),
    );
    if running.is_none() {
        let key = node
            .identity_key()
            .ok_or("This recorder has no cloud identity yet.")?;
        let ca = match assignment.ingest.ca_pem.as_deref() {
            Some(pem) => {
                Some(pem_der(pem).ok_or("The backup server's development CA is not PEM.")?)
            }
            None => None,
        };
        let tls = nw_backup_client::tls_config(ca.as_deref())?;
        let assigner = Arc::new(PortalAssigner {
            node: node.shared(),
            cached: Mutex::new(None),
        });
        let backup = Arc::new(Backup::start(
            ClientConfig {
                node_key: key,
                recorder: env!("CARGO_PKG_VERSION").into(),
                tls,
                seal_keys: seal_keys(&source.approvals),
                outage_dir: Some(source.outage_dir.clone()),
                memory_bytes_per_track: MEMORY_PER_TRACK,
                disk_bytes_per_track: DISK_PER_TRACK,
            },
            assigner.clone() as Arc<dyn Assigner>,
        ));
        tracing::info!(cameras = claims.cameras.len(), ingest = %assignment.ingest.name, "Cloud Backup: starting");
        let discarded = discarded_notices(&backup);
        *running = Some(Running {
            backup,
            assigner,
            captures: HashMap::new(),
            priced: HashMap::new(),
            changes: ChangeWatch::default(),
            discarded,
            trips: HashMap::new(),
        });
    }
    let Some(running) = running.as_mut() else {
        return Ok(());
    };
    running.assigner.remember(assignment);
    running.priced = claims
        .cameras
        .iter()
        .filter_map(|grant| Some((grant.camera_id.clone(), grant.priced.clone()?)))
        .collect();
    running.trips = claims
        .cameras
        .iter()
        .filter_map(|grant| Some((grant.camera_id.clone(), TripReport::of(grant)?)))
        .collect();
    // Cameras with a plan get a capture (limits, and event clips or not,
    // follow plan changes); cameras that lost theirs stop.
    for grant in &claims.cameras {
        let clips = ClipSettings::for_grant(grant);
        match running.captures.get(&grant.camera_id) {
            Some(capture) if capture.sound == grant.sound && capture.named == named(grant) => {
                capture.set_limits(grant.limits);
                capture.set_clips(clips);
            }
            existing => {
                // New, sound switched on or off, or another stream: (re)start its capture.
                if existing.is_some() {
                    if let Some(old) = running.captures.remove(&grant.camera_id) {
                        tokio::task::spawn_blocking(move || drop(old));
                    }
                }
                let capture = Capture::start(
                    source.state.clone(),
                    running.backup.clone(),
                    grant.camera_id.clone(),
                    grant.limits,
                    grant.sound,
                    named(grant),
                    clips,
                );
                running.captures.insert(grant.camera_id.clone(), capture);
            }
        }
    }
    let gone: Vec<String> = running
        .captures
        .keys()
        .filter(|id| claims.camera(id).is_none())
        .cloned()
        .collect();
    for id in gone {
        if let Some(capture) = running.captures.remove(&id) {
            tokio::task::spawn_blocking(move || drop(capture));
        }
    }
    Ok(())
}

/// What each priced camera's stream sends more of than its plan was priced
/// for: its size and codec from the capture, its rates as the recorder
/// measures them (`StreamHubs::video_formats`: a minute's average bitrate).
async fn seen_changes(state: &RwLock<AppState>, running: &Running) -> Vec<(String, Vec<String>)> {
    let state = state.read().await;
    running
        .priced
        .iter()
        .filter_map(|(camera_id, priced)| {
            let capture = running.captures.get(camera_id)?.info();
            let camera = state.config.cameras.iter().find(|c| &c.id == camera_id)?;
            let format = state
                .streams
                .video_formats(camera)
                .get(capture.stream)
                .copied();
            let seen = SeenStream {
                width: format.and_then(|f| f.width),
                height: format.and_then(|f| f.height),
                fps: format.and_then(|f| f.fps),
                bitrate_bps: format.and_then(|f| f.video_bps),
                codec: capture.codec,
            };
            Some((camera_id.clone(), priced.changes(&seen)))
        })
        .collect()
}

async fn stop_running(running: &mut Option<Running>) {
    let Some(stopped) = running.take() else {
        return;
    };
    // The client first: it keeps what is unconfirmed in the outage folder
    // for the next start, before the captures' tracks go.
    stopped.backup.stop().await;
    let captures: Vec<Capture> = stopped.captures.into_values().collect();
    let _ = tokio::task::spawn_blocking(move || drop(captures)).await;
    tracing::info!("Cloud Backup: stopped");
}

fn report(running: &Option<Running>, off: Option<&str>) -> StatusReport {
    let Some(running) = running else {
        return StatusReport {
            state: "off".into(),
            problem: off.map(str::to_owned),
            ..StatusReport::default()
        };
    };
    let status = running.backup.status();
    let now_ms = crate::events::now_ms();
    let mut cameras: Vec<CameraReport> = running
        .captures
        .iter()
        .map(|(id, capture)| {
            let info = capture.info();
            let sealed: Vec<_> = status
                .tracks
                .iter()
                .filter(|t| &t.camera_id == id && t.kind == TrackKind::Sealed)
                .collect();
            // The one being sealed now (the rest only finish sending).
            let live = sealed.iter().find(|t| !t.leftover);
            CameraReport {
                camera_id: id.clone(),
                stream: info.stream.into(),
                problem: info
                    .problem
                    .or_else(|| live.and_then(|t| t.refused.clone())),
                unconfirmed_units: sealed.iter().map(|t| t.unconfirmed_units).sum(),
                disk_bytes: sealed.iter().map(|t| t.disk_bytes).sum(),
                behind_ms: sealed.iter().map(|t| t.behind_ms).max().unwrap_or(0),
                failing: false,
                trouble: None,
                stream_changed: running.changes.changed(id),
                notice: live
                    .and_then(|t| t.notice.clone())
                    .or_else(|| running.discarded.get(id).cloned()),
                mode: if info.clips.is_some() {
                    BackupMode::Events
                } else {
                    BackupMode::Continuous
                },
                pre_roll_s: info.clips.map(|clips| clips.pre_roll_s()),
                post_roll_s: info.clips.map(|clips| clips.post_roll_s()),
                trip: running
                    .trips
                    .get(id)
                    .filter(|trip| trip.going_on(now_ms))
                    .cloned(),
            }
        })
        .collect();
    cameras.sort_by(|a, b| a.camera_id.cmp(&b.camera_id));
    StatusReport {
        state: status.state.into(),
        problem: off.map(str::to_owned).or(status.problem),
        ingest: status.ingest,
        transport: status.transport.map(str::to_owned),
        cameras,
    }
}

/// The DER of the first certificate in `pem`.
fn pem_der(pem: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let body: String = pem
        .lines()
        .skip_while(|l| !l.starts_with("-----BEGIN CERTIFICATE-----"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .ok()
        .filter(|d| !d.is_empty())
}

#[derive(Debug, Clone, Default)]
struct CaptureInfo {
    stream: &'static str,
    problem: Option<String>,
    /// The codec being sent (`h264`, `h265`), once known.
    codec: Option<&'static str>,
    /// Event clips, as the plan asks now (`None`: continuous).
    clips: Option<ClipSettings>,
}

/// Whether a capture sends event clips, and with which rolls: set by the
/// plan check, read by the capture thread only when it changed.
struct ClipControl {
    wanted: Mutex<Option<ClipSettings>>,
    changed: AtomicBool,
}

impl ClipControl {
    fn new(clips: Option<ClipSettings>) -> Self {
        Self {
            wanted: Mutex::new(clips),
            // A continuous capture never has anything to set up.
            changed: AtomicBool::new(clips.is_some()),
        }
    }

    fn set(&self, clips: Option<ClipSettings>) {
        if let Ok(mut wanted) = self.wanted.lock() {
            if *wanted != clips {
                *wanted = clips;
                self.changed.store(true, Ordering::Release);
            }
        }
    }

    /// What changed since the last look, if anything (one atomic load when
    /// nothing did).
    fn take_change(&self) -> Option<Option<ClipSettings>> {
        if !self.changed.load(Ordering::Acquire) {
            return None;
        }
        self.changed.store(false, Ordering::Release);
        self.wanted.lock().ok().map(|wanted| *wanted)
    }
}

/// The stream a plan is for, as the capture names it (`None`: an older
/// ticket; the main stream while it fits the limits, else the sub).
fn named(grant: &nw_backup_protocol::ticket::CameraGrant) -> Option<&'static str> {
    match grant.named_stream() {
        Some("main") => Some("main"),
        Some("sub") => Some("sub"),
        _ => None,
    }
}

/// One camera's capture thread.
struct Capture {
    /// Whether this capture copies the camera's sound.
    sound: bool,
    /// The stream the plan is for, if it names one.
    named: Option<&'static str>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    info: Arc<Mutex<CaptureInfo>>,
    limits: Arc<Mutex<Limits>>,
    clips: Arc<ClipControl>,
}

impl Capture {
    #[allow(clippy::too_many_arguments)]
    fn start(
        state: Arc<RwLock<AppState>>,
        backup: Arc<Backup>,
        camera_id: String,
        limits: Limits,
        sound: bool,
        named: Option<&'static str>,
        clips: Option<ClipSettings>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let info = Arc::new(Mutex::new(CaptureInfo {
            stream: named.unwrap_or("main"),
            problem: None,
            codec: None,
            clips,
        }));
        let limits = Arc::new(Mutex::new(limits));
        let clips = Arc::new(ClipControl::new(clips));
        let thread = std::thread::Builder::new()
            .name(format!("backup-{camera_id}"))
            .spawn({
                let (stop, info, limits, clips) =
                    (stop.clone(), info.clone(), limits.clone(), clips.clone());
                move || {
                    capture(
                        &state, &backup, &camera_id, &limits, sound, named, &info, &stop, &clips,
                    )
                }
            })
            .map_err(|error| tracing::error!(%error, "Cloud Backup: no capture thread"))
            .ok();
        Self {
            sound,
            named,
            stop,
            thread,
            info,
            limits,
            clips,
        }
    }

    fn info(&self) -> CaptureInfo {
        self.info.lock().map(|i| i.clone()).unwrap_or_default()
    }

    fn set_limits(&self, limits: Limits) {
        if let Ok(mut current) = self.limits.lock() {
            *current = limits;
        }
    }

    /// Event clips with these rolls, or continuous (`None`): the capture
    /// switches on its next unit, without reconnecting.
    fn set_clips(&self, clips: Option<ClipSettings>) {
        self.clips.set(clips);
        if let Ok(mut info) = self.info.lock() {
            info.clips = clips;
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn set_info(info: &Mutex<CaptureInfo>, stream: &'static str, problem: Option<String>) {
    if let Ok(mut info) = info.lock() {
        info.stream = stream;
        info.problem = problem;
    }
}

/// Copy a camera's video into a backup track until stopped: the stream the
/// plan names, as the camera sends it (a larger one than bought is still
/// backed up; the portal warns); for older tickets, main while it fits the
/// plan, else sub.
#[allow(clippy::too_many_arguments)]
fn capture(
    state: &RwLock<AppState>,
    backup: &Backup,
    camera_id: &str,
    limits: &Mutex<Limits>,
    sound: bool,
    named: Option<&'static str>,
    info: &Mutex<CaptureInfo>,
    stop: &AtomicBool,
    clips: &ClipControl,
) {
    let mut stream: &'static str = named.unwrap_or("main");
    // A named stream is never swapped for the other one.
    let switchable = named.is_none();
    // Event clips: the gate and the camera's events, kept across
    // reconnections; `None` (continuous) has neither.
    let mut clipping: Option<Clipping> = None;
    // What the gate says to do, reused.
    let mut outputs: Vec<Output> = Vec::new();
    'connection: while !stop.load(Ordering::Acquire) {
        let subscribed = {
            let state = state.blocking_read();
            let has_sub = state
                .config
                .cameras
                .iter()
                .find(|c| c.id == camera_id)
                .map(|c| c.sub_url.as_deref().is_some_and(|u| !u.trim().is_empty()));
            match has_sub {
                None => Err("This camera is not on this recorder.".to_owned()),
                Some(false) if stream == "sub" => Err(
                    "The plan is for this camera's substream, and the camera has none on this recorder."
                        .to_owned(),
                ),
                Some(has_sub) => state
                    .subscribe_stream(camera_id, stream, SubscriberPolicy::cloud_backup(sound))
                    .map(|subscription| (has_sub, subscription)),
            }
        };
        let (has_sub, subscription) = match subscribed {
            Ok(subscribed) => subscribed,
            Err(problem) => {
                set_info(info, stream, Some(problem));
                if wait(stop, Duration::from_secs(10)) {
                    return;
                }
                continue;
            }
        };
        set_info(info, stream, None);
        // The stream's picture rate as the recorder measured it already, if
        // it has: what the track declares until this capture measures it.
        let hub_fps = {
            let state = state.blocking_read();
            state
                .config
                .cameras
                .iter()
                .find(|c| c.id == camera_id)
                .and_then(|camera| state.streams.video_formats(camera).get(stream).copied())
                .and_then(|format| format.fps)
        };
        let mut track: Option<SealedTrack> = None;
        let mut converter: Option<(gstreamer::Caps, Option<AnnexB>)> = None;
        let mut restart = true;
        let mut sound_state = SoundState::None;
        // The sound's AAC format, as the track was told it.
        let mut sound_format: Option<TrackFormat> = None;
        // Pictures a second as they arrive, checked against the plan here.
        let mut meter = Meter::new();
        // What the track declares (`SealedFormat::fps`).
        let mut declared_fps = 0.0;
        // Over the plan's frame rate: said, nothing sealed.
        let mut too_fast = false;
        while !stop.load(Ordering::Acquire) {
            if let Some(wanted) = clips.take_change() {
                switch_clips(
                    &mut clipping,
                    wanted,
                    state,
                    camera_id,
                    track.is_some(),
                    &mut outputs,
                );
                apply_outputs(track.as_ref(), &mut outputs);
            }
            if let Some(clipping) = clipping.as_mut() {
                clipping.follow(camera_id, &mut outputs);
                apply_outputs(track.as_ref(), &mut outputs);
            }
            if switchable
                && stream == "main"
                && has_sub
                && track.as_ref().is_some_and(SealedTrack::over_plan)
            {
                tracing::info!(
                    camera = camera_id,
                    "Cloud Backup: main stream is over the plan; using the sub stream"
                );
                stream = "sub";
                continue 'connection;
            }
            let Some(delivery) = subscription.recv(Duration::from_millis(100)) else {
                if subscription.state().phase == Phase::Closed {
                    if wait(stop, Duration::from_secs(2)) {
                        return;
                    }
                    continue 'connection;
                }
                continue;
            };
            let (unit, after_gap) = match delivery {
                Delivery::Discontinuity { .. } => {
                    restart = true;
                    meter.reset();
                    // A new connection's sound: a new converter.
                    sound_state = SoundState::None;
                    continue;
                }
                Delivery::Unit { unit, after_gap } => (unit, after_gap),
            };
            if unit.media == Media::Audio {
                if sound {
                    let Some((format, frames)) = sound_frames(&mut sound_state, camera_id, &unit)
                    else {
                        continue;
                    };
                    if sound_format.as_ref() != Some(&format) {
                        if let Some(track) = &track {
                            track.set_sound(audio_config(camera_id, &format));
                        }
                        sound_format = Some(format);
                    }
                    if let Some(track) = &track {
                        for frame in frames {
                            let unit = MediaUnit {
                                media: MediaKind::Audio,
                                flags: flags::KEYFRAME,
                                track: 0,
                                seq: 0,
                                time_us: frame.time_us,
                                pts_ns: None,
                                dts_ns: None,
                                data: frame.data,
                            };
                            deliver(track, clipping.as_mut(), unit, &mut outputs);
                        }
                    }
                }
                continue;
            }
            if after_gap {
                meter.reset();
            }
            restart |= after_gap;
            let keyframe = unit.keyframe();
            // Every picture is measured, sent or not, so a stream that slows
            // down to fit its plan is seen (arrival times: they never go back,
            // unlike the times of a stream with B-frames).
            meter.add(unit.arrived_us, unit.buffer.size(), true);
            if restart && !keyframe {
                continue;
            }
            // Caps that differ in nothing the units depend on (the GOP
            // cache's and the live units' can) change nothing: a
            // discontinuity would start a new file on the ingest.
            if let Some((caps, Some(old))) = converter.as_mut() {
                if *caps != unit.caps && AnnexB::from_caps(&unit.caps).as_ref() == Ok(&*old) {
                    *caps = unit.caps.clone();
                }
            }
            if converter
                .as_ref()
                .is_none_or(|(caps, _)| *caps != unit.caps)
            {
                let next = match AnnexB::from_caps(&unit.caps) {
                    Ok(next) => next,
                    Err(name) => {
                        set_info(
                            info,
                            stream,
                            Some(format!(
                                "The camera sends {name}; backup takes H.264 or H.265."
                            )),
                        );
                        converter = Some((unit.caps.clone(), None));
                        continue;
                    }
                };
                let plan = limits.lock().map(|l| *l).unwrap_or(Limits::P1080_10);
                if let Err(breach) = plan.check_size(next.width, next.height) {
                    if switchable && stream == "main" && has_sub {
                        stream = "sub";
                        continue 'connection;
                    }
                    let why = plan.explain(&breach);
                    set_info(
                        info,
                        stream,
                        Some(format!("{why} Give the camera a smaller stream.")),
                    );
                    track = None;
                    converter = Some((unit.caps.clone(), None));
                    continue;
                }
                set_info(info, stream, None);
                too_fast = false;
                let codec = match next.codec {
                    VideoCodec::H264 => Codec::H264,
                    VideoCodec::H265 => Codec::H265,
                };
                // A new codec is a new track (the one there finishes its
                // object and sends what it has); a new size is told to the
                // one there.
                let same_codec = converter
                    .as_ref()
                    .and_then(|(_, old)| old.as_ref())
                    .is_some_and(|old| old.codec == next.codec);
                match &track {
                    Some(existing) if same_codec => existing.set_size(next.width, next.height),
                    _ => {
                        // Declared until measured: what this capture or the
                        // recorder measured, else the most the plan allows
                        // (the plan is checked here as it is measured).
                        declared_fps = meter.fps().or(hub_fps).unwrap_or(plan.max_fps);
                        let spec = SealedTrackSpec::new(
                            codec,
                            next.width,
                            next.height,
                            declared_fps,
                            sound,
                        );
                        let sealed = backup.sealed_track(camera_id, spec);
                        if let Some(format) = &sound_format {
                            sealed.set_sound(audio_config(camera_id, format));
                        }
                        if let Some(clipping) = clipping.as_mut() {
                            // What the pre-roll holds was for the old track.
                            clipping.gate.new_track();
                        }
                        track = Some(sealed);
                    }
                }
                if let Ok(mut info) = info.lock() {
                    info.codec = Some(match next.codec {
                        VideoCodec::H264 => "h264",
                        VideoCodec::H265 => "h265",
                    });
                }
                converter = Some((unit.caps.clone(), Some(next)));
                restart = true;
            }
            let (Some(track), Some((_, Some(annexb)))) = (&track, &converter) else {
                continue;
            };
            // The plan's frame rate, checked before anything is sealed: the
            // backup server cannot count pictures inside sealed objects.
            let plan = limits.lock().map(|l| *l).unwrap_or(Limits::P1080_10);
            if let Some(why) = frame_rate_problem(&plan, &meter) {
                if switchable && stream == "main" && has_sub {
                    tracing::info!(
                        camera = camera_id,
                        "Cloud Backup: main stream is over the plan's frame rate; using the sub stream"
                    );
                    stream = "sub";
                    continue 'connection;
                }
                if !too_fast {
                    set_info(info, stream, Some(why));
                    too_fast = true;
                }
                // Nothing is sealed until it fits; then from a keyframe.
                restart = true;
                continue;
            }
            if too_fast {
                set_info(info, stream, None);
                too_fast = false;
            }
            // The rate declared the next time the track opens follows what
            // is measured.
            if let Some(fps) = meter.fps() {
                if (fps - declared_fps).abs() >= FPS_STEP {
                    track.set_fps(fps);
                    declared_fps = fps;
                }
            }
            let data = match unit.buffer.map_readable() {
                Ok(map) => annexb.convert(&map, keyframe),
                Err(_) => None,
            };
            let Some(data) = data else { continue };
            let mut unit_flags = 0;
            if keyframe {
                unit_flags |= flags::KEYFRAME;
            }
            if restart {
                unit_flags |= flags::DISCONTINUITY;
            }
            let unit = MediaUnit {
                media: MediaKind::Video,
                flags: unit_flags,
                track: 0,
                seq: 0,
                time_us: unit.arrived_us,
                pts_ns: unit.buffer.pts().map(gstreamer::ClockTime::nseconds),
                dts_ns: unit.buffer.dts().map(gstreamer::ClockTime::nseconds),
                data,
            };
            deliver(track, clipping.as_mut(), unit, &mut outputs);
            restart = false;
        }
    }
}

/// A unit for the track: straight in (continuous), or through the
/// event-clip gate.
fn deliver(
    track: &SealedTrack,
    clipping: Option<&mut Clipping>,
    unit: MediaUnit,
    outputs: &mut Vec<Output>,
) {
    match clipping {
        None => track.push(unit),
        Some(clipping) => {
            clipping.gate.unit(unit, outputs);
            apply_outputs(Some(track), outputs);
        }
    }
}

/// Does what the gate said (with no track, there is nothing to do it to).
fn apply_outputs(track: Option<&SealedTrack>, outputs: &mut Vec<Output>) {
    for output in outputs.drain(..) {
        let Some(track) = track else { continue };
        match output {
            Output::Unit(unit) => track.push(unit),
            Output::EndClip => track.end_clip(),
            Output::LeftOut { from_us, to_us } => track.left_out(from_us, to_us),
        }
    }
}

/// How often a clipping capture checks the events it follows against the
/// ones the recorder has open (a notice can be missed when it falls behind).
const RECHECK_EVENTS: Duration = Duration::from_secs(10);

/// A capture sending event clips: its gate and the recorder's events.
struct Clipping {
    gate: EventGate,
    notices: broadcast::Receiver<EventNotice>,
    hub: Arc<crate::events::EventHub>,
    checked: Instant,
}

impl Clipping {
    /// Follows the recorder's events (subscribed before the open ones are
    /// read, so none is missed between).
    fn start(gate: EventGate, hub: Arc<crate::events::EventHub>, camera_id: &str) -> Self {
        let notices = hub.subscribe();
        let mut clipping = Self {
            gate,
            notices,
            hub,
            checked: Instant::now(),
        };
        let mut outputs = Vec::new();
        clipping.recheck(camera_id, &mut outputs);
        // Nothing is held yet: a clip that starts here waits for a keyframe.
        debug_assert!(outputs.iter().all(|o| !matches!(o, Output::Unit(_))));
        clipping
    }

    /// The events that came since the last look.
    fn follow(&mut self, camera_id: &str, outputs: &mut Vec<Output>) {
        loop {
            match self.notices.try_recv() {
                Ok(notice) => self.notice(&notice, camera_id, outputs),
                Err(broadcast::error::TryRecvError::Lagged(missed)) => {
                    tracing::debug!(
                        camera = camera_id,
                        missed,
                        "Cloud Backup: event notices missed; checking open events"
                    );
                    self.recheck(camera_id, outputs);
                }
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => break,
            }
        }
        if self.checked.elapsed() >= RECHECK_EVENTS {
            self.recheck(camera_id, outputs);
        }
    }

    fn notice(&mut self, notice: &EventNotice, camera_id: &str, outputs: &mut Vec<Output>) {
        let event = &notice.event;
        if !starts_clips(event, camera_id) {
            return;
        }
        let start_us = event.start_ms.saturating_mul(1000);
        match (notice.phase, event.end_ms) {
            (EventPhase::Start | EventPhase::Update, None) => {
                self.gate.event_started(event.id, start_us, outputs);
            }
            (_, end_ms) => {
                let end_us = end_ms
                    .unwrap_or_else(crate::events::now_ms)
                    .saturating_mul(1000);
                self.gate.event_ended(event.id, start_us, end_us, outputs);
            }
        }
    }

    /// Takes the camera's open events from the recorder: ones not followed
    /// start, followed ones no longer open have ended.
    fn recheck(&mut self, camera_id: &str, outputs: &mut Vec<Output>) {
        self.checked = Instant::now();
        let open: Vec<EventRecord> = self
            .hub
            .open_events()
            .into_iter()
            .filter(|event| starts_clips(event, camera_id))
            .collect();
        let ids: BTreeSet<i64> = open.iter().map(|event| event.id).collect();
        for event in &open {
            self.gate
                .event_started(event.id, event.start_ms.saturating_mul(1000), outputs);
        }
        let now_us = crate::events::now_ms().saturating_mul(1000);
        for id in self.gate.open_events() {
            if !ids.contains(&id) {
                self.gate.event_ended(id, now_us, now_us, outputs);
            }
        }
    }
}

/// Whether an event starts this camera's clips: its motion and detections
/// (motion, intrusion, a line crossed, a plugin's object), whoever saw them.
fn starts_clips(event: &EventRecord, camera_id: &str) -> bool {
    event.camera_id.as_deref() == Some(camera_id) && event.kind.is_activity()
}

/// The plan switched this capture between continuous and event clips, or
/// changed its rolls. `sending`: a track exists (continuous units went to
/// it until now).
fn switch_clips(
    clipping: &mut Option<Clipping>,
    wanted: Option<ClipSettings>,
    state: &RwLock<AppState>,
    camera_id: &str,
    sending: bool,
    outputs: &mut Vec<Output>,
) {
    let now_us = crate::events::now_ms().saturating_mul(1000);
    match (clipping.take(), wanted) {
        (None, None) => {}
        (Some(mut running), Some(settings)) => {
            running.gate.set_settings(settings);
            *clipping = Some(running);
        }
        (Some(running), None) => {
            tracing::info!(camera = camera_id, "Cloud Backup: backing up continuously");
            running.gate.into_continuous(now_us, outputs);
        }
        (None, Some(settings)) => {
            tracing::info!(
                camera = camera_id,
                pre_roll_s = settings.pre_roll_s(),
                post_roll_s = settings.post_roll_s(),
                "Cloud Backup: backing up event clips"
            );
            let gate = if sending {
                EventGate::after_continuous(settings, now_us, outputs)
            } else {
                EventGate::new(settings)
            };
            let hub = Arc::clone(&state.blocking_read().events);
            *clipping = Some(Clipping::start(gate, hub, camera_id));
        }
    }
}

/// Where a capture's sound is.
enum SoundState {
    None,
    Ready(gstreamer::Caps, SoundPath),
    /// Sound with these caps cannot be backed up (said once).
    Failed(gstreamer::Caps),
}

/// A declared frame rate is updated when the measured one moves this much.
const FPS_STEP: f64 = 0.5;

/// One sound unit as AAC frames, with their format (once it is known).
/// Sound the recorder cannot convert is said once and dropped.
fn sound_frames(
    state: &mut SoundState,
    camera_id: &str,
    unit: &crate::streams::SharedUnit,
) -> Option<(TrackFormat, Vec<SoundFrame>)> {
    let same = match &*state {
        SoundState::Ready(caps, _) | SoundState::Failed(caps) => *caps == unit.caps,
        SoundState::None => false,
    };
    if !same {
        *state = match SoundPath::for_caps(&unit.caps) {
            Ok(path) => SoundState::Ready(unit.caps.clone(), path),
            Err(error) => {
                tracing::warn!(camera = camera_id, %error, "Cloud Backup: this camera's sound cannot be backed up");
                SoundState::Failed(unit.caps.clone())
            }
        };
    }
    let SoundState::Ready(_, path) = state else {
        return None;
    };
    let frames = path.push(unit);
    if frames.is_empty() {
        return None;
    }
    Some((path.format()?, frames))
}

/// The sealed objects' sound track for an AAC format (`None`: its
/// AudioSpecificConfig cannot be read, so the sound is left out).
fn audio_config(camera_id: &str, format: &TrackFormat) -> Option<AudioConfig> {
    use base64::Engine;
    let config = format
        .codec_data
        .as_deref()
        .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
        .and_then(|data| AudioConfig::from_audio_specific_config(&data).ok());
    if config.is_none() {
        tracing::warn!(
            camera = camera_id,
            "Cloud Backup: this camera's sound format cannot be backed up"
        );
    }
    config
}

/// Why a stream is over its plan's frame rate, once measured.
fn frame_rate_problem(plan: &Limits, meter: &Meter) -> Option<String> {
    let breach = plan.check_fps(meter.fps()?).err()?;
    Some(format!(
        "{} Lower the camera's frame rate, or give it a slower stream.",
        plan.explain(&breach)
    ))
}

/// Sleep up to `time`; true when asked to stop meanwhile.
fn wait(stop: &AtomicBool, time: Duration) -> bool {
    let until = Instant::now() + time;
    while Instant::now() < until {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    stop.load(Ordering::Acquire)
}

#[cfg(test)]
mod health_tests {
    use super::*;
    use std::time::Instant;

    fn report(state: &str, camera: CameraReport) -> StatusReport {
        StatusReport {
            state: state.into(),
            cameras: vec![camera],
            ..StatusReport::default()
        }
    }
    fn camera(problem: Option<&str>, behind_ms: i64) -> CameraReport {
        CameraReport {
            camera_id: "cam-1".into(),
            stream: "main".into(),
            problem: problem.map(str::to_owned),
            behind_ms,
            ..CameraReport::default()
        }
    }

    #[test]
    fn a_changed_stream_counts_once_the_change_lasts() {
        let mut watch = ChangeWatch::default();
        let start = Instant::now();
        let more = || {
            vec![(
                "cam-1".to_owned(),
                vec!["4.0 Mbit/s (priced 1.0 Mbit/s)".to_owned()],
            )]
        };
        watch.observe(more(), start);
        assert_eq!(watch.changed("cam-1"), None, "not yet");
        watch.observe(more(), start + CHANGED_AFTER - Duration::from_secs(1));
        assert_eq!(watch.changed("cam-1"), None);
        watch.observe(more(), start + CHANGED_AFTER);
        let shown = watch.changed("cam-1").unwrap();
        assert!(
            shown.contains("4.0 Mbit/s (priced 1.0 Mbit/s)") && shown.contains("still backed up")
        );
        // Back within its price: no longer changed, and the clock starts over.
        watch.observe(
            vec![("cam-1".to_owned(), vec![])],
            start + CHANGED_AFTER * 2,
        );
        assert_eq!(watch.changed("cam-1"), None);
        watch.observe(more(), start + CHANGED_AFTER * 3);
        assert_eq!(watch.changed("cam-1"), None, "a new change waits again");
    }

    #[test]
    fn trouble_fails_only_once_it_lasts() {
        let status = BackupStatus::default();
        let start = Instant::now();
        status.set_at(report("connected", camera(None, 1000)), start);
        let ok = status.report();
        assert!(!ok.cameras[0].failing && ok.cameras[0].trouble.is_none());
        // Disconnected: troubled at once, failing only after FAIL_AFTER.
        status.set_at(report("retrying", camera(None, 1000)), start);
        assert!(!status.report().cameras[0].failing);
        assert!(status.report().cameras[0]
            .trouble
            .as_deref()
            .unwrap()
            .starts_with("Not connected"));
        status.set_at(report("retrying", camera(None, 1000)), start + FAIL_AFTER);
        assert!(status.report().cameras[0].failing);
        // Back: the trouble clock starts over.
        status.set_at(
            report("connected", camera(None, 1000)),
            start + FAIL_AFTER * 2,
        );
        assert!(!status.report().cameras[0].failing);
        status.set_at(report("connected", camera(Some("The plan is for this camera's substream, and the camera has none on this recorder."), 0)), start + FAIL_AFTER * 2);
        status.set_at(
            report("connected", camera(Some("x"), 0)),
            start + FAIL_AFTER * 3,
        );
        assert_eq!(status.report().cameras[0].trouble.as_deref(), Some("x"));
        assert!(
            status.report().cameras[0].failing,
            "a camera problem that lasts"
        );
        // Footage piling up unsent.
        let behind = BackupStatus::default();
        behind.set_at(
            report("connected", camera(None, BEHIND_FAILS_MS + 60_000)),
            start,
        );
        behind.set_at(
            report("connected", camera(None, BEHIND_FAILS_MS + 60_000)),
            start + FAIL_AFTER,
        );
        assert!(behind.report().cameras[0].failing);
        assert!(behind.report().cameras[0]
            .trouble
            .as_deref()
            .unwrap()
            .contains("3 min behind"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_development_ca_is_read_from_pem() {
        let pem = "junk\n-----BEGIN CERTIFICATE-----\nAAEC\nAwQ=\n-----END CERTIFICATE-----\n";
        assert_eq!(pem_der(pem), Some(vec![0, 1, 2, 3, 4]));
        assert_eq!(pem_der("nothing"), None);
    }

    #[test]
    fn status_before_starting_says_so() {
        let status = BackupStatus::default();
        assert_eq!(status.report().state, "off");
        let report = report(&None, Some("No camera has a backup plan."));
        assert_eq!(
            (report.state.as_str(), report.problem.as_deref()),
            ("off", Some("No camera has a backup plan."))
        );
    }
}

#[cfg(test)]
mod run_tests {
    /// `NW_BACKUP_DEV_ASSIGNMENT` is process-wide and `fetch` reads it: the
    /// test that sets it and every test that can reach `fetch` (directly, or
    /// through a running backup client asking `PortalAssigner`) take turns.
    static DEV_ASSIGNMENT_ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    use super::*;
    use crate::streams::testing::CameraFile;
    use nw_backup_protocol::ticket::{CameraGrant, Ticket, TICKET_VERSION};
    use nw_core::camera::CameraConfig;

    /// An assigner with nothing to give: the client keeps what it is pushed.
    struct NoPlan;
    impl Assigner for NoPlan {
        fn assign(&self) -> AssignFuture<'_> {
            Box::pin(async { Err("No camera has a backup plan.".to_owned()) })
        }
    }

    /// An assigner whose ingest cannot be reached: the client still reads
    /// each camera's backup key from the ticket, and seals as in an outage.
    struct Unreachable(String);
    impl Assigner for Unreachable {
        fn assign(&self) -> AssignFuture<'_> {
            let ticket = self.0.clone();
            Box::pin(async move {
                Ok(Assignment {
                    ticket,
                    server_name: "ingest.example.com".into(),
                    quic: None,
                    tcp: Some("127.0.0.1:1".into()),
                    instance_key: None,
                })
            })
        }
    }

    /// A valid X25519 public key (the base point) as a ticket names it.
    const SEAL_KEY: &str = "0900000000000000000000000000000000000000000000000000000000000000";

    /// A grant for `camera` with a backup key.
    fn keyed(camera: &str, limits: Limits) -> CameraGrant {
        CameraGrant {
            seal_key: Some(SEAL_KEY.into()),
            ..grant(camera, Some("main"), false, limits)
        }
    }

    /// A client whose outage folder remembers where the ingest keeps every
    /// camera's objects (as after an earlier connection), so it seals while
    /// the ingest is out of reach.
    fn outage_client(dir: &std::path::Path, cameras: &[&str]) -> ClientConfig {
        let prefixes: serde_json::Map<String, serde_json::Value> = cameras
            .iter()
            .map(|camera| ((*camera).to_owned(), "backup/org/cam/".into()))
            .collect();
        std::fs::write(
            dir.join(nw_backup_client::sealed::PREFIXES_FILE),
            serde_json::Value::Object(prefixes).to_string(),
        )
        .unwrap();
        ClientConfig {
            outage_dir: Some(dir.to_owned()),
            ..client_config()
        }
    }

    fn approvals_in(dir: &std::path::Path) -> Arc<Approvals> {
        let trust = || {
            Some(super::super::approvals::Trust {
                node_id: "node".into(),
                list: Some("list".into()),
            })
        };
        Arc::new(Approvals::new(dir.join("node"), Box::new(trust), None))
    }

    fn nothing_approved(dir: &std::path::Path) -> Arc<Approvals> {
        approvals_in(dir)
    }

    fn approve(approvals: &Approvals, key: serde_json::Value) {
        let params = serde_json::json!({"public_key": key});
        let caller = crate::audit::Caller::portal();
        approvals
            .set_backup_key(params.as_object().unwrap(), &caller, "device")
            .unwrap();
    }

    /// The portal's ticket names a key, but footage is sealed only to the one
    /// an owner approved on this recorder; the camera says it is waiting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn footage_is_sealed_only_to_the_key_an_owner_approved() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        const ANOTHER: &str = "0a00000000000000000000000000000000000000000000000000000000000000";
        let dir = temp_dir("approved-key");
        let node = CloudNode::open(dir.join("node")).unwrap();
        let approvals = approvals_in(&dir);
        let source = BackupSource {
            state: state_with(vec![]),
            outage_dir: dir.join("outage"),
            status: Arc::new(BackupStatus::default()),
            approvals: approvals.clone(),
        };
        let ticket = ticket_for(vec![keyed("cam-a", Limits::P1080_10)]);
        for (key, problem) in [
            (None, Some(nw_backup_client::NOT_APPROVED)),
            (Some(ANOTHER), Some(nw_backup_client::NOT_APPROVED)),
            (Some(SEAL_KEY), None),
        ] {
            approve(&approvals, key.into());
            let mut running: Option<Running> = None;
            apply(
                &node,
                &source,
                &mut running,
                assignment(ticket.clone(), None),
            )
            .unwrap();
            let backup = running.as_ref().unwrap().backup.clone();
            // The client reads the ticket when it tries to connect.
            until(|| {
                backup
                    .status()
                    .problem
                    .is_some_and(|why| why.contains("could not be reached"))
            })
            .await;
            let track = backup.sealed_track(
                "cam-a",
                SealedTrackSpec::new(Codec::H264, 160, 120, 25.0, false),
            );
            assert_eq!(track.refusal().as_deref(), problem, "{key:?}");
            drop(track);
            stop_running(&mut running).await;
        }
        assert_eq!(approvals.get(|_| None)["backup_key"]["offered"], SEAL_KEY);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The fixture's 25 pictures a second fit.
    fn roomy() -> Limits {
        Limits {
            max_fps: 30.0,
            ..Limits::P1080_10
        }
    }

    fn client_config() -> ClientConfig {
        ClientConfig {
            node_key: ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]),
            recorder: "test".into(),
            tls: nw_backup_client::tls_config(None).unwrap(),
            seal_keys: SealKeyPolicy::portal_ticket(),
            outage_dir: None,
            memory_bytes_per_track: 1 << 20,
            disk_bytes_per_track: 0,
        }
    }

    fn state_with(cameras: Vec<CameraConfig>) -> Arc<RwLock<AppState>> {
        let config = crate::config::AppConfig {
            cameras,
            ..crate::config::AppConfig::default()
        };
        Arc::new(RwLock::new(AppState::with_database(
            config,
            std::env::temp_dir().join("nw-backup-run-config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )))
    }

    fn grant(camera: &str, stream: Option<&str>, sound: bool, limits: Limits) -> CameraGrant {
        CameraGrant {
            camera_id: camera.into(),
            retention_s: 3600,
            sound,
            limits,
            hot_s: 0,
            move_every_s: 0,
            stream: stream.map(str::to_owned),
            seal_key: None,
            priced: Some(PricedStream {
                width: 160,
                height: 120,
                fps: 5.0,
                bitrate_bps: Some(1_000),
                codec: Some("h265".into()),
                tolerance_percent: 20,
            }),
            require_sealed: false,
            mode: nw_backup_protocol::ticket::BackupMode::Continuous,
            pre_roll_s: None,
            post_roll_s: None,
            trip_name: None,
            trip_ends_at_ms: None,
        }
    }

    fn ticket_for(grants: Vec<CameraGrant>) -> String {
        let key = ed25519_dalek::SigningKey::from_bytes(&[3u8; 32]);
        ticket::issue(
            &Ticket {
                v: TICKET_VERSION,
                id: "t-1".into(),
                org_id: "org".into(),
                node_id: "node".into(),
                node_key: ticket::hex(key.verifying_key().as_bytes()),
                audience: "ingest.example.com".into(),
                issued_at_ms: 0,
                expires_at_ms: i64::MAX / 2,
                cameras: grants,
            },
            &key,
        )
    }

    fn assignment(ticket: String, ca_pem: Option<&str>) -> BackupAssignment {
        BackupAssignment {
            ticket,
            ingest: super::super::link::backup::BackupIngest {
                name: "ingest.example.com".into(),
                quic: None,
                tcp: Some("127.0.0.1:1".into()),
                ca_pem: ca_pem.map(str::to_owned),
                public_key: None,
            },
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-backup-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..1500 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the condition never held");
    }

    async fn drop_off_thread<T: Send + 'static>(value: T) {
        tokio::task::spawn_blocking(move || drop(value))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_capture_copies_a_cameras_video_and_reports_it() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        let fixture = CameraFile::new(250);
        let id = fixture.camera.id.clone();
        let state = state_with(vec![fixture.camera.clone()]);
        let outage = temp_dir("sealed");
        let backup = Arc::new(Backup::start(
            outage_client(&outage, &[id.as_str()]),
            Arc::new(Unreachable(ticket_for(vec![keyed(&id, roomy())]))),
        ));
        let capture = Capture::start(
            state.clone(),
            backup.clone(),
            id.clone(),
            roomy(),
            false,
            Some("main"),
            None,
        );
        // Sealed on the recorder and kept until an ingest confirms it: the
        // only kind of track there is.
        until(|| {
            backup
                .status()
                .tracks
                .iter()
                .any(|t| t.kind == TrackKind::Sealed && t.unconfirmed_units > 0)
        })
        .await;
        assert!(backup
            .status()
            .tracks
            .iter()
            .all(|t| t.kind == TrackKind::Sealed && t.refused.is_none()));
        until(|| capture.info().codec.is_some()).await;
        assert_eq!(capture.info().codec, Some("h264"));
        assert_eq!(capture.info().problem, None);
        capture.set_limits(roomy());

        let node_dir = temp_dir("node");
        let node = CloudNode::open(node_dir.join("node")).unwrap();
        let mut captures = HashMap::new();
        captures.insert(id.clone(), capture);
        let mut priced = HashMap::new();
        priced.insert(
            id.clone(),
            grant(&id, None, false, Limits::P1080_10).priced.unwrap(),
        );
        let mut running = Some(Running {
            backup: backup.clone(),
            assigner: Arc::new(PortalAssigner {
                node: node.shared(),
                cached: Mutex::new(None),
            }),
            captures,
            priced,
            changes: ChangeWatch::default(),
            discarded: HashMap::new(),
            trips: HashMap::new(),
        });

        // The stream is H.264, the plan was priced for H.265: a change.
        let seen = seen_changes(&state, running.as_ref().unwrap()).await;
        assert_eq!(seen.len(), 1);
        assert!(seen[0].1.iter().any(|c| c.contains("H.264")), "{seen:?}");
        let now = Instant::now();
        let later = now + CHANGED_AFTER;
        {
            let running = running.as_mut().unwrap();
            running.changes.observe(seen.clone(), now);
            running.changes.observe(seen, later);
        }
        let shown = report(&running, None);
        assert_eq!(shown.cameras.len(), 1);
        let camera = &shown.cameras[0];
        assert_eq!(
            (camera.camera_id.as_str(), camera.stream.as_str()),
            (id.as_str(), "main")
        );
        assert!(camera.unconfirmed_units > 0 && camera.problem.is_none());
        assert_eq!(camera.notice, None);
        assert!(camera
            .stream_changed
            .as_deref()
            .unwrap()
            .contains("still backed up"));
        assert_ne!(shown.state, "off");
        let with_problem = report(&running, Some("paused"));
        assert_eq!(with_problem.problem.as_deref(), Some("paused"));

        stop_running(&mut running).await;
        assert!(running.is_none());
        assert_eq!(report(&running, Some("gone")).state, "off");
        // Stopping what is not running is nothing.
        stop_running(&mut running).await;
        let _ = std::fs::remove_dir_all(node_dir);
        let _ = std::fs::remove_dir_all(outage);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_camera_without_a_valid_backup_key_is_not_backed_up_and_fails() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        let fixture = CameraFile::new(250);
        let id = fixture.camera.id.clone();
        let state = state_with(vec![fixture.camera.clone()]);
        let outage = temp_dir("no-key");
        // The portal's ticket names no key for the camera.
        let backup = Arc::new(Backup::start(
            outage_client(&outage, &[id.as_str()]),
            Arc::new(Unreachable(ticket_for(vec![grant(
                &id,
                Some("main"),
                false,
                roomy(),
            )]))),
        ));
        let capture = Capture::start(
            state.clone(),
            backup.clone(),
            id.clone(),
            roomy(),
            false,
            Some("main"),
            None,
        );
        let node_dir = temp_dir("no-key-node");
        let node = CloudNode::open(node_dir.join("node")).unwrap();
        let mut captures = HashMap::new();
        captures.insert(id.clone(), capture);
        let mut running = Some(Running {
            backup: backup.clone(),
            assigner: Arc::new(PortalAssigner {
                node: node.shared(),
                cached: Mutex::new(None),
            }),
            captures,
            priced: HashMap::new(),
            changes: ChangeWatch::default(),
            discarded: HashMap::new(),
            trips: HashMap::new(),
        });
        until(|| {
            report(&running, None).cameras[0].problem.as_deref() == Some(nw_backup_client::NO_KEY)
        })
        .await;
        // The camera's pictures keep arriving; none is sealed or kept.
        until(|| {
            running.as_ref().unwrap().captures[&id]
                .info()
                .codec
                .is_some()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let shown = report(&running, None);
        assert_eq!(shown.cameras[0].unconfirmed_units, 0);
        assert!(backup
            .status()
            .tracks
            .iter()
            .all(|t| t.unconfirmed_units == 0));
        // A problem: after FAIL_AFTER the camera is failing (the recorder's
        // `backup_failed` event).
        let status = BackupStatus::default();
        let start = std::time::Instant::now();
        status.set_at(shown.clone(), start);
        assert!(!status.report().cameras[0].failing);
        status.set_at(shown, start + FAIL_AFTER);
        let failing = &status.report().cameras[0];
        assert!(failing.failing);
        assert_eq!(failing.trouble.as_deref(), Some(nw_backup_client::NO_KEY));

        stop_running(&mut running).await;
        let _ = std::fs::remove_dir_all(node_dir);
        let _ = std::fs::remove_dir_all(outage);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stream_over_the_plans_frame_rate_is_not_sealed() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        // 25 pictures a second; the plan allows 10.
        let fixture = CameraFile::new(250);
        let id = fixture.camera.id.clone();
        let state = state_with(vec![fixture.camera.clone()]);
        let outage = temp_dir("too-fast");
        let backup = Arc::new(Backup::start(
            outage_client(&outage, &[id.as_str()]),
            Arc::new(Unreachable(ticket_for(vec![keyed(&id, Limits::P1080_10)]))),
        ));
        let capture = Capture::start(
            state.clone(),
            backup.clone(),
            id.clone(),
            Limits::P1080_10,
            false,
            Some("main"),
            None,
        );
        // Measured over a couple of seconds, then said (a named stream is
        // never swapped for the other one).
        until(|| capture.info().problem.is_some()).await;
        let why = capture.info().problem.unwrap();
        assert!(
            why.contains("pictures a second") && why.contains("the plan allows 10"),
            "{why}"
        );
        assert_eq!(capture.info().stream, "main");
        // Nothing more is kept while it does not fit.
        let kept = |backup: &Backup| -> usize {
            backup
                .status()
                .tracks
                .iter()
                .map(|t| t.unconfirmed_units)
                .sum()
        };
        let before = kept(&backup);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(kept(&backup), before);
        // The plan allows it now: sealing starts again.
        capture.set_limits(roomy());
        until(|| capture.info().problem.is_none() && kept(&backup) > before).await;

        drop_off_thread(capture).await;
        backup.stop().await;
        let _ = std::fs::remove_dir_all(outage);
    }

    #[test]
    fn the_plans_frame_rate_is_checked_once_measured() {
        let mut meter = Meter::new();
        assert_eq!(frame_rate_problem(&Limits::P1080_10, &meter), None);
        // Three seconds at 25 pictures a second.
        for i in 0..75 {
            meter.add(i * 40_000, 1000, true);
        }
        let why = frame_rate_problem(&Limits::P1080_10, &meter).unwrap();
        assert!(
            why.starts_with("This stream sends 25.0 pictures a second; the plan allows 10."),
            "{why}"
        );
        assert_eq!(frame_rate_problem(&roomy(), &meter), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_capture_says_why_a_camera_cannot_be_backed_up() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        let fixture = CameraFile::new(250);
        let id = fixture.camera.id.clone();
        let state = state_with(vec![fixture.camera.clone()]);
        let backup = Arc::new(Backup::start(client_config(), Arc::new(NoPlan)));
        let start = |camera: &str, limits: Limits, named: Option<&'static str>| {
            Capture::start(
                state.clone(),
                backup.clone(),
                camera.to_owned(),
                limits,
                false,
                named,
                None,
            )
        };
        let problem_of = |capture: &Capture| capture.info().problem;

        let missing = start("not-here", Limits::P1080_10, None);
        until(|| problem_of(&missing).is_some()).await;
        assert_eq!(
            problem_of(&missing).as_deref(),
            Some("This camera is not on this recorder.")
        );

        // The plan is for a substream the camera does not have.
        let no_sub = start(&id, Limits::P1080_10, Some("sub"));
        until(|| problem_of(&no_sub).is_some()).await;
        assert!(problem_of(&no_sub).unwrap().contains("substream"));
        assert_eq!(no_sub.info().stream, "sub");

        // The named main stream is larger than the plan: said, not swapped.
        let small = Limits {
            max_long_side: 200,
            max_short_side: 100,
            ..Limits::P1080_10
        };
        let too_big = start(&id, small, Some("main"));
        until(|| problem_of(&too_big).is_some()).await;
        let why = problem_of(&too_big).unwrap();
        assert!(
            why.contains("320×240") && why.ends_with("Give the camera a smaller stream."),
            "{why}"
        );
        assert_eq!(too_big.info().stream, "main");

        // An older ticket names no stream: main is too large, so the sub is tried.
        {
            let mut app = state.write().await;
            app.config.cameras[0].sub_url = Some(fixture.camera.url.clone());
        }
        let switching = start(&id, small, None);
        until(|| switching.info().stream == "sub" && problem_of(&switching).is_some()).await;
        assert!(problem_of(&switching).unwrap().contains("Give the camera"));

        for capture in [missing, no_sub, too_big, switching] {
            drop_off_thread(capture).await;
        }
        backup.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_plans_cameras_start_change_and_stop_with_each_ticket() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        let dir = temp_dir("apply");
        let node = CloudNode::open(dir.join("node")).unwrap();
        let source = BackupSource {
            state: state_with(vec![]),
            outage_dir: dir.join("outage"),
            status: Arc::new(BackupStatus::default()),
            approvals: nothing_approved(&dir),
        };
        let mut running: Option<Running> = None;
        let main = Limits::P1080_10;

        // A ticket nobody can read, and a development CA that is not one.
        assert_eq!(
            apply(
                &node,
                &source,
                &mut running,
                assignment("junk".into(), None)
            )
            .unwrap_err(),
            "The backup ticket could not be read."
        );
        let one = ticket_for(vec![grant("cam-a", Some("main"), false, main)]);
        assert_eq!(
            apply(
                &node,
                &source,
                &mut running,
                assignment(one.clone(), Some("not pem"))
            )
            .unwrap_err(),
            "The backup server's development CA is not PEM."
        );
        let bad_ca = "-----BEGIN CERTIFICATE-----\nAAEC\n-----END CERTIFICATE-----\n";
        assert!(apply(
            &node,
            &source,
            &mut running,
            assignment(one.clone(), Some(bad_ca))
        )
        .is_err());
        assert!(running.is_none());

        // Camera A starts.
        apply(&node, &source, &mut running, assignment(one, None)).unwrap();
        {
            let running = running.as_ref().unwrap();
            assert_eq!(running.captures.len(), 1);
            assert!(running.priced.contains_key("cam-a"));
        }
        // A ticket just fetched goes to the client once, then the portal is asked.
        let assigner = PortalAssigner {
            node: node.shared(),
            cached: Mutex::new(None),
        };
        assigner.remember(assignment(ticket_for(vec![]), None));
        let given = assigner.assign().await.unwrap();
        assert_eq!(
            (given.server_name.as_str(), given.tcp.as_deref()),
            ("ingest.example.com", Some("127.0.0.1:1"))
        );
        assert!(
            assigner.assign().await.is_err(),
            "nothing cached, nothing linked"
        );

        // A new limit for A, B joins: A keeps its capture.
        let roomy = Limits {
            max_bitrate_bps: 9_000_000,
            ..main
        };
        let two = ticket_for(vec![
            grant("cam-a", Some("main"), false, roomy),
            grant("cam-b", None, false, main),
        ]);
        apply(&node, &source, &mut running, assignment(two, None)).unwrap();
        assert_eq!(running.as_ref().unwrap().captures.len(), 2);
        assert_eq!(
            *running.as_ref().unwrap().captures["cam-a"]
                .limits
                .lock()
                .unwrap(),
            roomy
        );

        // Sound switched on for A restarts it; B left the plan and stops.
        let three = ticket_for(vec![grant("cam-a", Some("main"), true, roomy)]);
        apply(&node, &source, &mut running, assignment(three, None)).unwrap();
        {
            let running = running.as_ref().unwrap();
            assert_eq!(running.captures.len(), 1);
            assert!(running.captures["cam-a"].sound);
        }
        // The capture's thread says why on its own time.
        until(|| report(&running, None).cameras[0].problem.is_some()).await;
        let shown = report(&running, None);
        assert_eq!(shown.cameras[0].camera_id, "cam-a");
        assert_eq!(
            shown.cameras[0].problem.as_deref(),
            Some("This camera is not on this recorder.")
        );
        stop_running(&mut running).await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A grant for event clips, with a backup key.
    fn clipped(camera: &str, pre_roll_s: u32, post_roll_s: u32) -> CameraGrant {
        CameraGrant {
            mode: BackupMode::Events,
            pre_roll_s: Some(pre_roll_s),
            post_roll_s: Some(post_roll_s),
            ..keyed(camera, roomy())
        }
    }

    fn kept(backup: &Backup) -> usize {
        backup
            .status()
            .tracks
            .iter()
            .map(|t| t.unconfirmed_units)
            .sum()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_event_clip_camera_seals_nothing_until_an_event_and_then_its_clip() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        let fixture = CameraFile::new(250);
        let id = fixture.camera.id.clone();
        let state = state_with(vec![fixture.camera.clone()]);
        let outage = temp_dir("clips");
        let backup = Arc::new(Backup::start(
            outage_client(&outage, &[id.as_str()]),
            Arc::new(Unreachable(ticket_for(vec![clipped(&id, 1, 1)]))),
        ));
        let capture = Capture::start(
            state.clone(),
            backup.clone(),
            id.clone(),
            roomy(),
            false,
            Some("main"),
            Some(ClipSettings::seconds(1, 1)),
        );
        // The camera's pictures arrive (its codec is known) but no event
        // happened: nothing is sealed or kept.
        until(|| capture.info().codec.is_some()).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(kept(&backup), 0, "nothing between events");
        assert_eq!(capture.info().problem, None);

        // Motion: the pre-roll and what follows are sealed.
        let hub = Arc::clone(&state.read().await.events);
        let motion = hub.start(crate::events::NewEvent::new(
            Some(id.clone()),
            nw_core::event::EventKind::Motion,
            nw_core::event::EventSource::Builtin,
        ));
        until(|| kept(&backup) > 0).await;
        hub.end(motion.id);

        // An event of another camera, or not motion or a detection, starts
        // nothing (checked on the pure gate's input filter).
        let mut other = motion.clone();
        other.camera_id = Some("another".into());
        assert!(!starts_clips(&other, &id));
        let mut offline = motion.clone();
        offline.kind = nw_core::event::EventKind::CameraOffline;
        assert!(!starts_clips(&offline, &id));
        assert!(starts_clips(&motion, &id));

        drop_off_thread(capture).await;
        backup.stop().await;
        let _ = std::fs::remove_dir_all(outage);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_renewed_ticket_switches_event_clips_on_and_off_without_restarting_the_capture() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        let dir = temp_dir("clip-switch");
        let node = CloudNode::open(dir.join("node")).unwrap();
        let source = BackupSource {
            state: state_with(vec![]),
            outage_dir: dir.join("outage"),
            status: Arc::new(BackupStatus::default()),
            approvals: nothing_approved(&dir),
        };
        let mut running: Option<Running> = None;
        let continuous = grant("cam-a", Some("main"), false, Limits::P1080_10);
        apply(
            &node,
            &source,
            &mut running,
            assignment(ticket_for(vec![continuous.clone()]), None),
        )
        .unwrap();
        let first = Arc::clone(&running.as_ref().unwrap().captures["cam-a"].clips);
        assert_eq!(first.take_change(), None, "continuous: nothing to set up");
        let shown = report(&running, None);
        assert_eq!(shown.cameras[0].mode, BackupMode::Continuous);
        let json = serde_json::to_value(&shown.cameras[0]).unwrap();
        for absent in ["mode", "pre_roll_s", "post_roll_s", "trip"] {
            assert!(
                json.get(absent).is_none(),
                "continuous reports as before: {json}"
            );
        }

        // Event clips, with a trip: the same capture switches.
        let mut events = CameraGrant {
            mode: BackupMode::Events,
            pre_roll_s: Some(8),
            post_roll_s: None,
            trip_name: Some("  Away\u{7} for the weekend ".into()),
            trip_ends_at_ms: Some(crate::events::now_ms() + 3_600_000),
            ..continuous.clone()
        };
        apply(
            &node,
            &source,
            &mut running,
            assignment(ticket_for(vec![events.clone()]), None),
        )
        .unwrap();
        let capture = &running.as_ref().unwrap().captures["cam-a"];
        assert!(Arc::ptr_eq(&first, &capture.clips), "not restarted");
        let camera = report(&running, None).cameras[0].clone();
        assert_eq!(camera.mode, BackupMode::Events);
        assert_eq!((camera.pre_roll_s, camera.post_roll_s), (Some(8), Some(15)));
        let trip = camera.trip.clone().unwrap();
        assert_eq!(trip.name.as_deref(), Some("Away  for the weekend"));
        let json = serde_json::to_value(&camera).unwrap();
        assert_eq!(json["mode"], "events");
        assert_eq!(json["trip"]["name"], "Away  for the weekend");

        // A trip that has ended is not shown.
        events.trip_ends_at_ms = Some(crate::events::now_ms() - 1);
        apply(
            &node,
            &source,
            &mut running,
            assignment(ticket_for(vec![events]), None),
        )
        .unwrap();
        assert_eq!(report(&running, None).cameras[0].trip, None);

        // Back to continuous: still the same capture.
        apply(
            &node,
            &source,
            &mut running,
            assignment(ticket_for(vec![continuous]), None),
        )
        .unwrap();
        let capture = &running.as_ref().unwrap().captures["cam-a"];
        assert!(Arc::ptr_eq(&first, &capture.clips));
        assert_eq!(
            report(&running, None).cameras[0].mode,
            BackupMode::Continuous
        );
        stop_running(&mut running).await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_continuous_capture_never_sets_up_clips_and_changes_are_seen_once() {
        let control = ClipControl::new(None);
        assert_eq!(control.take_change(), None);
        control.set(None);
        assert_eq!(control.take_change(), None, "the same plan is no change");
        let clips = Some(ClipSettings::seconds(5, 15));
        control.set(clips);
        assert_eq!(control.take_change(), Some(clips));
        assert_eq!(control.take_change(), None, "seen once");
        control.set(None);
        assert_eq!(control.take_change(), Some(None));
        // A capture that starts clipped sets up at once.
        assert_eq!(ClipControl::new(clips).take_change(), Some(clips));
    }

    #[test]
    fn a_trip_is_read_from_its_grant_and_shown_while_it_goes_on() {
        let base = grant("c", None, false, Limits::P1080_10);
        assert_eq!(TripReport::of(&base), None, "no trip");
        let blank = CameraGrant {
            trip_name: Some(" \n ".into()),
            ..base.clone()
        };
        assert_eq!(TripReport::of(&blank), None, "a blank name is no trip");
        let long = CameraGrant {
            trip_name: Some("x".repeat(500)),
            ..base.clone()
        };
        assert_eq!(
            TripReport::of(&long).unwrap().name.unwrap().chars().count(),
            TRIP_NAME_CHARS
        );
        let until = CameraGrant {
            trip_ends_at_ms: Some(1_000),
            ..base
        };
        let trip = TripReport::of(&until).unwrap();
        assert_eq!(trip.name, None);
        assert!(trip.going_on(999) && !trip.going_on(1_000));
        assert!(TripReport::default().going_on(i64::MAX), "no end: going on");
    }

    #[test]
    fn a_plan_names_main_or_sub_or_neither() {
        let main = Limits::P1080_10;
        assert_eq!(named(&grant("c", Some("main"), false, main)), Some("main"));
        assert_eq!(named(&grant("c", Some("sub"), false, main)), Some("sub"));
        assert_eq!(named(&grant("c", Some("third"), false, main)), None);
        assert_eq!(named(&grant("c", None, false, main)), None);
    }

    #[test]
    fn waiting_ends_early_when_asked_to_stop() {
        let stop = AtomicBool::new(true);
        assert!(wait(&stop, Duration::from_secs(30)));
        let go = AtomicBool::new(false);
        assert!(!wait(&go, Duration::from_millis(1)));
    }

    #[test]
    fn the_outage_folder_is_private_to_the_test_process() {
        let dir = default_outage_dir();
        assert!(dir.starts_with(std::env::temp_dir()));
        assert!(dir
            .to_string_lossy()
            .contains(&std::process::id().to_string()));
    }

    fn sound_unit(caps: &gstreamer::Caps, i: u64) -> crate::streams::SharedUnit {
        let mut buffer = gstreamer::Buffer::from_mut_slice(vec![0x7fu8; 160]);
        buffer
            .get_mut()
            .unwrap()
            .set_pts(gstreamer::ClockTime::from_mseconds(i * 20));
        crate::streams::SharedUnit {
            media: Media::Audio,
            buffer,
            caps: caps.clone(),
            arrived_us: 1_000_000_000 + i as i64 * 20_000,
            frame: None,
        }
    }

    #[test]
    fn sound_is_converted_to_aac_for_the_sealed_objects_and_unusable_sound_is_said_once() {
        gstreamer::init().unwrap();
        let mut state = SoundState::None;

        // Sound that cannot be backed up: failed once, nothing to seal.
        let odd = gstreamer::Caps::builder("audio/x-unknown").build();
        assert!(sound_frames(&mut state, "cam", &sound_unit(&odd, 0)).is_none());
        assert!(matches!(&state, SoundState::Failed(caps) if *caps == odd));
        assert!(sound_frames(&mut state, "cam", &sound_unit(&odd, 1)).is_none());

        let encoder = ["voaacenc", "fdkaacenc", "avenc_aac", "faac"]
            .iter()
            .any(|name| gstreamer::ElementFactory::find(name).is_some());
        if !encoder || gstreamer::ElementFactory::find("alawdec").is_none() {
            eprintln!("no AAC encoder or G.711 decoder here: skipped");
            return;
        }
        let alaw = gstreamer::Caps::builder("audio/x-alaw")
            .field("rate", 8000i32)
            .field("channels", 1i32)
            .build();
        let mut converted = None;
        for i in 0..400 {
            converted = sound_frames(&mut state, "cam", &sound_unit(&alaw, i));
            if converted.is_some() {
                break;
            }
            // The encoder may need a moment before its first frame.
            if i >= 150 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(matches!(&state, SoundState::Ready(caps, _) if *caps == alaw));
        if let Some((format, frames)) = converted {
            assert_eq!(format.codec, Codec::Aac);
            assert!(!frames.is_empty());
            // The objects' sound track is made from its AudioSpecificConfig.
            assert!(audio_config("cam", &format).is_some());
        }
    }

    #[test]
    fn an_aac_format_gives_the_sealed_objects_their_sound_track() {
        let format = |codec_data: Option<&str>| TrackFormat {
            codec: Codec::Aac,
            width: None,
            height: None,
            sample_rate: Some(44_100),
            channels: Some(2),
            codec_data: codec_data.map(str::to_owned),
            sealed: None,
        };
        // AAC-LC, 44.1 kHz, stereo.
        assert!(audio_config("cam", &format(Some("EhA="))).is_some());
        // No configuration, or one that is not AAC's: no sound track.
        assert!(audio_config("cam", &format(None)).is_none());
        assert!(audio_config("cam", &format(Some("not base64"))).is_none());
        assert!(audio_config("cam", &format(Some("AAA="))).is_none());
    }

    /// `NW_BACKUP_DEV_ASSIGNMENT` is process-wide: everything that reads it
    /// (the dev file, the plan check loop) is in this one test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_plan_check_follows_the_development_assignment_file() {
        let _env = DEV_ASSIGNMENT_ENV.lock().await;
        let dir = temp_dir("loop");
        let file = dir.join("assignment.json");
        let node = CloudNode::open(dir.join("node")).unwrap();

        // Unlinked and without a file: asking the portal fails, plainly.
        assert!(fetch(&node).await.is_err());

        std::env::set_var("NW_BACKUP_DEV_ASSIGNMENT", &file);
        // Missing file, then a file that is not JSON, then no plan.
        let missing = fetch(&node).await.unwrap_err();
        assert!(missing.contains("assignment.json"), "{missing}");
        std::fs::write(&file, "not json").unwrap();
        assert!(fetch(&node).await.is_err());
        std::fs::write(&file, r#"{"backup": null}"#).unwrap();
        assert_eq!(fetch(&node).await, Ok(None));
        let plan = serde_json::json!({"backup": {
            "ticket": ticket_for(vec![grant("cam-x", Some("main"), false, Limits::P1080_10)]),
            "ingest": {"name": "ingest.example.com", "tcp": "127.0.0.1:1"}
        }});
        std::fs::write(&file, plan.to_string()).unwrap();
        assert!(fetch(&node).await.unwrap().is_some());

        let run = |file_text: Option<String>| {
            let dir = dir.clone();
            let node = node.shared();
            async move {
                if let Some(text) = file_text {
                    std::fs::write(dir.join("assignment.json"), text).unwrap();
                }
                let status = Arc::new(BackupStatus::default());
                let source = BackupSource {
                    state: state_with(vec![]),
                    outage_dir: dir.join("outage"),
                    status: status.clone(),
                    approvals: nothing_approved(&dir),
                };
                let (stop, stopped) = watch::channel(false);
                let task = tokio::spawn(run_loop(node, source, stopped));
                (status, stop, task)
            }
        };
        let finish = |stop: watch::Sender<bool>, task: tokio::task::JoinHandle<()>| async move {
            stop.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("the loop stops")
                .unwrap();
        };

        // No camera has a plan.
        let (status, stop, task) = run(Some(r#"{"backup": null}"#.into())).await;
        until(|| status.report().problem.as_deref() == Some("No camera has a backup plan.")).await;
        assert_eq!(status.report().state, "off");
        finish(stop, task).await;

        // A ticket that cannot be read.
        let junk = serde_json::json!({"backup": {
            "ticket": "junk", "ingest": {"name": "ingest.example.com", "tcp": "127.0.0.1:1"}
        }});
        let (status, stop, task) = run(Some(junk.to_string())).await;
        until(|| {
            status.report().problem.as_deref() == Some("The backup ticket could not be read.")
        })
        .await;
        finish(stop, task).await;

        // A plan for a camera this recorder lacks: running, with the camera's problem.
        let (status, stop, task) = run(Some(plan.to_string())).await;
        until(|| {
            let report = status.report();
            report.state != "off" && report.cameras.iter().any(|c| c.problem.is_some())
        })
        .await;
        let report = status.report();
        assert_eq!(report.cameras[0].camera_id, "cam-x");
        assert!(report.cameras[0].trouble.is_some());
        finish(stop, task).await;

        // A failed check keeps the loop alive without a report of its own.
        let (status, stop, task) = run(Some("not json".into())).await;
        until(|| {
            let report = status.report();
            report.state == "off" && report.problem.is_none()
        })
        .await;
        finish(stop, task).await;

        std::env::remove_var("NW_BACKUP_DEV_ASSIGNMENT");
        let _ = std::fs::remove_dir_all(dir);
    }
}
