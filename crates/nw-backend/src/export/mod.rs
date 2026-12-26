//! Clip export: a camera's recordings over a time range, saved as one MP4.
//!
//! The engine is independent of who asks, so every client shares it:
//!
//! - the desktop UI, over IPC (`export.start` / `export.status` /
//!   `export.cancel` / `export.list`, [`crate::ipc::export_handler`]);
//! - the web portal later, through the same [`ExportService`] (one per
//!   backend, in [`crate::app_state::AppState::exports`]). The cloud media
//!   contract already names the action (`MediaAction::Export`); a portal
//!   request leaves `output` unset, so the clip lands in
//!   [`default_export_dir`] and never at a path the portal chose.
//!
//! Pieces:
//!
//! - [`ExportRequest`] + [`ExportService::start`]: checks the range and the
//!   destination (and its free space), then runs the job on its own thread.
//! - [`ExportService::status`] / [`ExportService::list`]: progress and
//!   outcome, for polling; [`ExportService::cancel`] stops a job.
//! - [`remux`]: the worker. Video is copied, never re-encoded (see there for
//!   what that means for where a clip starts), except for a camera whose
//!   exports carry a visible [`watermark`]: its pictures are decoded,
//!   watermarked and encoded again, and the export is refused rather than
//!   written without the watermark when that cannot be done.
//!
//! A job writes `<name>.part` next to its destination and renames it once the
//! MP4 is complete, so a failed or cancelled export never leaves a broken
//! file under the chosen name.
//!
//! A desktop export is then signed ([`signing`]): a manifest of its files
//! (the MP4 and any drawings file) and the recorder's signature go beside it.
//! When signing fails the export still succeeds, unsigned, and its status says
//! why: the footage matters more than the proof.
//!
//! An evidence pack ([`pack`], `export.pack_start`) exports several cameras
//! over an incident's range into one signed folder or `.zip`, with a contact
//! sheet and a summary, in a job slot of its own.

pub mod pack;
pub mod remux;
pub mod signing;
#[cfg(test)]
pub(crate) mod testing;
pub mod watermark;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::playback::session::PlaybackSegment;
use remux::RemuxSummary;
pub(crate) use remux::{aac_encoder_description, installed_aac_encoder_description};

/// Longest range one export covers.
pub const MAX_RANGE_MS: i64 = 24 * 60 * 60 * 1000;
pub const MAX_TIMELAPSE_RANGE_MS: i64 = 31 * 24 * 60 * 60 * 1000;
pub const MAX_TIMELAPSE_FRAMES: u64 = 500_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimelapseOptions {
    pub interval_sec: u32,
    pub fps: u32,
}

impl TimelapseOptions {
    pub fn validate(self, start_ms: i64, end_ms: i64) -> Result<(), ExportError> {
        if !(1..=3600).contains(&self.interval_sec) || !(1..=60).contains(&self.fps) {
            return Err(ExportError::Invalid(
                "Timelapse interval must be 1–3600 seconds; frame rate 1–60 fps".into(),
            ));
        }
        if start_ms < 0 || end_ms <= start_ms || end_ms - start_ms > MAX_TIMELAPSE_RANGE_MS {
            return Err(ExportError::Invalid(
                "Choose a forward timelapse range of at most 31 days".into(),
            ));
        }
        let pictures = (end_ms - start_ms + i64::from(self.interval_sec) * 1000 - 1)
            / (i64::from(self.interval_sec) * 1000);
        if pictures as u64 > MAX_TIMELAPSE_FRAMES {
            return Err(ExportError::Invalid(
                "Use a longer sampling interval for this time range".into(),
            ));
        }
        Ok(())
    }
}

/// Exports running at once (each reads and writes a whole clip).
const MAX_RUNNING: usize = 2;
/// Finished jobs whose status is kept for polling.
const KEPT_FINISHED: usize = 32;
/// Free space kept beyond the estimate.
const SPACE_MARGIN_BYTES: u64 = 64 * 1024 * 1024;
/// Progress is stored in parts per this.
const PROGRESS_SCALE: f64 = 10_000.0;

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// The request itself is wrong (range, destination, space).
    #[error("{0}")]
    Invalid(String),
    #[error("No recordings of this camera in the chosen time range")]
    NoRecordings,
    #[error("The recordings in the chosen time range could not be read")]
    Unreadable,
    #[error("These recordings are {0}; only H.264 and H.265 video can be exported to MP4")]
    Unsupported(String),
    #[error("Export cancelled")]
    Cancelled,
    #[error("Writing the MP4 failed: {0}")]
    Output(String),
    /// The camera's exports are watermarked and the watermark cannot be
    /// applied: nothing is written without it.
    #[error("{0}")]
    Watermark(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl ExportError {
    /// A problem with the request (as opposed to with the recordings or the
    /// writing): the caller should change what it asked for.
    pub fn is_request_error(&self) -> bool {
        matches!(self, Self::Invalid(_) | Self::NoRecordings)
    }
}

/// What to export.
#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub camera_id: String,
    /// For the default file name.
    pub camera_name: String,
    /// Range, in ms since the epoch.
    pub start_ms: i64,
    pub end_ms: i64,
    /// Where to save the MP4 (absolute; `.mp4` is added when missing).
    /// `None`: a new file in [`default_export_dir`].
    pub output: Option<PathBuf>,
    /// Replace a file already at `output` (the user confirmed it).
    pub overwrite: bool,
    /// Sign the export as the recorder of this name (its site name). `None`:
    /// no manifest (web portal exports upload the MP4 alone).
    pub sign_as: Option<String>,
    /// Burn this visible watermark into the pictures
    /// ([`watermark::for_camera`]); `None`: the video is copied as recorded.
    pub watermark: Option<watermark::Watermark>,
}

/// Check an export range.
pub fn validate_range(start_ms: i64, end_ms: i64) -> Result<(), ExportError> {
    if start_ms < 0 || end_ms <= start_ms {
        return Err(ExportError::Invalid(
            "The end of the clip must be later than its start".into(),
        ));
    }
    if end_ms - start_ms > MAX_RANGE_MS {
        return Err(ExportError::Invalid(
            "A clip can be at most 24 hours long".into(),
        ));
    }
    Ok(())
}

/// Where clips go when the request names no file:
/// `<local data dir>/neurowatch/exports`.
pub fn default_export_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("neurowatch")
        .join("exports")
}

/// Delete the clips in `dir` (NeuroWatch's own exports folder, never below
/// it) last written more than `keep_days` days before `now`; how many.
/// `0` deletes nothing. Clips saved anywhere else are never looked at. What
/// a failed export left half-written goes after a day whatever the setting
/// says, and so does the staging folder of an evidence pack that was never
/// finished. Finished evidence packs (folders and `.zip` archives) are never
/// deleted.
pub fn delete_older_than(dir: &Path, keep_days: u32, now: std::time::SystemTime) -> usize {
    const DAY: std::time::Duration = std::time::Duration::from_secs(86_400);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut deleted = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        // Not followed: a link is never a staging folder.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            let staging = entry
                .file_name()
                .to_str()
                .is_some_and(pack::layout::is_staging);
            // Written to within a day: a long pack still being made.
            let age = pack::layout::last_written(&path)
                .and_then(|at| now.duration_since(at).ok())
                .unwrap_or_default();
            if staging && age > DAY && std::fs::remove_dir_all(&path).is_ok() {
                deleted += 1;
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let limit = match extension.as_str() {
            "part" => DAY,
            "mp4" | "mkv" if keep_days > 0 => DAY * keep_days,
            _ => continue,
        };
        let age = meta
            .modified()
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .unwrap_or_default();
        if age > limit && std::fs::remove_file(&path).is_ok() {
            deleted += 1;
            // Only exports are MP4s: `clip.mkv` must not take `clip.mp4`'s.
            if extension == "mp4" {
                signing::remove_signature(&path);
            }
        }
    }
    deleted
}

/// `<camera>_<YYYY-MM-DD_HH-MM-SS>.mp4`, the start in local time; the camera
/// name reduced to characters every file system takes.
pub fn default_file_name(camera_name: &str, start_ms: i64) -> String {
    let name: String = camera_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = name.trim_matches('_');
    let name = if name.is_empty() { "camera" } else { name };
    let at = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(start_ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let at = local_offset(at)
        .map(|offset| at.to_offset(offset))
        .unwrap_or(at);
    format!(
        "{name}_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.mp4",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

/// The recorder's offset from UTC at `at`: the time zone setting, else the
/// system zone (`crate::local_time`).
fn local_offset(at: time::OffsetDateTime) -> Option<time::UtcOffset> {
    crate::local_time::offset_at(at)
}

/// The file a request writes, checked: absolute, `.mp4`, in an existing
/// folder, and not an existing file unless `overwrite`.
pub fn resolve_output(request: &ExportRequest) -> Result<PathBuf, ExportError> {
    let Some(asked) = &request.output else {
        let dir = default_export_dir();
        std::fs::create_dir_all(&dir)?;
        return Ok(unused_name(
            &dir,
            &default_file_name(&request.camera_name, request.start_ms),
        ));
    };
    if !asked.is_absolute() {
        return Err(ExportError::Invalid(
            "The export destination must be a full path".into(),
        ));
    }
    let mut path = asked.clone();
    let is_mp4 = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
    if !is_mp4 {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".mp4");
        path.set_file_name(name);
    }
    if path.file_name().is_none() {
        return Err(ExportError::Invalid(
            "Choose a file name for the clip".into(),
        ));
    }
    match path.parent() {
        Some(dir) if dir.is_dir() => {}
        _ => {
            return Err(ExportError::Invalid(
                "The folder to export to does not exist".into(),
            ))
        }
    }
    if path.is_dir() {
        return Err(ExportError::Invalid(
            "The export destination is a folder; choose a file name".into(),
        ));
    }
    if path.exists() && !request.overwrite {
        return Err(ExportError::Invalid(format!(
            "{} already exists",
            path.display()
        )));
    }
    Ok(path)
}

/// `name` in `dir`, or `name (2)`, `name (3)`… when taken.
fn unused_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, "mp4"));
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}).{ext}")))
        .find(|candidate| !candidate.exists())
        .unwrap_or(first)
}

/// The file written while the export runs.
fn part_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    path.with_file_name(name)
}

/// About how many bytes the clip takes: each file's share of the range.
fn estimated_bytes(segments: &[PlaybackSegment], start_ms: i64, end_ms: i64) -> u64 {
    segments
        .iter()
        .map(|segment| {
            let size = std::fs::metadata(&segment.path).map_or(0, |m| m.len());
            let span = (segment.end_ts - segment.start_ts).max(1);
            let overlap = (segment.end_ts.min(end_ms) - segment.start_ts.max(start_ms)).max(0);
            (size as f64 * (overlap as f64 / span as f64).min(1.0)) as u64
        })
        .sum()
}

/// Refuse an export that would not fit: the clip, and as much again while
/// the MP4's index is moved to the front (`faststart`, for streaming).
fn check_space(dir: &Path, needed: u64) -> Result<(), ExportError> {
    let Some((_, available)) = crate::storage_drives::space(&dir.to_string_lossy()) else {
        return Ok(());
    };
    let needed = needed.saturating_mul(2).saturating_add(SPACE_MARGIN_BYTES);
    if available < needed {
        return Err(ExportError::Invalid(format!(
            "Not enough free space: the clip needs about {} MB, {} MB are free",
            needed / 1_000_000,
            available / 1_000_000
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum JobState {
    Running,
    Done {
        summary: RemuxSummary,
        size_bytes: u64,
        signature: Option<signing::SignatureStatus>,
    },
    Failed(String),
    Cancelled,
}

/// Who signs a job's export, and as what.
#[derive(Debug, Clone)]
struct Signing {
    /// The recorder's key file; `None` when this service has none set up.
    key: Option<PathBuf>,
    recorder_name: String,
    camera_name: String,
}

struct Job {
    id: String,
    camera_id: String,
    start_ms: i64,
    end_ms: i64,
    path: PathBuf,
    created_ms: i64,
    timelapse: Option<TimelapseOptions>,
    burn: Option<watermark::Burn>,
    cancel: AtomicBool,
    progress: AtomicU32,
    state: Mutex<JobState>,
    history: Option<Arc<crate::plugin_host::history::History>>,
    drawing_result: Mutex<Option<Result<(PathBuf, bool), String>>>,
    /// `None`: not signed.
    signing: Option<Signing>,
}

impl Job {
    fn running(&self) -> bool {
        self.state
            .lock()
            .map(|state| matches!(*state, JobState::Running))
            .unwrap_or(false)
    }

    fn finish(&self, outcome: JobState) {
        if let Ok(mut state) = self.state.lock() {
            *state = outcome;
        }
    }

    fn status(&self) -> ExportStatus {
        let state = self
            .state
            .lock()
            .map(|state| state.clone())
            .unwrap_or_else(|_| JobState::Failed("job state unavailable".into()));
        let mut status = ExportStatus {
            job_id: self.id.clone(),
            camera_id: self.camera_id.clone(),
            state: "running",
            progress: f64::from(self.progress.load(Ordering::Relaxed)) / PROGRESS_SCALE,
            path: self.path.to_string_lossy().into_owned(),
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            created_ms: self.created_ms,
            first_ms: None,
            last_ms: None,
            duration_ms: None,
            size_bytes: None,
            frames: None,
            audio: None,
            audio_copied: None,
            gaps: None,
            skipped_files: None,
            truncated: None,
            error: None,
            analytics_path: None,
            analytics_error: None,
            analytics_truncated: None,
            signature: None,
            watermarked: self.burn.is_some(),
        };
        match state {
            JobState::Running => {}
            JobState::Done {
                summary,
                size_bytes,
                signature,
            } => {
                status.state = "done";
                status.signature = signature;
                status.progress = 1.0;
                status.first_ms = Some(summary.first_ms);
                status.last_ms = Some(summary.last_ms);
                status.duration_ms = Some(summary.duration_ms);
                status.size_bytes = Some(size_bytes);
                status.frames = Some(summary.frames);
                status.audio = Some(summary.audio);
                status.audio_copied = Some(summary.sound_copied);
                status.gaps = Some(summary.gaps);
                status.skipped_files = Some(summary.skipped_files);
                status.truncated = Some(summary.truncated);
            }
            JobState::Failed(error) => {
                status.state = "failed";
                status.error = Some(error);
            }
            JobState::Cancelled => status.state = "cancelled",
        }
        if let Ok(result) = self.drawing_result.lock() {
            match result.as_ref() {
                Some(Ok((path, truncated))) => {
                    status.analytics_path = Some(path.to_string_lossy().into_owned());
                    status.analytics_truncated = Some(*truncated);
                }
                Some(Err(error)) => status.analytics_error = Some(error.clone()),
                None => {}
            }
        }
        status
    }
}

/// A job's state as clients see it (`export.status`).
#[derive(Debug, Clone, Serialize)]
pub struct ExportStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analytics_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analytics_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analytics_truncated: Option<bool>,
    pub job_id: String,
    pub camera_id: String,
    /// `running`, `done`, `failed` or `cancelled`.
    pub state: &'static str,
    /// 0.0 – 1.0.
    pub progress: f64,
    pub path: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub created_ms: i64,
    /// Done: recording time of the first picture (the keyframe at or before
    /// `start_ms`) and of the last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ms: Option<i64>,
    /// Done: the MP4's length (recording gaps left out).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<bool>,
    /// Done: the sound was copied as recorded (AAC, Opus) rather than
    /// decoded and encoded to AAC.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_copied: Option<bool>,
    /// Done: gaps in the recording left out of the clip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gaps: Option<u32>,
    /// Done: recording files that could not be read and were skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_files: Option<u32>,
    /// Done: the clip ends early, where the recording changed format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Done: whether the export was signed (with which key), or why not.
    /// Absent for exports that are never signed (web portal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<signing::SignatureStatus>,
    /// The pictures carry a visible watermark ([`watermark`]); absent when
    /// they do not.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub watermarked: bool,
}

#[derive(Default)]
struct Jobs {
    by_id: HashMap<String, Arc<Job>>,
    /// Oldest first.
    order: VecDeque<String>,
}

/// Runs export jobs and keeps their status. One per backend.
#[derive(Default)]
pub struct ExportService {
    jobs: Mutex<Jobs>,
    /// Evidence packs, in a slot of their own ([`pack::MAX_RUNNING_PACKS`]).
    packs: Mutex<pack::PackJobs>,
    history: Option<Arc<crate::plugin_host::history::History>>,
    /// The recorder's export signing key file ([`signing::key_path`]).
    signing_key: Option<PathBuf>,
    /// Where the pack being made is noted ([`pack::layout::Unfinished`]).
    unfinished: Option<pack::layout::Unfinished>,
}

impl ExportService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_drawing_history(
        mut self,
        history: Option<Arc<crate::plugin_host::history::History>>,
    ) -> Self {
        self.history = history;
        self
    }

    /// Sign exports with the key at `path` (made on the first signed export).
    pub fn with_signing_key(mut self, path: PathBuf) -> Self {
        self.signing_key = Some(path);
        self
    }

    /// Note the evidence pack being made in the file at `path`, and remove
    /// what one cut off by the last stop of the recorder left behind.
    pub fn with_unfinished_pack_note(mut self, path: PathBuf) -> Self {
        let note = pack::layout::Unfinished::new(path);
        note.clean_up_last();
        self.unfinished = Some(note);
        self
    }

    /// Check an export (any of its files, or its manifest) against its
    /// manifest and signature, and its key against this recorder's.
    pub fn verify(&self, path: &Path) -> signing::Verification {
        let recorder = self
            .signing_key
            .as_deref()
            .and_then(|key| signing::load_key(key).ok().flatten())
            .map(|key| key.verifying_key());
        signing::verify(path, recorder.as_ref())
    }

    /// Start exporting `segments` (the camera's recordings overlapping the
    /// range, oldest first) as `request` asks. Returns the new job's status.
    pub fn start(
        &self,
        request: &ExportRequest,
        segments: Vec<PlaybackSegment>,
    ) -> Result<ExportStatus, ExportError> {
        self.start_with(request, segments, None)
    }

    pub fn start_timelapse(
        &self,
        request: &ExportRequest,
        segments: Vec<PlaybackSegment>,
        options: TimelapseOptions,
    ) -> Result<ExportStatus, ExportError> {
        self.start_with(request, segments, Some(options))
    }

    fn start_with(
        &self,
        request: &ExportRequest,
        segments: Vec<PlaybackSegment>,
        timelapse: Option<TimelapseOptions>,
    ) -> Result<ExportStatus, ExportError> {
        if let Some(options) = timelapse {
            options.validate(request.start_ms, request.end_ms)?;
        } else {
            validate_range(request.start_ms, request.end_ms)?;
        }
        if segments.is_empty() {
            return Err(ExportError::NoRecordings);
        }
        let path = resolve_output(request)?;
        if let Some(dir) = path.parent() {
            check_space(
                dir,
                estimated_bytes(&segments, request.start_ms, request.end_ms),
            )?;
        }
        // A watermarked export needs an encoder: refused now, before any
        // file is made, when there is none.
        let burn = request
            .watermark
            .clone()
            .map(watermark::Burn::prepare)
            .transpose()
            .map_err(ExportError::Watermark)?;

        let job = {
            let mut jobs = self
                .jobs
                .lock()
                .map_err(|_| ExportError::Output("export jobs unavailable".into()))?;
            let running: Vec<&Arc<Job>> = jobs.by_id.values().filter(|j| j.running()).collect();
            if running.iter().any(|j| j.path == path) {
                return Err(ExportError::Invalid(format!(
                    "{} is already being exported",
                    path.display()
                )));
            }
            if running.len() >= MAX_RUNNING {
                return Err(ExportError::Invalid(
                    "Other exports are still running; try again when they finish".into(),
                ));
            }
            let job = Arc::new(Job {
                id: uuid::Uuid::new_v4().to_string(),
                camera_id: request.camera_id.clone(),
                start_ms: request.start_ms,
                end_ms: request.end_ms,
                path,
                created_ms: now_ms(),
                timelapse,
                burn,
                cancel: AtomicBool::new(false),
                progress: AtomicU32::new(0),
                state: Mutex::new(JobState::Running),
                history: self.history.clone(),
                drawing_result: Mutex::new(None),
                signing: request.sign_as.as_ref().map(|recorder_name| Signing {
                    key: self.signing_key.clone(),
                    recorder_name: recorder_name.clone(),
                    camera_name: request.camera_name.clone(),
                }),
            });
            jobs.by_id.insert(job.id.clone(), Arc::clone(&job));
            jobs.order.push_back(job.id.clone());
            forget_old(&mut jobs);
            job
        };

        let running = Arc::clone(&job);
        std::thread::Builder::new()
            .name("nw-export".into())
            .spawn(move || run(&running, &segments))
            .map_err(|error| {
                job.finish(JobState::Failed(error.to_string()));
                ExportError::Io(error)
            })?;
        tracing::info!(
            job_id = %job.id,
            camera_id = %job.camera_id,
            start_ms = job.start_ms,
            end_ms = job.end_ms,
            path = %job.path.display(),
            "Export started"
        );
        Ok(job.status())
    }

    /// Exports under way (a restart of the recorder would break them).
    /// Evidence packs are not counted: one can take hours, and a restart the
    /// recorder needs to go on recording never waits for it.
    pub fn running(&self) -> usize {
        self.jobs.lock().map_or(0, |jobs| {
            jobs.by_id.values().filter(|j| j.running()).count()
        })
    }

    pub fn status(&self, job_id: &str) -> Option<ExportStatus> {
        let jobs = self.jobs.lock().ok()?;
        jobs.by_id.get(job_id).map(|job| job.status())
    }

    /// Every kept job, oldest first.
    pub fn list(&self) -> Vec<ExportStatus> {
        let Ok(jobs) = self.jobs.lock() else {
            return Vec::new();
        };
        jobs.order
            .iter()
            .filter_map(|id| jobs.by_id.get(id))
            .map(|job| job.status())
            .collect()
    }

    /// Ask a job to stop; `false` when there is no such job or it already
    /// ended. The job ends as `cancelled` shortly after.
    pub fn cancel(&self, job_id: &str) -> bool {
        let Ok(jobs) = self.jobs.lock() else {
            return false;
        };
        match jobs.by_id.get(job_id) {
            Some(job) if job.running() => {
                job.cancel.store(true, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    /// Stop every running job and evidence pack (backend shutdown): their
    /// partial files are removed.
    pub fn cancel_all(&self) {
        if let Ok(jobs) = self.jobs.lock() {
            for job in jobs.by_id.values() {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
        self.cancel_all_packs();
    }
}

/// Drop the oldest finished jobs beyond [`KEPT_FINISHED`].
fn forget_old(jobs: &mut Jobs) {
    let finished = jobs
        .order
        .iter()
        .filter(|id| jobs.by_id.get(*id).is_some_and(|job| !job.running()))
        .count();
    let mut excess = finished.saturating_sub(KEPT_FINISHED);
    let mut kept = VecDeque::with_capacity(jobs.order.len());
    for id in jobs.order.drain(..) {
        let finished = jobs.by_id.get(&id).is_some_and(|job| !job.running());
        if finished && excess > 0 {
            excess -= 1;
            jobs.by_id.remove(&id);
        } else {
            kept.push_back(id);
        }
    }
    jobs.order = kept;
}

fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

/// The job's thread: write the `.part` file, then move it into place.
fn run(job: &Job, segments: &[PlaybackSegment]) {
    let part = part_path(&job.path);
    let mut report = |fraction: f64| {
        let scaled = (fraction.clamp(0.0, 0.999) * PROGRESS_SCALE) as u32;
        job.progress.fetch_max(scaled, Ordering::Relaxed);
    };
    let outcome = match job.timelapse {
        Some(options) => remux::remux_timelapse_with(
            segments,
            job.start_ms,
            job.end_ms,
            &part,
            options,
            job.burn.as_ref(),
            &job.cancel,
            &mut report,
        ),
        None => remux::remux_with(
            segments,
            job.start_ms,
            job.end_ms,
            &part,
            job.burn.as_ref(),
            &job.cancel,
            &mut report,
        ),
    }
    .and_then(|summary| {
        // An earlier export's manifest must not seem to vouch for this file,
        // and its drawings file is not this clip's (left, it would block this
        // clip's own and show as added to its manifest).
        signing::remove_signature(&job.path);
        let drawings = job.path.with_extension("analytics.jsonl");
        match std::fs::remove_file(&drawings) {
            Ok(()) => {
                tracing::info!(path = %drawings.display(), "Removed an earlier export's drawings")
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %drawings.display(), %error, "Could not remove an earlier export's drawings")
            }
        }
        std::fs::rename(&part, &job.path)?;
        if let Some(history) = &job.history {
            let path = drawings;
            let result = history
                .write_sidecar(
                    &path,
                    &job.camera_id,
                    summary.first_ms,
                    summary.last_ms,
                    &job.cancel,
                )
                .map(|truncated| (path, truncated))
                .map_err(|error| error.to_string());
            if result.is_err() || result.as_ref().is_ok_and(|(path, _)| path.is_file()) {
                if let Ok(mut saved) = job.drawing_result.lock() {
                    *saved = Some(result);
                }
            }
        }
        let size_bytes = std::fs::metadata(&job.path).map_or(0, |m| m.len());
        let signature = job
            .signing
            .as_ref()
            .map(|signing| sign(job, signing, &summary));
        Ok(JobState::Done {
            summary,
            size_bytes,
            signature,
        })
    });
    let state = match outcome {
        Ok(done) => {
            tracing::info!(job_id = %job.id, path = %job.path.display(), "Export finished");
            done
        }
        Err(ExportError::Cancelled) => {
            tracing::info!(job_id = %job.id, "Export cancelled");
            JobState::Cancelled
        }
        Err(error) => {
            tracing::warn!(job_id = %job.id, %error, "Export failed");
            JobState::Failed(error.to_string())
        }
    };
    if !matches!(state, JobState::Done { .. }) {
        let _ = std::fs::remove_file(&part);
    }
    job.finish(state);
}

/// Sign a finished export: its MP4 and, when written, its drawings file.
fn sign(job: &Job, signing: &Signing, summary: &RemuxSummary) -> signing::SignatureStatus {
    let unsigned = |reason: String| {
        tracing::warn!(job_id = %job.id, %reason, "Export saved unsigned");
        signing::SignatureStatus::Unsigned { reason }
    };
    let Some(key_path) = &signing.key else {
        return unsigned("this recorder has no signing key set up".into());
    };
    let key = match signing::load_or_create_key(key_path) {
        Ok(key) => key,
        Err(error) => {
            return unsigned(format!(
                "the recorder's signing key {} could not be used: {error}",
                key_path.display()
            ))
        }
    };
    let mut files = vec![job.path.clone()];
    if let Ok(Some(Ok((drawings, _)))) = job.drawing_result.lock().as_deref() {
        if drawings.is_file() {
            files.push(drawings.clone());
        }
    }
    let facts = signing::ExportFacts {
        camera_id: job.camera_id.clone(),
        camera_name: signing.camera_name.clone(),
        recorder_name: signing.recorder_name.clone(),
        timelapse: job.timelapse,
        requested_start_ms: job.start_ms,
        requested_end_ms: job.end_ms,
        first_ms: summary.first_ms,
        last_ms: summary.last_ms,
        exported_at_ms: now_ms(),
        watermark: job.burn.as_ref().map(|burn| signing::WatermarkFacts {
            user: burn.watermark.user.clone(),
            position: burn.watermark.position.id().to_owned(),
            opacity: burn.watermark.opacity,
        }),
    };
    match signing::sign_export(&key, &facts, &files) {
        Ok(status) => {
            if let signing::SignatureStatus::Signed { fingerprint, .. } = &status {
                tracing::info!(job_id = %job.id, %fingerprint, files = files.len(), "Export signed");
            }
            status
        }
        Err(error) => unsigned(format!("the manifest could not be made: {error}")),
    }
}

#[cfg(test)]
mod cleanup_tests {
    use super::delete_older_than;
    use std::time::{Duration, SystemTime};

    /// The exports folder was never cleaned. The clips are the user's, so
    /// nothing goes unless they set a number of days.
    #[test]
    fn old_clips_go_only_when_asked_and_only_in_the_exports_folder() {
        let dir =
            std::env::temp_dir().join(format!("nw-exports-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("kept-by-user")).unwrap();
        for name in [
            "Door_2026-01-01_10-00-00.mp4",
            "Door_2026-01-01_10-00-00.manifest.json",
            "Door_2026-01-01_10-00-00.manifest.sig",
            "Yard.MKV",
            "half.mp4.part",
            "notes.txt",
            "kept-by-user/Door.mp4",
        ] {
            std::fs::write(dir.join(name), b"clip").unwrap();
        }
        let names = || {
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let later = |days: u64| SystemTime::now() + Duration::from_secs(days * 86_400);
        // Kept for ever by default; a half-written clip goes after a day.
        assert_eq!(delete_older_than(&dir, 0, later(400)), 1);
        assert!(!dir.join("half.mp4.part").exists());
        // 30 days: nothing at 29, the clips at 31; other files and folders stay.
        assert_eq!(delete_older_than(&dir, 30, later(29)), 0);
        assert_eq!(delete_older_than(&dir, 30, later(31)), 2);
        assert_eq!(names(), ["kept-by-user", "notes.txt"]);
        assert!(
            dir.join("kept-by-user/Door.mp4").exists(),
            "never below the folder"
        );
        assert_eq!(delete_older_than(&dir.join("missing"), 30, later(31)), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Finished evidence packs are never deleted, whatever the setting; a
    /// staging folder a crash left goes after a day.
    #[test]
    fn evidence_packs_are_kept_and_only_their_stale_staging_goes() {
        let dir =
            std::env::temp_dir().join(format!("nw-exports-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("Evidence_2026-01-01_10-00-00/clips")).unwrap();
        std::fs::create_dir_all(dir.join(".Evidence_2.evidence-pack.part/clips")).unwrap();
        std::fs::write(
            dir.join("Evidence_2026-01-01_10-00-00/clips/Door.mp4"),
            b"clip",
        )
        .unwrap();
        std::fs::write(dir.join("Evidence_2026-01-01_10-00-00.zip"), b"zip").unwrap();
        std::fs::write(dir.join("Evidence_3.zip.part"), b"half").unwrap();
        let later = |days: u64| SystemTime::now() + Duration::from_secs(days * 86_400);
        assert_eq!(
            delete_older_than(&dir, 30, later(0)),
            0,
            "not yet a day old"
        );
        assert_eq!(delete_older_than(&dir, 30, later(400)), 2);
        assert!(!dir.join(".Evidence_2.evidence-pack.part").exists());
        assert!(!dir.join("Evidence_3.zip.part").exists());
        assert!(dir
            .join("Evidence_2026-01-01_10-00-00/clips/Door.mp4")
            .exists());
        assert!(dir.join("Evidence_2026-01-01_10-00-00.zip").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An old `Gate.mkv` goes; the newer export `Gate.mp4` keeps its manifest.
    #[test]
    fn an_old_mkv_does_not_take_a_newer_clips_manifest() {
        let dir =
            std::env::temp_dir().join(format!("nw-exports-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "Gate.mkv",
            "Gate.mp4",
            "Gate.manifest.json",
            "Gate.manifest.sig",
        ] {
            std::fs::write(dir.join(name), b"clip").unwrap();
        }
        let later = |days: u64| SystemTime::now() + Duration::from_secs(days * 86_400);
        std::fs::File::options()
            .write(true)
            .open(dir.join("Gate.mp4"))
            .unwrap()
            .set_modified(later(20))
            .unwrap();
        assert_eq!(delete_older_than(&dir, 30, later(31)), 1);
        assert!(!dir.join("Gate.mkv").exists());
        assert!(dir.join("Gate.manifest.json").exists());
        assert!(dir.join("Gate.manifest.sig").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(output: Option<PathBuf>, overwrite: bool) -> ExportRequest {
        ExportRequest {
            camera_id: "cam".into(),
            camera_name: "Front Door".into(),
            start_ms: 1_000,
            end_ms: 2_000,
            output,
            overwrite,
            sign_as: None,
            watermark: None,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nw-export-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_range_must_be_forward_and_at_most_a_day() {
        assert!(validate_range(1_000, 2_000).is_ok());
        assert!(validate_range(2_000, 2_000).is_err());
        assert!(validate_range(3_000, 2_000).is_err());
        assert!(validate_range(-5, 2_000).is_err());
        assert!(validate_range(0, MAX_RANGE_MS).is_ok());
        assert!(validate_range(0, MAX_RANGE_MS + 1).is_err());
    }

    /// Export file names give the start in the recorder's time zone setting,
    /// with its daylight saving time.
    #[test]
    fn default_names_follow_the_time_zone_setting() {
        let _zone = crate::local_time::testing::change_blocking();
        // 2026-07-01 23:30:05 UTC.
        let summer = 1_782_948_605_000;
        crate::local_time::set_zone(Some("Asia/Tokyo")).unwrap();
        assert_eq!(
            default_file_name("Gate", summer),
            "Gate_2026-07-02_08-30-05.mp4"
        );
        crate::local_time::set_zone(Some("Europe/Berlin")).unwrap();
        assert_eq!(
            default_file_name("Gate", summer),
            "Gate_2026-07-02_01-30-05.mp4",
            "CEST, UTC+2"
        );
        // 2026-01-01 23:30:05 UTC: CET, UTC+1.
        assert_eq!(
            default_file_name("Gate", 1_767_310_205_000),
            "Gate_2026-01-02_00-30-05.mp4"
        );
    }

    #[test]
    fn default_names_keep_only_safe_characters() {
        let name = default_file_name("Front door / porch", 0);
        assert!(name.starts_with("Front_door___porch_"), "{name}");
        assert!(name.ends_with(".mp4"));
        assert!(default_file_name("///", 0).starts_with("camera_"));
    }

    #[test]
    fn an_output_gets_mp4_and_must_be_new_unless_overwritten() {
        let dir = temp_dir("resolve");
        let plain = resolve_output(&request(Some(dir.join("clip")), false)).unwrap();
        assert_eq!(plain, dir.join("clip.mp4"));
        let upper = resolve_output(&request(Some(dir.join("clip.MP4")), false)).unwrap();
        assert_eq!(upper, dir.join("clip.MP4"));

        std::fs::write(dir.join("clip.mp4"), b"x").unwrap();
        assert!(matches!(
            resolve_output(&request(Some(dir.join("clip.mp4")), false)),
            Err(ExportError::Invalid(_))
        ));
        assert!(resolve_output(&request(Some(dir.join("clip.mp4")), true)).is_ok());

        assert!(resolve_output(&request(Some(PathBuf::from("relative.mp4")), true)).is_err());
        assert!(resolve_output(&request(Some(dir.join("missing").join("a.mp4")), true)).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn taken_default_names_are_numbered() {
        let dir = temp_dir("unused");
        assert_eq!(unused_name(&dir, "a.mp4"), dir.join("a.mp4"));
        std::fs::write(dir.join("a.mp4"), b"x").unwrap();
        std::fs::write(dir.join("a (2).mp4"), b"x").unwrap();
        assert_eq!(unused_name(&dir, "a.mp4"), dir.join("a (3).mp4"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_estimate_counts_each_files_share_of_the_range() {
        let dir = temp_dir("estimate");
        let path = dir.join("seg.mkv");
        std::fs::write(&path, vec![0_u8; 1_000]).unwrap();
        let segment = PlaybackSegment {
            path: path.to_string_lossy().into_owned(),
            start_ts: 0,
            end_ts: 10_000,
        };
        assert_eq!(
            estimated_bytes(std::slice::from_ref(&segment), 0, 10_000),
            1_000
        );
        assert_eq!(
            estimated_bytes(std::slice::from_ref(&segment), 5_000, 20_000),
            500
        );
        assert_eq!(estimated_bytes(&[segment], 20_000, 30_000), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_job_without_recordings_is_refused() {
        let service = ExportService::new();
        assert!(matches!(
            service.start(&request(None, false), Vec::new()),
            Err(ExportError::NoRecordings)
        ));
        assert!(service.list().is_empty());
        assert!(!service.cancel("nope"));
        assert!(service.status("nope").is_none());
    }

    fn wait_until_finished(service: &ExportService, job_id: &str) -> ExportStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let status = service.status(job_id).expect("job kept");
            if status.state != "running" || std::time::Instant::now() > deadline {
                return status;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_job_writes_the_clip_under_its_name_and_reports_it() {
        let source = remux::tests::recording(2, false);
        let dir = temp_dir("job");
        let segments = vec![PlaybackSegment {
            path: source.clone(),
            start_ts: 1_000,
            end_ts: 3_000,
        }];
        let service = ExportService::new();
        let started = service
            .start(&request(Some(dir.join("clip")), false), segments)
            .unwrap();
        assert_eq!(started.path, dir.join("clip.mp4").to_string_lossy());
        let done = wait_until_finished(&service, &started.job_id);
        assert_eq!(done.state, "done", "{:?}", done.error);
        assert_eq!(done.progress, 1.0);
        assert_eq!(done.first_ms, Some(1_000));
        assert_eq!(done.frames, Some(25), "1 s of the 2 s file");
        assert!(done.size_bytes.unwrap_or(0) > 0);
        assert!(dir.join("clip.mp4").is_file());
        assert!(!dir.join("clip.mp4.part").exists());
        assert!(!dir.join("clip.mp4.part.moov").exists());
        assert!(
            !service.cancel(&started.job_id),
            "a finished job cannot be cancelled"
        );
        assert_eq!(service.list().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_file(source).unwrap();
    }

    /// A minute of H.264 a real recorder wrote (the upgrade test's fixture):
    /// no encoder needed to make it. `None` (the test is skipped) where
    /// GStreamer lacks what an export of it needs.
    fn recorded_segment() -> Option<String> {
        gstreamer::init().unwrap();
        for factory in ["matroskademux", "parsebin", "h264parse", "mp4mux"] {
            if gstreamer::ElementFactory::find(factory).is_none() {
                eprintln!("skipping: GStreamer element {factory} is not installed");
                return None;
            }
        }
        Some(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/core/fixtures/v0.2.1/rec/cam0/2026-12-01/cam0_1796122529066_0_00000.mkv"
            )
            .into(),
        )
    }

    #[test]
    fn a_desktop_export_is_signed_and_verifies() {
        let Some(source) = recorded_segment() else {
            return;
        };
        let dir = temp_dir("signed");
        let segments = || {
            vec![PlaybackSegment {
                path: source.clone(),
                start_ts: 1_000,
                end_ts: 61_000,
            }]
        };
        let key = dir.join("keys").join(signing::KEY_FILE);
        let service = ExportService::new().with_signing_key(key.clone());
        let mut asked = request(Some(dir.join("clip.mp4")), true);
        asked.sign_as = Some("Shop".into());
        let started = service.start(&asked, segments()).unwrap();
        let done = wait_until_finished(&service, &started.job_id);
        assert_eq!(done.state, "done", "{:?}", done.error);
        let Some(signing::SignatureStatus::Signed {
            manifest_path,
            fingerprint,
            ..
        }) = done.signature.clone()
        else {
            panic!("not signed: {:?}", done.signature);
        };
        assert_eq!(
            manifest_path,
            dir.join("clip.manifest.json").to_string_lossy()
        );
        assert!(key.is_file(), "the key is made on the first signed export");
        let verified = service.verify(&dir.join("clip.mp4"));
        assert_eq!(
            verified.status,
            signing::Verdict::Valid,
            "{}",
            verified.detail
        );
        assert_eq!(verified.fingerprint.as_deref(), Some(fingerprint.as_str()));
        let manifest = verified.manifest.unwrap();
        assert_eq!(manifest["camera"]["name"], "Front Door");
        assert_eq!(manifest["recorder"]["name"], "Shop");
        assert_eq!(manifest["range"]["first_ms"], 1_000);
        let json = serde_json::to_value(&done).unwrap();
        assert_eq!(json["signature"]["state"], "signed");
        assert_eq!(json["signature"]["fingerprint"], fingerprint);

        // Exported again over the same name, unsigned: the old manifest goes.
        let service = ExportService::new();
        let started = service.start(&asked, segments()).unwrap();
        let done = wait_until_finished(&service, &started.job_id);
        assert_eq!(done.state, "done", "{:?}", done.error);
        assert!(matches!(
            done.signature,
            Some(signing::SignatureStatus::Unsigned { .. })
        ));
        assert!(!dir.join("clip.manifest.json").exists());
        assert!(!dir.join("clip.manifest.sig").exists());
        assert_eq!(
            service.verify(&dir.join("clip.mp4")).status,
            signing::Verdict::Unsigned
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overwriting_an_export_drops_the_earlier_drawings_file() {
        let Some(source) = recorded_segment() else {
            return;
        };
        let dir = temp_dir("stale-drawings");
        // An earlier export at the same name, with drawings; this one has none.
        std::fs::write(dir.join("clip.mp4"), b"earlier clip").unwrap();
        std::fs::write(dir.join("clip.analytics.jsonl"), b"{\"earlier\":1}\n").unwrap();
        let service = ExportService::new().with_signing_key(dir.join(signing::KEY_FILE));
        let mut asked = request(Some(dir.join("clip.mp4")), true);
        asked.sign_as = Some("Shop".into());
        let segments = vec![PlaybackSegment {
            path: source,
            start_ts: 1_000,
            end_ts: 61_000,
        }];
        let started = service.start(&asked, segments).unwrap();
        let done = wait_until_finished(&service, &started.job_id);
        assert_eq!(done.state, "done", "{:?}", done.error);
        assert!(!dir.join("clip.analytics.jsonl").exists());
        let verified = service.verify(&dir.join("clip.mp4"));
        assert_eq!(
            verified.status,
            signing::Verdict::Valid,
            "{}",
            verified.detail
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_timelapse_is_signed_too() {
        let Some(source) = recorded_segment() else {
            return;
        };
        let dir = temp_dir("signed-timelapse");
        let service = ExportService::new().with_signing_key(dir.join(signing::KEY_FILE));
        let mut asked = request(Some(dir.join("lapse.mp4")), false);
        asked.sign_as = Some("Shop".into());
        asked.end_ms = 21_000;
        let segments = vec![PlaybackSegment {
            path: source,
            start_ts: 1_000,
            end_ts: 61_000,
        }];
        let options = TimelapseOptions {
            interval_sec: 2,
            fps: 5,
        };
        let started = service.start_timelapse(&asked, segments, options).unwrap();
        let done = wait_until_finished(&service, &started.job_id);
        assert_eq!(done.state, "done", "{:?}", done.error);
        assert!(matches!(
            done.signature,
            Some(signing::SignatureStatus::Signed { .. })
        ));
        let verified = service.verify(&dir.join("lapse.mp4"));
        assert_eq!(
            verified.status,
            signing::Verdict::Valid,
            "{}",
            verified.detail
        );
        let manifest = verified.manifest.unwrap();
        assert_eq!(manifest["kind"], "timelapse");
        assert_eq!(
            manifest["timelapse"],
            serde_json::json!({"interval_sec": 2, "fps": 5})
        );
        assert_eq!(manifest["range"]["requested_end_ms"], 21_000);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The signed export the standalone verifier's tests read
    /// (`scripts/verify_export.py`, `tests/ui/test_verify_export_script.py`).
    const SIGNED_FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/signed-export"
    );
    /// The fixture's key: a test key, never a recorder's.
    const FIXTURE_SEED: [u8; 32] = [1; 32];

    #[test]
    #[ignore = "writes the shared fixture"]
    fn write_signed_export_fixture() {
        let Some(source) = recorded_segment() else {
            return;
        };
        let dir = PathBuf::from(SIGNED_FIXTURE);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keys = temp_dir("fixture-key");
        let key = keys.join(signing::KEY_FILE);
        nw_analytics_sdk::secrets::write(
            &key,
            b"NeuroWatch export signing key v1",
            &FIXTURE_SEED,
            false,
        )
        .unwrap();
        let service = ExportService::new().with_signing_key(key);
        let mut asked = request(Some(dir.join("clip.mp4")), false);
        asked.sign_as = Some("Test Site".into());
        let segments = vec![PlaybackSegment {
            path: source,
            start_ts: 1_796_122_529_066,
            end_ts: 1_796_122_589_066,
        }];
        asked.start_ms = 1_796_122_531_000;
        asked.end_ms = 1_796_122_532_000;
        let started = service.start(&asked, segments).unwrap();
        let done = wait_until_finished(&service, &started.job_id);
        assert!(matches!(
            done.signature,
            Some(signing::SignatureStatus::Signed { .. })
        ));
        std::fs::remove_dir_all(keys).unwrap();
    }

    #[test]
    fn the_shared_signed_fixture_verifies() {
        let key = ed25519_dalek::SigningKey::from_bytes(&FIXTURE_SEED).verifying_key();
        let clip = PathBuf::from(SIGNED_FIXTURE).join("clip.mp4");
        let verified = signing::verify(&clip, Some(&key));
        assert_eq!(
            verified.status,
            signing::Verdict::Valid,
            "{}",
            verified.detail
        );
        assert_eq!(verified.manifest.unwrap()["camera"]["name"], "Front Door");
    }

    #[cfg(unix)]
    #[test]
    fn an_export_whose_key_cannot_be_used_is_saved_unsigned_with_the_reason() {
        use std::os::unix::fs::PermissionsExt;
        let Some(source) = recorded_segment() else {
            return;
        };
        let dir = temp_dir("unusable-key");
        let key = dir.join(signing::KEY_FILE);
        std::fs::write(&key, [1_u8; 32]).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let service = ExportService::new().with_signing_key(key);
        let mut asked = request(Some(dir.join("clip.mp4")), false);
        asked.sign_as = Some("Shop".into());
        let segments = vec![PlaybackSegment {
            path: source.clone(),
            start_ts: 1_000,
            end_ts: 61_000,
        }];
        let started = service.start(&asked, segments).unwrap();
        let done = wait_until_finished(&service, &started.job_id);
        assert_eq!(done.state, "done", "the footage is saved anyway");
        assert!(dir.join("clip.mp4").is_file());
        match done.signature {
            Some(signing::SignatureStatus::Unsigned { reason }) => {
                assert!(reason.contains("signing key"), "{reason}")
            }
            other => panic!("{other:?}"),
        }
        assert!(!dir.join("clip.manifest.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn web_portal_exports_are_not_signed() {
        let Some(source) = recorded_segment() else {
            return;
        };
        let dir = temp_dir("portal");
        let service = ExportService::new().with_signing_key(dir.join(signing::KEY_FILE));
        let segments = vec![PlaybackSegment {
            path: source.clone(),
            start_ts: 1_000,
            end_ts: 61_000,
        }];
        let started = service
            .start(&request(Some(dir.join("clip.mp4")), false), segments)
            .unwrap();
        let done = wait_until_finished(&service, &started.job_id);
        assert_eq!(done.state, "done", "{:?}", done.error);
        assert!(done.signature.is_none());
        assert!(serde_json::to_value(&done)
            .unwrap()
            .get("signature")
            .is_none());
        assert!(!dir.join(signing::KEY_FILE).exists(), "no key made");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_job_that_fails_leaves_no_file() {
        let dir = temp_dir("failed");
        let segments = vec![PlaybackSegment {
            path: dir.join("missing.mkv").to_string_lossy().into_owned(),
            start_ts: 1_000,
            end_ts: 3_000,
        }];
        let service = ExportService::new();
        let started = service
            .start(&request(Some(dir.join("clip.mp4")), false), segments)
            .unwrap();
        let failed = wait_until_finished(&service, &started.job_id);
        assert_eq!(failed.state, "failed");
        assert!(failed.error.is_some());
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "nothing left behind"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Without a hardware H.264 encoder a watermarked export is refused
    /// before any file is made: never written without its watermark.
    #[test]
    fn a_watermarked_export_without_an_encoder_is_refused_and_writes_nothing() {
        gstreamer::init().unwrap();
        if crate::streams::transcode::ENCODERS
            .iter()
            .any(|e| gstreamer::ElementFactory::find(e.factory).is_some())
        {
            eprintln!("skipping: this computer has a hardware H.264 encoder");
            return;
        }
        let dir = temp_dir("watermark");
        let segments = vec![PlaybackSegment {
            path: dir.join("recording.mkv").to_string_lossy().into_owned(),
            start_ts: 1_000,
            end_ts: 3_000,
        }];
        let mut asked = request(Some(dir.join("clip.mp4")), false);
        asked.watermark = Some(watermark::Watermark {
            camera_name: "Front Door".into(),
            site_name: "Site".into(),
            user: "operator".into(),
            made_ms: 0,
            made: watermark::Made::Export,
            position: watermark::Position::TopLeft,
            opacity: 80,
        });
        let service = ExportService::new();
        match service.start(&asked, segments) {
            Err(ExportError::Watermark(message)) => assert_eq!(message, watermark::NO_ENCODER),
            other => panic!("not refused: {other:?}"),
        }
        assert!(service.list().is_empty(), "no job");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no file");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_finished_jobs_are_forgotten() {
        let mut jobs = Jobs::default();
        for n in 0..(KEPT_FINISHED + 3) {
            let job = Arc::new(Job {
                id: n.to_string(),
                camera_id: "cam".into(),
                start_ms: 0,
                end_ms: 1,
                path: PathBuf::from(format!("/tmp/{n}.mp4")),
                created_ms: 0,
                timelapse: None,
                burn: None,
                cancel: AtomicBool::new(false),
                progress: AtomicU32::new(0),
                history: None,
                drawing_result: Mutex::new(None),
                signing: None,
                state: Mutex::new(if n == 0 {
                    JobState::Running
                } else {
                    JobState::Cancelled
                }),
            });
            jobs.by_id.insert(job.id.clone(), job);
            jobs.order.push_back(n.to_string());
        }
        forget_old(&mut jobs);
        assert_eq!(jobs.order.len(), KEPT_FINISHED + 1);
        assert_eq!(
            jobs.order.front().map(String::as_str),
            Some("0"),
            "running kept"
        );
        assert!(!jobs.by_id.contains_key("1"));
    }
}
