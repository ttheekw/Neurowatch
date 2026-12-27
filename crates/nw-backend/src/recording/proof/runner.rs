//! One proof check from start to report ([`run_check`]), and the on-demand
//! "Test my system" job ([`ProofService`]: start, progress, cancel, the
//! latest report).
//!
//! A check takes what it needs from the state in one short read
//! ([`Snapshot::of`]) and never holds the state lock afterwards: the index
//! and files are read on the blocking pool, clocks over the network, each
//! with its own timeout, and the whole check is stopped after
//! [`RUN_TIMEOUT`]. A job runs at most one at a time.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nw_core::camera::{CameraConfig, RecordingMode, ScheduleRule};
use serde::Serialize;
use time::OffsetDateTime;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::coverage::{self, Span};
use super::{
    checks, digest, index, settings_log, CameraProof, Gap, ProofOptions, ProofReport, Verdict,
    Window,
};
use crate::alerts::{AlertChannel, Delivery};
use crate::app_state::AppState;

/// The longest a whole check runs.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(180);
/// "Last 24 hours" ends this long ago: the index takes up to a minute or
/// two to list the newest recordings.
pub const INDEX_LAG_MS: i64 = 3 * 60_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Alert deliveries looked at.
const HISTORY: usize = 100;

/// Says how far a check got: a stage in words and a fraction done (0–1).
pub type Progress = Arc<dyn Fn(&str, f32) + Send + Sync>;

/// A camera as the check needs it.
#[derive(Debug, Clone)]
pub struct CameraInput {
    pub id: String,
    pub name: String,
    /// Records automatically: its own recording or "record all cameras".
    pub recording_on: bool,
    pub mode: RecordingMode,
    pub rules: Vec<ScheduleRule>,
    /// Its ONVIF device service, when known.
    pub onvif: Option<String>,
}

/// What a check takes from the state, in one short read.
#[derive(Clone)]
pub struct Snapshot {
    pub cameras: Vec<CameraInput>,
    /// Names of the cameras the camera limit stopped.
    pub stopped: Vec<String>,
    /// Since when the cameras' recording settings are what they are.
    pub settings: settings_log::SettingsLog,
    pub db: Arc<Mutex<rusqlite::Connection>>,
    pub drives: Vec<checks::DriveSnapshot>,
    pub channels: Vec<AlertChannel>,
    pub history: Vec<Delivery>,
}

fn name_of(camera: &CameraConfig) -> String {
    if camera.name.trim().is_empty() {
        camera.id.clone()
    } else {
        camera.name.clone()
    }
}

/// The configured cameras as a check needs them.
pub fn cameras_of(st: &AppState) -> Vec<CameraInput> {
    let all = st.config.recording.local_all_cameras;
    let cameras = st.config.cameras.iter();
    cameras.map(|camera| camera_input(camera, all)).collect()
}

/// One camera's; `all`: every camera is recorded (`local_all_cameras`).
pub fn camera_input(camera: &CameraConfig, all: bool) -> CameraInput {
    CameraInput {
        id: camera.id.clone(),
        name: name_of(camera),
        recording_on: camera.recording.local.enabled || all,
        mode: camera.recording.mode,
        rules: camera.recording.weekly_rules.clone(),
        onvif: camera
            .onvif
            .as_ref()
            .map(|endpoint| endpoint.device_url.clone()),
    }
}

impl Snapshot {
    /// No file system or network access: cached drive states only.
    pub fn of(st: &AppState) -> Self {
        let cameras = cameras_of(st);
        // The recording drives, the cameras' own folders, the archive.
        let mut roots = st.pool_roots();
        for camera in &st.config.cameras {
            let root = st.camera_storage_root(camera);
            if camera.recording.local.enabled && !roots.contains(&root) {
                roots.push(root);
            }
        }
        let archive = &st.config.recording.archive;
        if archive.enabled && !archive.path.trim().is_empty() {
            let root = crate::app_state::expand_user_path(&archive.path);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        let drives = roots
            .into_iter()
            .map(|root| {
                let pool = st.pool_drives.iter().find(|drive| drive.root == root);
                let missing = st
                    .storage
                    .status(&root)
                    .and_then(|status| status.reason().map(str::to_owned))
                    .or_else(|| pool.and_then(|drive| drive.problem.clone()));
                checks::DriveSnapshot {
                    space: pool.and_then(|drive| drive.space),
                    missing,
                    path: root,
                    kept_at_percent: u64::from(st.config.recording.disk_threshold_percent),
                }
            })
            .collect();
        Self {
            cameras,
            stopped: st.config.cameras_over_limit.iter().map(name_of).collect(),
            settings: st.proof.settings(),
            db: Arc::clone(&st.db),
            drives,
            channels: st.config.alerts.channels.clone(),
            history: st.alerts.history(HISTORY),
        }
    }
}

fn ms(at: OffsetDateTime) -> i64 {
    (at.unix_timestamp_nanos() / 1_000_000) as i64
}

/// The period `window` names at `now`: `(start_ms, end_ms, label)` in the
/// recorder's time zone; `None` when its offset cannot be read.
pub fn window_bounds(window: Window, now: OffsetDateTime) -> Option<(i64, i64, String)> {
    match window {
        Window::Yesterday => {
            let today = crate::local_time::local(now).date();
            let start = ms(crate::local_time::start_of_day(today.previous_day()?)?);
            let end = ms(crate::local_time::start_of_day(today)?);
            Some((start, end, digest::day_label(start)))
        }
        Window::Last24h => {
            let end = (ms(now) - INDEX_LAG_MS).div_euclid(60_000) * 60_000;
            let start = end - DAY_MS;
            Some((
                start,
                end,
                format!(
                    "{} – {}",
                    digest::moment_label(start),
                    digest::moment_label(end)
                ),
            ))
        }
    }
}

/// What the index said about every camera, and the storage problems.
struct IndexRead {
    rows: HashMap<String, index::CameraRows>,
    storage_problems: Option<u64>,
}

fn read_index(
    db: &Arc<Mutex<rusqlite::Connection>>,
    cameras: &[CameraInput],
    period: Span,
    latest: bool,
    now_ms: i64,
    cancel: &CancellationToken,
    progress: &Progress,
) -> Result<IndexRead, String> {
    let reader = index::Reader::of(db);
    let mut rows = HashMap::new();
    for (done, camera) in cameras.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err("Cancelled".into());
        }
        progress(
            "Reading the recording index",
            0.05 + 0.45 * done as f32 / cameras.len().max(1) as f32,
        );
        let read = reader.with(|conn| index::camera_rows(conn, &camera.id, period, latest, now_ms));
        match read {
            Ok(found) => {
                rows.insert(camera.id.clone(), found);
            }
            Err(error) => return Err(format!("The recording index could not be read: {error}")),
        }
    }
    let storage_problems = reader
        .with(|conn| index::storage_problems(conn, now_ms - DAY_MS))
        .ok();
    Ok(IndexRead {
        rows,
        storage_problems,
    })
}

/// One camera's proof from its plan and rows.
fn camera_proof(
    camera: &CameraInput,
    slots: &[coverage::Slot],
    period: Span,
    rows: Option<&index::CameraRows>,
    settings_since: i64,
) -> CameraProof {
    let plan = coverage::plan(camera.recording_on, camera.mode, &camera.rules, slots);
    let empty = index::CameraRows::default();
    let rows = rows.unwrap_or(&empty);
    // Before the change these settings said nothing about the camera.
    let changed = (settings_since > period.0).then_some(settings_since);
    let since = rows.oldest_kept.max(changed);
    let by_change = changed.is_some() && since == changed;
    let assessed = coverage::assess(&plan, period, &rows.recordings, since);
    let gaps = assessed
        .gaps
        .iter()
        .map(|&(start, end)| Gap {
            start_ts: start,
            end_ts: end,
            duration_secs: (end - start) / 1000,
            label: digest::gap_label(start, end),
        })
        .collect();
    let note = match (assessed.verdict, assessed.checked_from) {
        (Verdict::NotScheduled, Some(_)) if by_change => {
            Some("Its recording settings changed after this period".to_owned())
        }
        (_, Some(from)) if by_change => Some(format!(
            "Checked from {} (its recording settings changed then)",
            digest::moment_label(from)
        )),
        (Verdict::NotScheduled, Some(_)) => {
            Some("Its first recording kept is after this period".to_owned())
        }
        (_, Some(from)) => Some(format!(
            "Checked from {} (its oldest recording kept)",
            digest::moment_label(from)
        )),
        _ if !camera.recording_on => Some("Recording is off for this camera".to_owned()),
        _ => None,
    };
    CameraProof {
        id: camera.id.clone(),
        name: camera.name.clone(),
        schedule: assessed.schedule,
        verdict: assessed.verdict,
        scheduled_secs: assessed.scheduled_ms / 1000,
        recorded_secs: assessed.recorded_ms / 1000,
        coverage_pct: assessed.coverage_pct,
        gaps,
        segment_count: rows.recordings.len() as u64,
        note,
        clock: None,
        playback: None,
    }
}

/// Run one check of `snapshot` (see the module documentation). Stops early,
/// with an error, when `cancel` is cancelled.
pub async fn run_check(
    snapshot: Snapshot,
    options: ProofOptions,
    progress: Progress,
    cancel: CancellationToken,
) -> Result<ProofReport, String> {
    // Stopped with this check, however it ends (its time limit drops it):
    // the threads reading the index and files stop at their next step.
    let cancel = cancel.child_token();
    let _stop = cancel.clone().drop_guard();
    let now = OffsetDateTime::now_utc();
    let now_ms = ms(now);
    let (start, end, window_label) =
        window_bounds(options.window, now).ok_or("The recorder's time zone could not be read")?;
    let period = (start, end);
    progress("Reading the recording index", 0.05);

    let Snapshot {
        cameras,
        stopped,
        settings,
        db,
        drives,
        channels,
        history,
    } = snapshot;
    let read = {
        let cameras = cameras.clone();
        let cancel = cancel.clone();
        let progress = Arc::clone(&progress);
        let latest = options.verify_playback;
        tokio::task::spawn_blocking(move || {
            read_index(&db, &cameras, period, latest, now_ms, &cancel, &progress)
        })
        .await
        .map_err(|_| "The recording index could not be read".to_owned())??
    };

    let slots = coverage::calendar_slots(start, end, crate::local_time::calendar_at);
    let mut proofs: Vec<CameraProof> = cameras
        .iter()
        .map(|camera| {
            let since = settings.since(camera, now_ms);
            camera_proof(camera, &slots, period, read.rows.get(&camera.id), since)
        })
        .collect();
    let oldest_footage_ts = read
        .rows
        .values()
        .filter_map(|rows| rows.oldest_footage)
        .min();

    if cancel.is_cancelled() {
        return Err("Cancelled".into());
    }
    progress("Checking the recording drives", 0.55);
    let errors = read.storage_problems;
    let roots: Vec<std::path::PathBuf> = drives.iter().map(|drive| drive.path.clone()).collect();
    let storage =
        tokio::task::spawn_blocking(move || checks::storage(&drives, errors, checks::read_space))
            .await
            .map_err(|_| "The recording drives could not be checked".to_owned())?;
    let alerts = checks::alert_delivery(&channels, &history, now_ms - DAY_MS);

    if options.check_clocks {
        if cancel.is_cancelled() {
            return Err("Cancelled".into());
        }
        progress("Checking camera clocks", 0.65);
        let asked: Vec<(String, Option<String>)> = cameras
            .iter()
            .map(|camera| (camera.id.clone(), camera.onvif.clone()))
            .collect();
        let mut clocks = tokio::select! {
            () = cancel.cancelled() => return Err("Cancelled".into()),
            clocks = checks::camera_clocks(asked) => clocks,
        };
        for proof in &mut proofs {
            proof.clock = clocks.remove(&proof.id);
        }
    }

    if options.verify_playback {
        if cancel.is_cancelled() {
            return Err("Cancelled".into());
        }
        progress("Opening each camera's latest recording", 0.8);
        let latest: Vec<(String, Option<index::LatestSegment>)> = cameras
            .iter()
            .map(|camera| {
                let found = read
                    .rows
                    .get(&camera.id)
                    .and_then(|rows| rows.latest.clone());
                (camera.id.clone(), found)
            })
            .collect();
        let cancel_files = cancel.clone();
        let mut checked: HashMap<String, super::PlaybackCheck> =
            tokio::task::spawn_blocking(move || {
                checks::playback_checks(
                    latest,
                    &roots,
                    || cancel_files.is_cancelled(),
                    checks::verify_bounded,
                )
            })
            .await
            .map_err(|_| "The recordings could not be opened".to_owned())?;
        if cancel.is_cancelled() {
            return Err("Cancelled".into());
        }
        for proof in &mut proofs {
            proof.playback = checked.remove(&proof.id);
        }
    }

    let mut report = ProofReport {
        generated_at_ms: now_ms,
        window: options.window,
        window_start_ms: start,
        window_end_ms: end,
        window_label,
        timezone: crate::local_time::effective().name,
        cameras: proofs,
        stopped_cameras: stopped,
        oldest_footage_ts,
        oldest_footage_days: oldest_footage_ts.map(|oldest| ((now_ms - oldest) / DAY_MS).max(0)),
        storage,
        alerts,
        clocks_checked: options.check_clocks,
        playback_checked: options.verify_playback,
        summary: String::new(),
        level: "ok",
    };
    report.summary = digest::summary(&report);
    report.level = digest::level(&report);
    progress("Done", 1.0);
    Ok(report)
}

/// Where an on-demand check is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Done,
    Failed,
    Cancelled,
}

/// A digest as sent: when, what, and to which channels how.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DigestOutcome {
    pub sent_at_ms: i64,
    pub title: String,
    pub summary: String,
    pub test: bool,
    pub deliveries: Vec<Delivery>,
}

/// The on-demand check, as `recording.proof.status` reports it.
#[derive(Debug, Clone, Serialize)]
pub struct ProofJob {
    pub id: u64,
    pub state: JobState,
    pub stage: String,
    /// 0–1.
    pub progress: f32,
    pub started_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<i64>,
    pub window: Window,
    pub verify_playback: bool,
    pub check_clocks: bool,
    pub send_digest: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<ProofReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<DigestOutcome>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    job: Option<ProofJob>,
    cancel: Option<CancellationToken>,
    last_report: Option<ProofReport>,
    last_digest: Option<DigestOutcome>,
    settings: settings_log::SettingsLog,
}

/// The on-demand job and the latest results, shared by IPC and the daily
/// digest.
#[derive(Default)]
pub struct ProofService {
    inner: Mutex<Inner>,
}

impl ProofService {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Since when each camera's recording settings are what they are.
    pub fn settings(&self) -> settings_log::SettingsLog {
        self.lock().settings.clone()
    }

    pub fn load_settings(&self, log: settings_log::SettingsLog) {
        self.lock().settings = log;
    }

    /// Note the settings now; the log to write when something changed.
    pub fn note_settings(
        &self,
        cameras: &[CameraInput],
        now_ms: i64,
    ) -> Option<settings_log::SettingsLog> {
        let mut inner = self.lock();
        let changed = inner.settings.note(cameras, now_ms);
        changed.then(|| inner.settings.clone())
    }

    /// A new job, or `None` while one is running (its id then).
    pub fn begin(
        &self,
        options: ProofOptions,
        send_digest: bool,
    ) -> Result<(u64, CancellationToken), u64> {
        let mut inner = self.lock();
        if let Some(job) = inner.job.as_ref().filter(|j| j.state == JobState::Running) {
            return Err(job.id);
        }
        inner.next_id += 1;
        let id = inner.next_id;
        let cancel = CancellationToken::new();
        inner.cancel = Some(cancel.clone());
        inner.job = Some(ProofJob {
            id,
            state: JobState::Running,
            stage: "Starting".into(),
            progress: 0.0,
            started_ms: crate::events::now_ms(),
            finished_ms: None,
            window: options.window,
            verify_playback: options.verify_playback,
            check_clocks: options.check_clocks,
            send_digest,
            error: None,
            report: None,
            digest: None,
        });
        Ok((id, cancel))
    }

    /// Job `id` reached `stage`.
    pub fn progress(&self, id: u64, stage: &str, fraction: f32) {
        let mut inner = self.lock();
        if let Some(job) = inner
            .job
            .as_mut()
            .filter(|j| j.id == id && j.state == JobState::Running)
        {
            job.stage = stage.to_owned();
            job.progress = fraction.clamp(0.0, 1.0);
        }
    }

    /// Job `id` ended with `result` (and the digest it sent).
    pub fn finish(
        &self,
        id: u64,
        result: Result<ProofReport, String>,
        digest: Option<DigestOutcome>,
    ) {
        let mut inner = self.lock();
        let cancelled = inner.cancel.as_ref().is_some_and(|c| c.is_cancelled());
        if let Ok(report) = &result {
            inner.last_report = Some(report.clone());
        }
        if let Some(digest) = &digest {
            inner.last_digest = Some(digest.clone());
        }
        let Some(job) = inner.job.as_mut().filter(|j| j.id == id) else {
            return;
        };
        job.finished_ms = Some(crate::events::now_ms());
        job.digest = digest;
        match result {
            Ok(report) => {
                job.state = JobState::Done;
                job.stage = "Done".into();
                job.progress = 1.0;
                job.report = Some(report);
            }
            Err(_) if cancelled => {
                job.state = JobState::Cancelled;
                job.stage = "Cancelled".into();
            }
            Err(error) => {
                job.state = JobState::Failed;
                job.stage = "Failed".into();
                job.error = Some(error);
            }
        }
        inner.cancel = None;
    }

    /// The latest job (running or ended), if any.
    pub fn job(&self) -> Option<ProofJob> {
        self.lock().job.clone()
    }

    /// Cancel the running job (`id`, or whichever runs); whether one was.
    pub fn cancel(&self, id: Option<u64>) -> bool {
        let inner = self.lock();
        let running = inner
            .job
            .as_ref()
            .is_some_and(|j| j.state == JobState::Running && id.is_none_or(|id| id == j.id));
        if running {
            if let Some(cancel) = &inner.cancel {
                cancel.cancel();
            }
        }
        running
    }

    pub fn last_report(&self) -> Option<ProofReport> {
        self.lock().last_report.clone()
    }

    pub fn set_last_report(&self, report: ProofReport) {
        self.lock().last_report = Some(report);
    }

    pub fn last_digest(&self) -> Option<DigestOutcome> {
        self.lock().last_digest.clone()
    }

    pub fn set_last_digest(&self, digest: DigestOutcome) {
        self.lock().last_digest = Some(digest);
    }
}

/// Send `report`'s digest to the daily proof's channels (every enabled
/// alert channel when it names none; this computer's desktop when there is
/// no channel at all and a desktop runs). Remembered as the latest digest.
pub async fn send_digest(
    state: &Arc<RwLock<AppState>>,
    report: &ProofReport,
    test: bool,
) -> DigestOutcome {
    let (channels, site, headless, alerts, service) = {
        let st = state.read().await;
        let wanted = &st.config.daily_proof.channel_ids;
        let channels: Vec<AlertChannel> = st
            .config
            .alerts
            .channels
            .iter()
            .filter(|channel| channel.enabled)
            .filter(|channel| wanted.is_empty() || wanted.contains(&channel.id))
            .cloned()
            .collect();
        (
            channels,
            st.config.site_name.clone(),
            st.headless(),
            Arc::clone(&st.alerts),
            Arc::clone(&st.proof),
        )
    };
    let title = digest::title(&site, test);
    let deliveries = alerts
        .send_notice(&channels, &title, &report.summary, headless, test)
        .await;
    let outcome = DigestOutcome {
        sent_at_ms: crate::events::now_ms(),
        title,
        summary: report.summary.clone(),
        test,
        deliveries,
    };
    service.set_last_digest(outcome.clone());
    outcome
}

/// Start an on-demand check of the recorder in `state` (the "Test my
/// system" job): `Ok(id)` of the new job, or `Err(id)` of the one running.
pub fn start(
    state: Arc<RwLock<AppState>>,
    service: Arc<ProofService>,
    options: ProofOptions,
    send: bool,
) -> Result<u64, u64> {
    let (id, cancel) = service.begin(options, send)?;
    tokio::spawn(async move {
        let snapshot = {
            let st = state.read().await;
            Snapshot::of(&st)
        };
        let progress: Progress = {
            let service = Arc::clone(&service);
            Arc::new(move |stage: &str, fraction: f32| service.progress(id, stage, fraction))
        };
        let result = tokio::select! {
            () = cancel.cancelled() => Err("Cancelled".to_owned()),
            ran = tokio::time::timeout(
                RUN_TIMEOUT,
                run_check(snapshot, options, progress, cancel.clone()),
            ) => ran.unwrap_or_else(|_| Err("The check took too long and was stopped".to_owned())),
        };
        if let Err(error) = &result {
            if !cancel.is_cancelled() {
                tracing::warn!(%error, "Recording proof check failed");
            }
        }
        let digest = match &result {
            Ok(report) if send && !cancel.is_cancelled() => {
                service.progress(id, "Sending the digest", 0.95);
                Some(send_digest(&state, report, true).await)
            }
            _ => None,
        };
        service.finish(id, result, digest);
    });
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;
    use crate::recording::proof::{PlaybackStatus, ScheduleKind};

    const MIN: i64 = 60_000;

    fn no_progress() -> Progress {
        Arc::new(|_: &str, _: f32| {})
    }

    fn camera(id: &str, recording_on: bool, mode: RecordingMode) -> CameraInput {
        CameraInput {
            id: id.into(),
            name: format!("Camera {id}"),
            recording_on,
            mode,
            rules: Vec::new(),
            onvif: None,
        }
    }

    fn snapshot(cameras: Vec<CameraInput>, db: rusqlite::Connection) -> Snapshot {
        Snapshot {
            stopped: Vec::new(),
            settings: settings_log::SettingsLog::default(),
            cameras,
            db: Arc::new(Mutex::new(db)),
            drives: vec![checks::DriveSnapshot {
                kept_at_percent: 90,
                path: "/rec".into(),
                missing: None,
                space: Some((1 << 40, 1 << 39)),
            }],
            channels: Vec::new(),
            history: Vec::new(),
        }
    }

    fn insert(conn: &rusqlite::Connection, camera: &str, start: i64, end: i64, path: &str) {
        conn.execute(
            "INSERT INTO segments (camera_id, start_ts, end_ts, path, size_bytes, timing_exact) \
             VALUES (?1, ?2, ?3, ?4, 100, 1)",
            rusqlite::params![camera, start, end, path],
        )
        .unwrap();
    }

    #[test]
    fn yesterday_is_the_recorders_previous_local_day() {
        let _zone = crate::local_time::testing::change_blocking();
        crate::local_time::set_zone(Some("Asia/Tokyo")).unwrap();
        // 2026-12-25 03:00 UTC is 12:00 on the 25th in Tokyo.
        let now = OffsetDateTime::from_unix_timestamp(1_798_167_600).unwrap();
        let (start, end, label) = window_bounds(Window::Yesterday, now).unwrap();
        // Tokyo's 24 Dec 00:00 is 23 Dec 15:00 UTC.
        assert_eq!(start, 1_798_038_000_000);
        assert_eq!(end - start, DAY_MS);
        assert_eq!(label, "Thu 24 Dec");
        let (start, end, label) = window_bounds(Window::Last24h, now).unwrap();
        assert_eq!(end, 1_798_167_600_000 - INDEX_LAG_MS);
        assert_eq!(end - start, DAY_MS);
        assert_eq!(label, "24 Dec 11:57 – 25 Dec 11:57");
    }

    /// The whole check over an in-memory index: a camera that recorded all
    /// of yesterday, one with a gap, an event-only camera, a camera with
    /// recording off; a deleted recording that does not count.
    #[tokio::test]
    async fn a_check_reports_every_camera_from_the_index() {
        let _zone = crate::local_time::testing::steady().await;
        let now = OffsetDateTime::now_utc();
        let (start, end, _) = window_bounds(Window::Yesterday, now).unwrap();
        let dir = std::env::temp_dir().join(format!("nw-proof-run-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let good_file = dir.join("latest.mkv");
        std::fs::write(
            &good_file,
            crate::recording::mkv_timing::testing::recorded_segment(&[0, 1000], Some(40)),
        )
        .unwrap();
        let conn = crate::db::connection::open_in_memory().unwrap();
        let mut at = start - 2 * MIN;
        while at < end + 2 * MIN {
            insert(&conn, "full", at, at + MIN - 2_000, "/rec/full.mkv");
            let in_gap = at >= start + 600 * MIN && at < start + 620 * MIN;
            if !in_gap {
                insert(&conn, "gappy", at, at + MIN, "/rec/gappy.mkv");
            }
            at += MIN;
        }
        // The gap's minutes are listed with their files deleted.
        conn.execute(
            "INSERT INTO segments (camera_id, start_ts, end_ts, path, local_deleted) \
             VALUES ('gappy', ?1, ?2, '/rec/deleted.mkv', 1)",
            rusqlite::params![start + 600 * MIN, start + 620 * MIN],
        )
        .unwrap();
        insert(
            &conn,
            "events",
            start + 60 * MIN,
            start + 61 * MIN,
            "/rec/e.mkv",
        );
        // The newest finished recording of "full" is a real file.
        insert(
            &conn,
            "full",
            end + 3 * MIN,
            end + 4 * MIN,
            &good_file.to_string_lossy(),
        );
        let cameras = vec![
            camera("full", true, RecordingMode::Continuous),
            camera("gappy", true, RecordingMode::Continuous),
            camera("events", true, RecordingMode::Events),
            camera("off", false, RecordingMode::Continuous),
        ];
        let options = ProofOptions {
            window: Window::Yesterday,
            verify_playback: true,
            check_clocks: false,
        };
        let report = run_check(
            snapshot(cameras, conn),
            options,
            no_progress(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let by_id = |id: &str| report.cameras.iter().find(|c| c.id == id).unwrap();
        assert_eq!(by_id("full").verdict, Verdict::Full);
        assert_eq!(by_id("full").schedule, ScheduleKind::Continuous);
        let gappy = by_id("gappy");
        assert_eq!(gappy.verdict, Verdict::Gaps);
        assert_eq!(gappy.gaps.len(), 1);
        assert_eq!(
            (gappy.gaps[0].start_ts, gappy.gaps[0].end_ts),
            (start + 600 * MIN, start + 620 * MIN)
        );
        assert_eq!(gappy.gaps[0].duration_secs, 20 * 60);
        assert_eq!(by_id("events").verdict, Verdict::EventOnly);
        assert_eq!(by_id("events").segment_count, 1);
        assert_eq!(by_id("off").verdict, Verdict::NotScheduled);
        assert_eq!(
            by_id("off").note.as_deref(),
            Some("Recording is off for this camera")
        );
        assert_eq!(
            by_id("full").playback.as_ref().unwrap().status,
            PlaybackStatus::Verified
        );
        // The newest of "gappy" is listed but not on disk.
        assert_eq!(
            by_id("gappy").playback.as_ref().unwrap().status,
            PlaybackStatus::Missing
        );
        assert_eq!(
            by_id("off").playback.as_ref().unwrap().status,
            PlaybackStatus::NoRecentFile
        );
        assert_eq!(report.oldest_footage_ts, Some(start - 2 * MIN));
        assert!(report.oldest_footage_days.unwrap() >= 1);
        assert!(report
            .summary
            .starts_with("1 of 2 cameras missed some recording yesterday."));
        assert!(report.summary.contains("Camera gappy: recorded "));
        assert_eq!(report.level, "warning");
        assert_eq!(report.storage.error_events_24h, Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_cancelled_check_stops() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let conn = crate::db::connection::open_in_memory().unwrap();
        let result = run_check(
            snapshot(vec![camera("a", true, RecordingMode::Continuous)], conn),
            ProofOptions::default(),
            no_progress(),
            cancel,
        )
        .await;
        assert_eq!(result.unwrap_err(), "Cancelled");
    }

    #[test]
    fn one_job_runs_at_a_time_and_can_be_cancelled() {
        let service = ProofService::default();
        let (first, cancel) = service.begin(ProofOptions::default(), false).unwrap();
        assert_eq!(
            service.begin(ProofOptions::default(), false).unwrap_err(),
            first
        );
        service.progress(first, "Reading the recording index", 0.4);
        let job = service.job().unwrap();
        assert_eq!(job.state, JobState::Running);
        assert_eq!(job.stage, "Reading the recording index");
        assert!(!service.cancel(Some(first + 1)), "another id");
        assert!(service.cancel(None));
        assert!(cancel.is_cancelled());
        service.finish(first, Err("Cancelled".into()), None);
        assert_eq!(service.job().unwrap().state, JobState::Cancelled);
        assert!(!service.cancel(None), "nothing runs");
        let (second, _) = service.begin(ProofOptions::default(), false).unwrap();
        assert_eq!(second, first + 1);
        service.finish(second, Err("index broken".into()), None);
        let failed = service.job().unwrap();
        assert_eq!(failed.state, JobState::Failed);
        assert_eq!(failed.error.as_deref(), Some("index broken"));
        assert!(service.last_report().is_none());
        let (third, _) = service.begin(ProofOptions::default(), false).unwrap();
        let report = crate::recording::proof::digest::tests::report(Vec::new());
        service.finish(third, Ok(report.clone()), None);
        assert_eq!(service.job().unwrap().state, JobState::Done);
        assert_eq!(service.last_report(), Some(report));
    }

    /// Through the recorder's state: a job started, followed to its end,
    /// with a test digest that lands on this computer's desktop.
    #[tokio::test]
    async fn a_job_runs_on_the_recorder_and_sends_a_test_digest() {
        let path = std::env::temp_dir().join(format!("nw-proof-job-{}.json", uuid::Uuid::new_v4()));
        let mut config = AppConfig::default();
        config.alerts = serde_json::from_value(serde_json::json!({
            "channels": [{"id": "desk", "name": "This computer", "kind": "desktop"}]
        }))
        .unwrap();
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let (service, alerts) = {
            let st = state.read().await;
            (Arc::clone(&st.proof), Arc::clone(&st.alerts))
        };
        let (seq, _) = alerts.desktop_since(None);
        let id = start(
            Arc::clone(&state),
            Arc::clone(&service),
            ProofOptions::default(),
            true,
        )
        .unwrap();
        for _ in 0..200 {
            if service
                .job()
                .is_some_and(|job| job.state != JobState::Running)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let job = service.job().unwrap();
        assert_eq!(job.id, id);
        assert_eq!(job.state, JobState::Done, "{job:?}");
        let report = job.report.unwrap();
        assert!(
            report.summary.starts_with("No cameras are set up."),
            "{}",
            report.summary
        );
        let digest = job.digest.unwrap();
        assert!(digest.test);
        assert_eq!(digest.deliveries.len(), 1);
        assert!(digest.deliveries[0].ok);
        let (_, shown) = alerts.desktop_since(Some(seq));
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].message, report.summary);
        assert!(shown[0].title.starts_with("Recording proof (test)"));
        assert_eq!(service.last_digest(), Some(digest));
        let _ = std::fs::remove_file(&path);
    }
}
