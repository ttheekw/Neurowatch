//! Evidence packs: an incident's footage from one or more cameras, made in
//! one step into a self-contained, signed folder or `.zip` archive to hand
//! over (police, insurers, lawyers).
//!
//! A pack holds:
//!
//! - `clips/`: one MP4 per camera with recordings in the range (and its
//!   drawings file, when it has one), named as single exports are;
//! - `contact-sheet.jpg`: stills from the clips, labelled ([`contact_sheet`]);
//! - `summary.json` and `summary.txt` ([`summary`]): the incident, the range
//!   in the recorder's time zone and in UTC, each camera's clip or why it has
//!   none, each camera's clock ([`clock`]) and the events in the range;
//! - `evidence-pack.manifest.json` and `.sig`: every other file's checksum,
//!   signed with the recorder's export key ([`crate::export::signing`]).
//!
//! Making one is a read-only background job, like a single export but in a
//! slot of its own ([`MAX_RUNNING_PACKS`]): it never takes the place of an
//! alert clip or a single export, and its cameras are exported one after
//! another on one low-priority thread, so live view and recording are not
//! held up. It only reads recordings (never changes them), and stops soon
//! after it is cancelled. A camera without footage, or whose clip cannot be
//! made, is noted in the summary rather than failing the pack; a camera
//! whose exports are watermarked is left out (and noted) rather than
//! exported without its watermark. When signing fails the pack is saved
//! unsigned, saying why: the footage matters more than the proof.

pub mod clock;
pub mod contact_sheet;
pub mod layout;
pub mod summary;
pub mod verify;
pub mod zip;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use nw_core::encoded::VideoCodec;
use nw_core::event::EventRecord;
use serde::{Deserialize, Serialize};

use super::remux::{self, VideoPlan};
use super::watermark::{self, Burn, Made, Position, Watermark};
use super::{signing, ExportError, ExportService, PROGRESS_SCALE};
use crate::playback::session::PlaybackSegment;
use clock::ClockResults;

/// Most cameras in one pack.
pub const MAX_PACK_CAMERAS: usize = 16;
/// Packs made at once. Their own slot: single exports and alert clips keep
/// theirs.
pub const MAX_RUNNING_PACKS: usize = 1;
/// Finished packs whose status is kept for polling.
const KEPT_FINISHED: usize = 16;
/// Longest title and notes (characters).
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_NOTES_CHARS: usize = 4_000;
/// Most events a pack's summary lists.
pub const MAX_EVENTS: u32 = 500;
/// Shares of the progress bar: the clips, then stills and the rest.
const CLIPS_SHARE: f64 = 0.85;
const STILLS_SHARE: f64 = 0.07;

/// A folder, or one `.zip` archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackFormat {
    Folder,
    Zip,
}

/// How the clips' video is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compatibility {
    /// H.264 MP4 that plays anywhere: H.264 copied, H.265 converted.
    H264,
    /// The recorded video copied as it is (fast).
    Original,
}

/// What the pack was made from (`summary.json` `source`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackSource {
    /// `event`, `review_item`, `bookmark` or `custom`.
    pub kind: String,
    pub event_ids: Vec<i64>,
}

impl PackSource {
    pub const KINDS: [&'static str; 4] = ["event", "review_item", "bookmark", "custom"];
}

/// One camera of a pack, as asked.
#[derive(Debug, Clone)]
pub struct PackCamera {
    pub id: String,
    pub name: String,
    /// Its recordings overlapping the range, oldest first.
    pub segments: Vec<PlaybackSegment>,
    /// Its exports' watermark ([`watermark::for_camera`]).
    pub watermark: Option<Watermark>,
    /// It has ONVIF set up (its clock can be asked).
    pub has_onvif: bool,
}

/// What to put in a pack.
#[derive(Debug, Clone)]
pub struct PackRequest {
    pub cameras: Vec<PackCamera>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub title: String,
    pub notes: String,
    pub format: PackFormat,
    pub compatibility: Compatibility,
    /// Draw each picture's recorded time onto the clips.
    pub burn_timestamp: bool,
    pub source: PackSource,
    /// The pack folder or `.zip` to make (absolute); `None`: a new name in
    /// [`crate::export::default_export_dir`].
    pub output: Option<PathBuf>,
    /// The recorder's name (its site name), which signs the pack.
    pub recorder_name: String,
    /// Who asked (the signed-in user).
    pub exported_by: String,
    /// The events of the range, and whether there were more.
    pub events: Vec<EventRecord>,
    pub events_truncated: bool,
    /// The cameras' clocks, filled in while the pack is made.
    pub clocks: ClockResults,
}

impl PackRequest {
    /// Refuse what cannot make a pack.
    pub fn validate(&self) -> Result<(), ExportError> {
        if self.cameras.is_empty() || self.cameras.len() > MAX_PACK_CAMERAS {
            return Err(ExportError::Invalid(format!(
                "Choose 1 to {MAX_PACK_CAMERAS} cameras for an evidence pack"
            )));
        }
        let mut seen = std::collections::HashSet::new();
        if !self.cameras.iter().all(|camera| seen.insert(&camera.id)) {
            return Err(ExportError::Invalid(
                "A camera is chosen twice for the evidence pack".into(),
            ));
        }
        super::validate_range(self.start_ms, self.end_ms)?;
        if self.title.chars().count() > MAX_TITLE_CHARS {
            return Err(ExportError::Invalid(format!(
                "The title can be at most {MAX_TITLE_CHARS} characters"
            )));
        }
        if self.notes.chars().count() > MAX_NOTES_CHARS {
            return Err(ExportError::Invalid(format!(
                "The notes can be at most {MAX_NOTES_CHARS} characters"
            )));
        }
        if !PackSource::KINDS.contains(&self.source.kind.as_str()) {
            return Err(ExportError::Invalid(
                "The pack's source must be event, review_item, bookmark or custom".into(),
            ));
        }
        if self.cameras.iter().all(|camera| camera.segments.is_empty()) {
            return Err(ExportError::NoRecordings);
        }
        Ok(())
    }
}

/// A clip made again as H.264 is this wide and high for the space estimate;
/// a larger camera is caught while the pack is made ([`Space`]).
const ASSUMED_SIZE: (u32, u32) = (1920, 1080);

impl PackRequest {
    /// About how large the clips will be. Converted ones are larger than the
    /// H.265 they are made from.
    fn estimated_bytes(&self) -> u64 {
        let (width, height) = ASSUMED_SIZE;
        let bytes_per_ms = u64::from(watermark::export_kbps(width, height)) / 8;
        self.cameras
            .iter()
            .map(|camera| {
                let recorded = super::estimated_bytes(&camera.segments, self.start_ms, self.end_ms);
                let covered: i64 = camera
                    .segments
                    .iter()
                    .map(|s| (s.end_ts.min(self.end_ms) - s.start_ts.max(self.start_ms)).max(0))
                    .sum();
                let encoded = bytes_per_ms.saturating_mul(u64::try_from(covered).unwrap_or(0));
                if self.burn_timestamp || camera.watermark.is_some() {
                    recorded.max(encoded)
                } else if self.compatibility == Compatibility::H264 {
                    // Copied when the camera sends H.264.
                    recorded.max(encoded.min(recorded.saturating_mul(2)))
                } else {
                    recorded
                }
            })
            .sum()
    }
}

/// Watches the drive a pack is written to: recording may use the same one,
/// so a pack stops well before it is full.
struct Space<'a> {
    job: &'a PackJob,
    dir: PathBuf,
    looked: std::time::Instant,
}

/// How often the free space is looked at while a clip is made.
const SPACE_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

impl<'a> Space<'a> {
    fn new(job: &'a PackJob) -> Self {
        let dir = job.path.parent().unwrap_or(Path::new("/")).to_path_buf();
        Self {
            job,
            dir,
            looked: std::time::Instant::now(),
        }
    }

    /// Stop the pack when the drive is almost full.
    fn look(&mut self) {
        if self.looked.elapsed() < SPACE_EVERY {
            return;
        }
        self.looked = std::time::Instant::now();
        let free = crate::storage_drives::space(&self.dir.to_string_lossy());
        if let Some((_, available)) = free {
            self.check(available);
        }
    }

    fn check(&self, available: u64) {
        if available < super::SPACE_MARGIN_BYTES {
            self.job.full.store(true, Ordering::Relaxed);
            self.job.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// One camera of a pack, as its status reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackCameraStatus {
    pub id: String,
    pub name: String,
    /// `pending`, `running`, `done`, `no_recordings`, `skipped` or `failed`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A pack's state as clients see it (`export.pack_status`).
#[derive(Debug, Clone, Serialize)]
pub struct PackStatus {
    pub job_id: String,
    /// Always `evidence_pack`.
    pub kind: &'static str,
    /// `running`, `done`, `failed` or `cancelled`.
    pub state: &'static str,
    /// 0.0 – 1.0.
    pub progress: f64,
    /// `preparing`, `exporting`, `stills`, `summary`, `signing`,
    /// `archiving` or `finished`.
    pub step: &'static str,
    /// The camera being exported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_camera_id: Option<String>,
    pub camera_ids: Vec<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub created_ms: i64,
    pub format: PackFormat,
    /// The pack folder or `.zip`.
    pub path: String,
    pub cameras: Vec<PackCameraStatus>,
    /// Done: files in the pack (its manifest and signature included).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Done: signed (with which key) or why not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<signing::SignatureStatus>,
    /// What the reader of the pack should know (cameras left out, video
    /// not converted, no contact sheet).
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// A camera of the pack is watermarked; absent when none is.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub watermarked: bool,
}

#[derive(Debug, Clone)]
enum PackState {
    Running,
    Done {
        file_count: usize,
        size_bytes: u64,
        signature: signing::SignatureStatus,
    },
    Failed(String),
    Cancelled,
}

/// What a running pack is doing.
struct Live {
    step: &'static str,
    step_camera_id: Option<String>,
    cameras: Vec<PackCameraStatus>,
    warnings: Vec<String>,
}

pub(crate) struct PackJob {
    id: String,
    camera_ids: Vec<String>,
    start_ms: i64,
    end_ms: i64,
    created_ms: i64,
    format: PackFormat,
    path: PathBuf,
    watermarked: bool,
    cancel: AtomicBool,
    /// Stopped because the drive was almost full.
    full: AtomicBool,
    progress: AtomicU32,
    live: Mutex<Live>,
    state: Mutex<PackState>,
}

impl PackJob {
    fn running(&self) -> bool {
        self.state
            .lock()
            .map(|state| matches!(*state, PackState::Running))
            .unwrap_or(false)
    }

    fn finish(&self, outcome: PackState) {
        if let Ok(mut live) = self.live.lock() {
            live.step = "finished";
            live.step_camera_id = None;
        }
        if let Ok(mut state) = self.state.lock() {
            *state = outcome;
        }
    }

    fn report(&self, fraction: f64) {
        let scaled = (fraction.clamp(0.0, 0.999) * PROGRESS_SCALE) as u32;
        self.progress.fetch_max(scaled, Ordering::Relaxed);
    }

    fn set_step(&self, step: &'static str, camera: Option<&str>) {
        if let Ok(mut live) = self.live.lock() {
            live.step = step;
            live.step_camera_id = camera.map(str::to_owned);
        }
    }

    fn set_camera(&self, id: &str, state: &'static str, note: Option<String>) {
        if let Ok(mut live) = self.live.lock() {
            if let Some(camera) = live.cameras.iter_mut().find(|camera| camera.id == id) {
                camera.state = state;
                camera.note = note;
            }
        }
    }

    fn warn(&self, warning: String) {
        tracing::info!(job_id = %self.id, %warning, "Evidence pack note");
        if let Ok(mut live) = self.live.lock() {
            live.warnings.push(warning);
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub(crate) fn status(&self) -> PackStatus {
        let state = self
            .state
            .lock()
            .map(|state| state.clone())
            .unwrap_or_else(|_| PackState::Failed("pack state unavailable".into()));
        let (step, step_camera_id, cameras, warnings) = self
            .live
            .lock()
            .map(|live| {
                (
                    live.step,
                    live.step_camera_id.clone(),
                    live.cameras.clone(),
                    live.warnings.clone(),
                )
            })
            .unwrap_or(("finished", None, Vec::new(), Vec::new()));
        let mut status = PackStatus {
            job_id: self.id.clone(),
            kind: verify::KIND,
            state: "running",
            progress: f64::from(self.progress.load(Ordering::Relaxed)) / PROGRESS_SCALE,
            step,
            step_camera_id,
            camera_ids: self.camera_ids.clone(),
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            created_ms: self.created_ms,
            format: self.format,
            path: self.path.to_string_lossy().into_owned(),
            cameras,
            file_count: None,
            size_bytes: None,
            signature: None,
            warnings,
            error: None,
            watermarked: self.watermarked,
        };
        match state {
            PackState::Running => {}
            PackState::Done {
                file_count,
                size_bytes,
                signature,
            } => {
                status.state = "done";
                status.progress = 1.0;
                status.file_count = Some(file_count);
                status.size_bytes = Some(size_bytes);
                status.signature = Some(signature);
            }
            PackState::Failed(error) => {
                status.state = "failed";
                status.error = Some(error);
            }
            PackState::Cancelled => status.state = "cancelled",
        }
        status
    }
}

/// The packs of one service, oldest first.
#[derive(Default)]
pub(crate) struct PackJobs {
    by_id: HashMap<String, Arc<PackJob>>,
    order: VecDeque<String>,
}

impl PackJobs {
    fn running(&self) -> impl Iterator<Item = &Arc<PackJob>> {
        self.by_id.values().filter(|job| job.running())
    }

    /// Drop the oldest finished packs beyond [`KEPT_FINISHED`].
    fn forget_old(&mut self) {
        let finished = self
            .order
            .iter()
            .filter(|id| self.by_id.get(*id).is_some_and(|job| !job.running()))
            .count();
        let mut excess = finished.saturating_sub(KEPT_FINISHED);
        let mut kept = VecDeque::with_capacity(self.order.len());
        for id in self.order.drain(..) {
            let finished = self.by_id.get(&id).is_some_and(|job| !job.running());
            if finished && excess > 0 {
                excess -= 1;
                self.by_id.remove(&id);
            } else {
                kept.push_back(id);
            }
        }
        self.order = kept;
    }
}

impl ExportService {
    /// Start making the pack `request` asks for. Returns its status.
    pub fn start_pack(&self, request: PackRequest) -> Result<PackStatus, ExportError> {
        request.validate()?;
        let name = layout::pack_name(&request.title, request.start_ms, request.format);
        let path = layout::resolve(
            request.output.as_deref(),
            &super::default_export_dir(),
            &name,
            request.format,
        )?;
        if let Some(dir) = path.parent() {
            super::check_space(dir, request.estimated_bytes())?;
        }
        let job = {
            let mut packs = self
                .packs
                .lock()
                .map_err(|_| ExportError::Output("evidence pack jobs unavailable".into()))?;
            if packs.running().count() >= MAX_RUNNING_PACKS {
                return Err(ExportError::Invalid(
                    "Another evidence pack is being made; try again when it finishes".into(),
                ));
            }
            let job = Arc::new(PackJob {
                id: uuid::Uuid::new_v4().to_string(),
                camera_ids: request.cameras.iter().map(|c| c.id.clone()).collect(),
                start_ms: request.start_ms,
                end_ms: request.end_ms,
                created_ms: super::now_ms(),
                format: request.format,
                path: path.clone(),
                watermarked: request.cameras.iter().any(|c| c.watermark.is_some()),
                cancel: AtomicBool::new(false),
                full: AtomicBool::new(false),
                progress: AtomicU32::new(0),
                live: Mutex::new(Live {
                    step: "preparing",
                    step_camera_id: None,
                    cameras: request
                        .cameras
                        .iter()
                        .map(|camera| PackCameraStatus {
                            id: camera.id.clone(),
                            name: camera.name.clone(),
                            state: "pending",
                            note: None,
                        })
                        .collect(),
                    warnings: Vec::new(),
                }),
                state: Mutex::new(PackState::Running),
            });
            packs.by_id.insert(job.id.clone(), Arc::clone(&job));
            packs.order.push_back(job.id.clone());
            packs.forget_old();
            job
        };
        let worker = Worker {
            job: Arc::clone(&job),
            key: self.signing_key.clone(),
            history: self.history.clone(),
            unfinished: self.unfinished.clone(),
        };
        std::thread::Builder::new()
            .name("nw-evidence-pack".into())
            .spawn(move || worker.run(request))
            .map_err(|error| {
                job.finish(PackState::Failed(error.to_string()));
                ExportError::Io(error)
            })?;
        tracing::info!(
            job_id = %job.id,
            cameras = job.camera_ids.len(),
            start_ms = job.start_ms,
            end_ms = job.end_ms,
            path = %job.path.display(),
            "Evidence pack started"
        );
        Ok(job.status())
    }

    pub fn pack_status(&self, job_id: &str) -> Option<PackStatus> {
        let packs = self.packs.lock().ok()?;
        packs.by_id.get(job_id).map(|job| job.status())
    }

    /// Every kept pack, oldest first.
    pub fn pack_list(&self) -> Vec<PackStatus> {
        let Ok(packs) = self.packs.lock() else {
            return Vec::new();
        };
        packs
            .order
            .iter()
            .filter_map(|id| packs.by_id.get(id))
            .map(|job| job.status())
            .collect()
    }

    /// Ask a pack to stop; `false` when there is no such pack or it ended.
    pub fn pack_cancel(&self, job_id: &str) -> bool {
        let Ok(packs) = self.packs.lock() else {
            return false;
        };
        match packs.by_id.get(job_id) {
            Some(job) if job.running() => {
                job.cancel.store(true, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    /// Stop every pack being made (backend shutdown).
    pub(crate) fn cancel_all_packs(&self) {
        if let Ok(packs) = self.packs.lock() {
            for job in packs.by_id.values() {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// Lower the calling thread's priority, so a pack gives way to recording and
/// live view. Best effort.
fn lower_priority() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain system calls on the calling thread; no memory is
        // shared with them.
        let result = unsafe {
            let thread = libc::syscall(libc::SYS_gettid) as libc::id_t;
            libc::setpriority(libc::PRIO_PROCESS, thread, 10)
        };
        if result != 0 {
            tracing::debug!("Evidence pack: the thread's priority could not be lowered");
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: the pseudo handle of the calling thread needs no closing.
        let result = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        if result == 0 {
            tracing::debug!("Evidence pack: the thread's priority could not be lowered");
        }
    }
}

/// A clip made for the pack.
struct Clip {
    camera: usize,
    name: String,
    analytics: Option<String>,
    summary: remux::RemuxSummary,
    video: &'static str,
}

/// One camera's outcome.
struct Outcome {
    state: &'static str,
    notes: Vec<String>,
    clip: Option<Clip>,
}

impl Outcome {
    fn without_clip(state: &'static str, note: String) -> Self {
        Self {
            state,
            notes: vec![note],
            clip: None,
        }
    }
}

/// Why a clip could not be converted or drawn on.
const NO_ENCODER_NOTE: &str = "no hardware or system H.264 encoder works on this computer";

/// The first sentence of `why`, for a note.
fn short_reason(why: &str) -> &str {
    let first = why.split(": ").next().unwrap_or(why);
    if first.trim().is_empty() {
        "none was found"
    } else {
        first.trim_end_matches('.')
    }
}

fn codec_code(codec: Option<VideoCodec>) -> Option<&'static str> {
    codec.map(VideoCodec::code)
}

/// The pack's thread.
struct Worker {
    job: Arc<PackJob>,
    key: Option<PathBuf>,
    history: Option<Arc<crate::plugin_host::history::History>>,
    unfinished: Option<layout::Unfinished>,
}

impl Worker {
    fn run(self, request: PackRequest) {
        lower_priority();
        let job = &self.job;
        if let Some(note) = &self.unfinished {
            note.begin(&job.path);
        }
        let outcome = self.make(&request);
        let state = match outcome {
            Ok(done) => {
                tracing::info!(job_id = %job.id, path = %job.path.display(), "Evidence pack finished");
                done
            }
            Err(ExportError::Cancelled) if job.full.load(Ordering::Relaxed) => {
                tracing::warn!(job_id = %job.id, "Evidence pack stopped: the drive is almost full");
                PackState::Failed(
                    "The drive it is saved to is almost full; free some space or choose another \
                     folder"
                        .into(),
                )
            }
            Err(ExportError::Cancelled) => {
                tracing::info!(job_id = %job.id, "Evidence pack cancelled");
                PackState::Cancelled
            }
            Err(error) => {
                tracing::warn!(job_id = %job.id, %error, "Evidence pack failed");
                PackState::Failed(error.to_string())
            }
        };
        if !matches!(state, PackState::Done { .. }) {
            layout::clean_up(&job.path);
        }
        if let Some(note) = &self.unfinished {
            note.end();
        }
        job.finish(state);
    }

    fn make(&self, request: &PackRequest) -> Result<PackState, ExportError> {
        let job = &self.job;
        let staging = layout::make_staging(&job.path)?;
        let exported_at_ms = super::now_ms();

        // One encoder for the pack, when a clip may need one.
        let needs_encoder = request.compatibility == Compatibility::H264
            || request.burn_timestamp
            || request
                .cameras
                .iter()
                .any(|camera| camera.watermark.is_some());
        let encoder = if needs_encoder {
            job.set_step("preparing", None);
            watermark::choose_h264_encoder()
        } else {
            Err(String::new())
        };
        if job.cancelled() {
            return Err(ExportError::Cancelled);
        }
        job.report(0.02);

        let mut names = layout::ClipNames::default();
        let mut outcomes = Vec::with_capacity(request.cameras.len());
        let count = request.cameras.len().max(1) as f64;
        let mut space = Space::new(job);
        for (index, camera) in request.cameras.iter().enumerate() {
            if job.cancelled() {
                return Err(ExportError::Cancelled);
            }
            job.set_step("exporting", Some(&camera.id));
            job.set_camera(&camera.id, "running", None);
            let base = 0.02 + (CLIPS_SHARE - 0.02) * index as f64 / count;
            let mut progress = |fraction: f64| {
                space.look();
                job.report(base + (CLIPS_SHARE - 0.02) * fraction.clamp(0.0, 1.0) / count);
            };
            let outcome = self.camera_clip(
                request,
                index,
                &staging,
                encoder.as_deref().map_err(String::as_str),
                exported_at_ms,
                &mut names,
                &mut progress,
            )?;
            let note = (!outcome.notes.is_empty()).then(|| outcome.notes.join(" "));
            job.set_camera(&camera.id, outcome.state, note);
            if !outcome.notes.is_empty() {
                job.warn(format!("{}: {}", camera.name, outcome.notes.join(" ")));
            }
            outcomes.push(outcome);
        }
        if outcomes.iter().all(|outcome| outcome.clip.is_none()) {
            let reasons: Vec<String> = request
                .cameras
                .iter()
                .zip(&outcomes)
                .map(|(camera, outcome)| format!("{}: {}", camera.name, outcome.notes.join(" ")))
                .collect();
            return Err(ExportError::Output(format!(
                "No clip could be made for the evidence pack ({})",
                reasons.join("; ")
            )));
        }

        // The contact sheet.
        job.set_step("stills", None);
        let sheet = self.contact_sheet(request, &outcomes, &staging);
        if let Err(why) = &sheet {
            job.warn(format!("No contact sheet: {why}"));
        }
        if job.cancelled() {
            return Err(ExportError::Cancelled);
        }
        job.report(CLIPS_SHARE + STILLS_SHARE);

        // The summary.
        job.set_step("summary", None);
        let lines = self.summary_lines(request, &outcomes);
        let incident = summary::Incident {
            title: request.title.trim().to_owned(),
            notes: request.notes.trim().to_owned(),
            source_kind: request.source.kind.clone(),
            event_ids: request.source.event_ids.clone(),
            start_ms: request.start_ms,
            end_ms: request.end_ms,
            site_name: request.recorder_name.clone(),
            exported_at_ms,
            exported_by: request.exported_by.clone(),
        };
        let summary_json = summary::json(
            &incident,
            &lines,
            &request.events,
            request.events_truncated,
            sheet
                .as_ref()
                .map(|_| contact_sheet::FILE)
                .map_err(String::as_str),
        );
        let pretty = serde_json::to_vec_pretty(&summary_json)
            .map_err(|error| ExportError::Output(error.to_string()))?;
        std::fs::write(staging.join("summary.json"), pretty)?;
        std::fs::write(staging.join("summary.txt"), summary::text(&summary_json))?;

        // The manifest, signed.
        job.set_step("signing", None);
        let files = layout::files_in(&staging)?;
        let facts = signing::PackFacts {
            recorder_name: request.recorder_name.clone(),
            title: incident.title.clone(),
            notes: incident.notes.clone(),
            requested_start_ms: request.start_ms,
            requested_end_ms: request.end_ms,
            time_zone: summary_json
                .pointer("/range/time_zone/name")
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    summary_json
                        .pointer("/range/time_zone/abbreviation")
                        .and_then(serde_json::Value::as_str)
                })
                .unwrap_or("UTC")
                .to_owned(),
            cameras: self.manifest_cameras(request, &outcomes),
            exported_at_ms,
        };
        let signature = self.sign(&facts, &staging, &files);
        if job.cancelled() {
            return Err(ExportError::Cancelled);
        }
        job.report(0.95);

        // Into place.
        let all_files = layout::files_in(&staging)?;
        let file_count = all_files.len();
        let size_bytes = match request.format {
            PackFormat::Folder => {
                let size = all_files
                    .iter()
                    .map(|name| {
                        std::fs::metadata(signing::pack_path(&staging, name)).map_or(0, |m| m.len())
                    })
                    .sum();
                layout::finish_folder(&staging, &job.path)?;
                size
            }
            PackFormat::Zip => {
                job.set_step("archiving", None);
                // The archive is a second copy until it is complete.
                let size = all_files
                    .iter()
                    .filter_map(|name| std::fs::metadata(signing::pack_path(&staging, name)).ok())
                    .map(|meta| meta.len())
                    .sum::<u64>();
                if let Some((_, free)) = job
                    .path
                    .parent()
                    .and_then(|dir| crate::storage_drives::space(&dir.to_string_lossy()))
                {
                    Space::new(job).check(free.saturating_sub(size));
                }
                zip::archive(
                    &staging,
                    &all_files,
                    &job.path,
                    exported_at_ms,
                    &job.cancel,
                    &mut |fraction| job.report(0.95 + 0.05 * fraction),
                )?;
                let _ = std::fs::remove_dir_all(&staging);
                std::fs::metadata(&job.path).map_or(0, |m| m.len())
            }
        };
        Ok(PackState::Done {
            file_count,
            size_bytes,
            signature,
        })
    }

    /// Make camera `index`'s clip in the staging folder.
    #[allow(clippy::too_many_arguments)]
    fn camera_clip(
        &self,
        request: &PackRequest,
        index: usize,
        staging: &Path,
        encoder: Result<&str, &str>,
        exported_at_ms: i64,
        names: &mut layout::ClipNames,
        progress: &mut dyn FnMut(f64),
    ) -> Result<Outcome, ExportError> {
        let job = &self.job;
        let Some(camera) = request.cameras.get(index) else {
            return Ok(Outcome::without_clip("failed", "Unknown camera.".into()));
        };
        if camera.segments.is_empty() {
            return Ok(Outcome::without_clip(
                "no_recordings",
                "No recordings in this time range.".into(),
            ));
        }
        let mut notes = Vec::new();
        // A watermarked camera is never exported without its watermark (the
        // watermark already shows the picture's time).
        let watermark_burn = match (&camera.watermark, encoder) {
            (Some(mark), Ok(encoder)) => Some(Burn {
                watermark: mark.clone(),
                encoder: encoder.to_owned(),
            }),
            (Some(_), Err(why)) => {
                return Ok(Outcome::without_clip(
                    "skipped",
                    format!(
                        "Left out: this camera's exports are watermarked and {NO_ENCODER_NOTE} \
                         ({}), so it was not exported without its watermark.",
                        short_reason(why)
                    ),
                ))
            }
            (None, _) => None,
        };
        let stamp_burn = match (request.burn_timestamp && watermark_burn.is_none(), encoder) {
            (true, Ok(encoder)) => Some(Burn {
                watermark: Watermark {
                    camera_name: camera.name.clone(),
                    site_name: request.recorder_name.clone(),
                    user: request.exported_by.clone(),
                    made_ms: exported_at_ms,
                    made: Made::Timestamp,
                    position: Position::TopLeft,
                    opacity: watermark::DEFAULT_OPACITY,
                },
                encoder: encoder.to_owned(),
            }),
            (true, Err(_)) => {
                notes.push(format!("The time was not burned in: {NO_ENCODER_NOTE}."));
                None
            }
            (false, _) => None,
        };
        let plain = match (request.compatibility, encoder) {
            (Compatibility::H264, Ok(encoder)) => VideoPlan::H264(encoder),
            _ => VideoPlan::Copy,
        };
        let name = names.take(&super::default_file_name(&camera.name, request.start_ms));
        let clip_path = staging.join(layout::CLIPS).join(&name);
        let part = super::part_path(&clip_path);
        let attempt = |plan: VideoPlan<'_>, progress: &mut dyn FnMut(f64)| {
            let result = remux::remux_planned(
                &camera.segments,
                request.start_ms,
                request.end_ms,
                &part,
                plan,
                &job.cancel,
                progress,
            );
            if result.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            result
        };
        let (planned, video) = match (&watermark_burn, &stamp_burn) {
            (Some(burn), _) => (VideoPlan::Burn(burn), "watermarked"),
            (None, Some(burn)) => (VideoPlan::Burn(burn), "timestamped"),
            (None, None) => (plain, "copied"),
        };
        let mut result = attempt(planned, progress).map(|summary| (summary, video));
        if let (Err(error), Some(_)) = (&result, &stamp_burn) {
            // The time is a help, not a requirement: without it rather than
            // without the clip.
            if !matches!(error, ExportError::Cancelled | ExportError::NoRecordings) {
                notes.push(format!("The time could not be burned in ({error})."));
                result = attempt(plain, progress).map(|summary| (summary, "copied"));
            }
        }
        let (summary, mut video) = match result {
            Ok(done) => done,
            Err(ExportError::Cancelled) => return Err(ExportError::Cancelled),
            Err(ExportError::NoRecordings) => {
                return Ok(Outcome::without_clip(
                    "no_recordings",
                    "No recordings in this time range.".into(),
                ))
            }
            Err(error) => {
                let what = if camera.watermark.is_some() {
                    "Left out: the watermarked clip could not be made"
                } else {
                    "The clip could not be made"
                };
                return Ok(Outcome::without_clip("failed", format!("{what}: {error}.")));
            }
        };
        if video == "copied" && summary.reencoded {
            video = "transcoded";
        }
        if request.compatibility == Compatibility::H264
            && summary.codec == Some(VideoCodec::H265)
            && !summary.reencoded
        {
            notes.push(format!(
                "Copied as recorded (H.265): {NO_ENCODER_NOTE}; play it with a player that reads \
                 H.265."
            ));
        }
        if summary.truncated {
            notes.push("The clip ends early, where the recording changed format.".into());
        }
        if summary.skipped_files > 0 {
            notes.push(format!(
                "{} recording file(s) could not be read and were left out.",
                summary.skipped_files
            ));
        }
        std::fs::rename(&part, &clip_path)?;
        let analytics = self.drawings(camera, &clip_path, &summary);
        Ok(Outcome {
            state: "done",
            notes,
            clip: Some(Clip {
                camera: index,
                name,
                analytics,
                summary,
                video,
            }),
        })
    }

    /// The clip's drawings file, when the camera's analytics drew anything
    /// in its time: its path in the pack.
    fn drawings(
        &self,
        camera: &PackCamera,
        clip_path: &Path,
        summary: &remux::RemuxSummary,
    ) -> Option<String> {
        let history = self.history.as_ref()?;
        let path = clip_path.with_extension("analytics.jsonl");
        match history.write_sidecar(
            &path,
            &camera.id,
            summary.first_ms,
            summary.last_ms,
            &self.job.cancel,
        ) {
            Ok(_) if path.is_file() => path
                .file_name()
                .map(|name| format!("{}/{}", layout::CLIPS, name.to_string_lossy())),
            Ok(_) => None,
            Err(error) => {
                let _ = std::fs::remove_file(&path);
                tracing::info!(camera_id = %camera.id, %error, "Evidence pack: no drawings file");
                None
            }
        }
    }

    fn contact_sheet(
        &self,
        request: &PackRequest,
        outcomes: &[Outcome],
        staging: &Path,
    ) -> Result<usize, String> {
        let mut clips: Vec<&Clip> = outcomes.iter().filter_map(|o| o.clip.as_ref()).collect();
        sort_clips(&mut clips, request);
        let cameras: Vec<contact_sheet::SheetCamera<'_>> = clips
            .iter()
            .filter_map(|clip| {
                let camera = request.cameras.get(clip.camera)?;
                Some(contact_sheet::SheetCamera {
                    name: &camera.name,
                    segments: &camera.segments,
                    first_ms: clip.summary.first_ms,
                    last_ms: clip.summary.last_ms,
                    event_ms: request
                        .events
                        .iter()
                        .filter(|event| event.camera_id.as_deref() == Some(camera.id.as_str()))
                        .map(|event| event.start_ms)
                        .collect(),
                    watermark: camera.watermark.as_ref(),
                })
            })
            .collect();
        let job = &self.job;
        contact_sheet::make(
            &cameras,
            &staging.join(contact_sheet::FILE),
            &job.cancel,
            &mut |fraction| job.report(CLIPS_SHARE + STILLS_SHARE * fraction),
        )
    }

    /// The summary's camera lines: cameras with a clip by its first picture
    /// (then name), then the others by name.
    fn summary_lines(
        &self,
        request: &PackRequest,
        outcomes: &[Outcome],
    ) -> Vec<summary::CameraLine> {
        let mut order: Vec<usize> = (0..request.cameras.len()).collect();
        let first_of = |index: usize| {
            outcomes
                .get(index)
                .and_then(|o| o.clip.as_ref())
                .map(|clip| clip.summary.first_ms)
        };
        let name_of = |index: usize| {
            request
                .cameras
                .get(index)
                .map(|camera| camera.name.to_lowercase())
                .unwrap_or_default()
        };
        order.sort_by(|&a, &b| {
            (first_of(a).is_none(), first_of(a), name_of(a)).cmp(&(
                first_of(b).is_none(),
                first_of(b),
                name_of(b),
            ))
        });
        order
            .into_iter()
            .filter_map(|index| {
                let camera = request.cameras.get(index)?;
                let outcome = outcomes.get(index)?;
                let clip = outcome.clip.as_ref();
                let summary = clip.map(|clip| &clip.summary);
                Some(summary::CameraLine {
                    id: camera.id.clone(),
                    name: camera.name.clone(),
                    clip: clip.map(|clip| format!("{}/{}", layout::CLIPS, clip.name)),
                    analytics: clip.and_then(|clip| clip.analytics.clone()),
                    first_ms: summary.map(|s| s.first_ms),
                    last_ms: summary.map(|s| s.last_ms),
                    duration_ms: summary.map(|s| s.duration_ms),
                    codec_recorded: summary.and_then(|s| codec_code(s.codec)),
                    codec_exported: summary.and_then(|s| {
                        if s.reencoded {
                            Some("h264")
                        } else {
                            codec_code(s.codec)
                        }
                    }),
                    video: clip.map(|clip| clip.video),
                    gaps: summary.map_or(0, |s| s.gaps),
                    skipped_files: summary.map_or(0, |s| s.skipped_files),
                    truncated: summary.is_some_and(|s| s.truncated),
                    notes: outcome.notes.clone(),
                    clock: clock::result_for(&request.clocks, &camera.id, camera.has_onvif),
                })
            })
            .collect()
    }

    /// The manifest's `cameras`: every camera asked for, in the order asked.
    fn manifest_cameras(
        &self,
        request: &PackRequest,
        outcomes: &[Outcome],
    ) -> Vec<serde_json::Value> {
        request
            .cameras
            .iter()
            .zip(outcomes)
            .map(|(camera, outcome)| {
                let clip = outcome
                    .clip
                    .as_ref()
                    .map(|clip| format!("{}/{}", layout::CLIPS, clip.name));
                let mut entry = serde_json::json!({
                    "id": camera.id,
                    "name": camera.name,
                    "clip": clip,
                });
                if let (Some(mark), Some(object), true) = (
                    &camera.watermark,
                    entry.as_object_mut(),
                    outcome.clip.is_some(),
                ) {
                    object.insert(
                        "watermark".into(),
                        serde_json::json!({
                            "opacity": mark.opacity,
                            "position": mark.position.id(),
                            "user": mark.user,
                        }),
                    );
                }
                entry
            })
            .collect()
    }

    /// Write the manifest: signed when the recorder's key can be used, else
    /// unsigned, saying why.
    fn sign(
        &self,
        facts: &signing::PackFacts,
        staging: &Path,
        files: &[String],
    ) -> signing::SignatureStatus {
        let job = &self.job;
        let unsigned = |reason: String| {
            tracing::warn!(job_id = %job.id, %reason, "Evidence pack saved unsigned");
            job.warn(format!("The pack is not signed: {reason}"));
            signing::SignatureStatus::Unsigned { reason }
        };
        let key = match &self.key {
            None => Err("this recorder has no signing key set up".to_owned()),
            Some(path) => signing::load_or_create_key(path).map_err(|error| {
                format!(
                    "the recorder's signing key {} could not be used: {error}",
                    path.display()
                )
            }),
        };
        match &key {
            Ok(key) => match signing::sign_pack(Some(key), facts, staging, files, &job.cancel) {
                Ok(Some(status)) => {
                    if let signing::SignatureStatus::Signed { fingerprint, .. } = &status {
                        tracing::info!(job_id = %job.id, %fingerprint, files = files.len(), "Evidence pack signed");
                    }
                    status
                }
                Ok(None) => unsigned("the manifest was written without a signature".into()),
                Err(error) => {
                    // Still the checksums, without the signature.
                    let _ = signing::sign_pack(None, facts, staging, files, &job.cancel);
                    unsigned(format!("the manifest could not be signed: {error}"))
                }
            },
            Err(reason) => {
                if let Err(error) = signing::sign_pack(None, facts, staging, files, &job.cancel) {
                    tracing::warn!(job_id = %job.id, %error, "Evidence pack manifest could not be written");
                }
                unsigned(reason.clone())
            }
        }
    }
}

/// Clips by their first picture, then camera name.
fn sort_clips(clips: &mut [&Clip], request: &PackRequest) {
    let name = |clip: &Clip| {
        request
            .cameras
            .get(clip.camera)
            .map(|camera| camera.name.to_lowercase())
            .unwrap_or_default()
    };
    clips.sort_by_key(|clip| (clip.summary.first_ms, name(clip)));
}

#[cfg(test)]
mod tests;
