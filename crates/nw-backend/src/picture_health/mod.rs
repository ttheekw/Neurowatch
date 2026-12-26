//! Camera picture health: a brand-independent check that each camera's
//! picture still shows what it should. Now and then a small picture of the
//! camera is compared with a reference picture kept for it, to warn when the
//! camera is covered, blinded or sprayed, moved or re-aimed, out of focus or
//! dirty, or stuck in night mode, and to hint at a spider web or IR glare.
//!
//! It never gets in the way of live viewing or recording:
//!
//! - pictures come only from streams already flowing
//!   ([`crate::snapshot::SnapshotService::capture_passive`]): no camera
//!   connection or USB device is ever opened for it, a picture is decoded
//!   only while no snapshot is being made, and a masked camera gives only
//!   masked pictures;
//! - off until a user turns it on;
//! - one check at a time, each with a time limit, its decoding and file work
//!   off the async threads, started as far apart as the cameras allow
//!   ([`Scheduler::period_ms`]);
//! - the worker starts two minutes after the recorder; [`PictureHealth::new`]
//!   does no I/O;
//! - every error is logged and ends the check quietly: nothing here
//!   panics, and nothing raises an event unless a finding is confirmed
//!   ([`tracker`]).
//!
//! A confirmed finding raises a [`EventKind::Tamper`] event (topic
//! `picture_health/<kind>`) with the current picture as its picture, so
//! alert rules, notifications and event lists take it as they are. The
//! spider web / IR glare hint is never an event.
//!
//! Settings live in their own file ([`store`]), never in the recorder's
//! configuration. IPC: `picture_health.status`, `.check_now`,
//! `.set_reference` and `.configure`
//! ([`crate::ipc::picture_health_handler`]).

pub mod analyze;
pub mod detect;
pub mod schedule;
pub mod store;
pub mod tracker;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use image::RgbImage;
use nw_core::camera::{CameraConfig, CameraId};
use nw_core::event::{EventKind, EventNotice, EventPhase, EventSource};
use nw_core::picture_health::{CameraPictureHealth, PictureHealthSettings, PictureStatus};
use tokio::sync::{broadcast, mpsc, RwLock};

use crate::app_state::AppState;
use crate::events::{EventHub, NewEvent};
use analyze::{analyze, Prepared, Scene, Thresholds};
use schedule::Scheduler;
use store::{LoadedReference, ReferenceMeta, ReferenceSource, ReferenceStore};
use tracker::{Action, CameraTracker, Sample};

/// The worker waits this long after the recorder starts.
const START_DELAY: Duration = Duration::from_secs(120);
/// One scheduled check starts per tick; ticks are closer with many cameras.
const TICK: Duration = Duration::from_secs(30);
/// Longest a picture is waited for.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest the analysis and file work of one check may take.
const WORK_TIMEOUT: Duration = Duration::from_secs(10);
/// The picture asked for, at most (the shape kept).
const CAPTURE_SIZE: (u32, u32) = (320, 180);
const JPEG_QUALITY: u8 = 85;
/// A camera streaming this long without a break gets a reference picture by
/// itself.
const AUTO_REFERENCE_AFTER_MS: i64 = 10 * 60 * 1000;
/// "This view is correct" without a fresh picture uses the last one when it
/// is at most this old.
const LATEST_MAX_AGE: Duration = Duration::from_secs(30 * 60);
/// "Check now" at most this often per camera.
const CHECK_NOW_GAP: Duration = Duration::from_secs(30);
/// Requests waiting at once.
const QUEUE: usize = 16;
/// Pictures sent over IPC are at most this large.
pub const MAX_IPC_PICTURE: usize = 128 * 1024;
/// Motion events kept per camera, from the last hour.
const MOTION_WINDOW_MS: i64 = 60 * 60 * 1000;
const MAX_MOTION: usize = 256;
/// A picture whose shape differs more than this from the reference's makes
/// the reference stale.
const SHAPE_TOLERANCE: f64 = 0.03;

const WAITING_FOR_PICTURE: &str = "Waiting for a live picture";
const NO_PICTURE: &str = "Could not get a picture";
const NO_PICTURE_TRY_AGAIN: &str = "Could not get a picture; try again";
const MASKS_CHANGED: &str = "Privacy masks changed; confirm the view";
const SHAPE_CHANGED: &str = "The camera's picture shape changed; confirm the view";
pub const TURNED_OFF: &str = "Picture checks are off (Settings → General)";
const NOT_CHECKED: &str = "Not checked yet";
const NOT_SAVED: &str = "The reference picture could not be saved";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where picture health keeps its files: `<local data dir>/neurowatch/
/// picture-health`, next to event pictures.
#[cfg(not(test))]
pub fn default_root() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("neurowatch")
        .join("picture-health")
}

/// This crate's tests never touch the user's real files.
#[cfg(test)]
pub fn default_root() -> PathBuf {
    std::env::temp_dir().join(format!("nw-picture-health-tests-{}", std::process::id()))
}

/// What the worker is asked to do.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Request {
    /// Check the camera now.
    CheckNow(CameraId),
    /// "This view is correct": take a reference picture now.
    SetReference(CameraId),
    /// The camera was removed: drop what is kept for it.
    Forget(CameraId),
}

impl Request {
    fn camera(&self) -> &str {
        match self {
            Self::CheckNow(id) | Self::SetReference(id) | Self::Forget(id) => id,
        }
    }
}

/// Whether a request was queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queued {
    Yes,
    No(&'static str),
}

/// The picture health service, shared through [`AppState`]: its status,
/// settings and requests. The checks run in [`run`].
pub struct PictureHealth {
    store: Arc<ReferenceStore>,
    status: Mutex<HashMap<CameraId, CameraPictureHealth>>,
    settings: Mutex<PictureHealthSettings>,
    /// The settings file has been read.
    loaded: tokio::sync::OnceCell<()>,
    /// Settings are changed one at a time.
    configuring: tokio::sync::Mutex<()>,
    requests: mpsc::Sender<Request>,
    inbox: Mutex<Option<mpsc::Receiver<Request>>>,
    pending: Mutex<HashSet<Request>>,
    asked: Mutex<HashMap<CameraId, Instant>>,
}

impl PictureHealth {
    /// No disk I/O: the settings are read when first needed.
    pub fn new(root: PathBuf) -> Self {
        let (requests, inbox) = mpsc::channel(QUEUE);
        Self {
            store: Arc::new(ReferenceStore::new(root)),
            status: Mutex::default(),
            settings: Mutex::new(PictureHealthSettings::default()),
            loaded: tokio::sync::OnceCell::new(),
            configuring: tokio::sync::Mutex::new(()),
            requests,
            inbox: Mutex::new(Some(inbox)),
            pending: Mutex::default(),
            asked: Mutex::default(),
        }
    }

    pub fn store(&self) -> &ReferenceStore {
        &self.store
    }

    /// Read the settings file once (off the async threads).
    pub async fn ensure_loaded(&self) {
        self.loaded
            .get_or_init(|| async {
                let store = Arc::clone(&self.store);
                let read = tokio::time::timeout(
                    WORK_TIMEOUT,
                    tokio::task::spawn_blocking(move || store.load_settings()),
                )
                .await;
                if let Ok(Ok(settings)) = read {
                    *lock(&self.settings) = settings;
                }
            })
            .await;
    }

    pub fn settings(&self) -> PictureHealthSettings {
        lock(&self.settings).clone()
    }

    /// Change the settings as `change` says, and save them.
    pub async fn configure(
        &self,
        change: impl FnOnce(&mut PictureHealthSettings),
    ) -> Result<PictureHealthSettings, String> {
        self.ensure_loaded().await;
        let _one = self.configuring.lock().await;
        let mut settings = self.settings();
        change(&mut settings);
        let settings = settings.clamped();
        let store = Arc::clone(&self.store);
        let saved = settings.clone();
        let written = tokio::time::timeout(
            WORK_TIMEOUT,
            tokio::task::spawn_blocking(move || store.save_settings(&saved)),
        )
        .await;
        match written {
            Ok(Ok(Ok(()))) => {
                *lock(&self.settings) = settings.clone();
                Ok(settings)
            }
            Ok(Ok(Err(error))) => {
                tracing::warn!(%error, "Picture health settings could not be saved");
                Err("The picture check settings could not be saved".into())
            }
            _ => Err("The picture check settings could not be saved".into()),
        }
    }

    /// Ask the worker for something. A check or reference already waiting
    /// for the camera is not asked twice; "Check now" at most every 30 s.
    pub fn request(&self, request: Request) -> Queued {
        if let Request::CheckNow(id) = &request {
            let recent = lock(&self.asked)
                .get(id)
                .is_some_and(|at| at.elapsed() < CHECK_NOW_GAP);
            if recent {
                return Queued::No("A check was asked for less than 30 seconds ago");
            }
        }
        let tracked = !matches!(request, Request::Forget(_));
        if tracked && !lock(&self.pending).insert(request.clone()) {
            return Queued::No("Already waiting");
        }
        if self.requests.try_send(request.clone()).is_err() {
            lock(&self.pending).remove(&request);
            return Queued::No("The picture checks are busy; try again");
        }
        if let Request::CheckNow(id) = &request {
            lock(&self.asked).insert(id.clone(), Instant::now());
        }
        Queued::Yes
    }

    fn done(&self, request: &Request) {
        lock(&self.pending).remove(request);
    }

    fn is_pending(&self, id: &str) -> bool {
        lock(&self.pending).iter().any(|r| r.camera() == id)
    }

    pub(crate) fn take_inbox(&self) -> Option<mpsc::Receiver<Request>> {
        lock(&self.inbox).take()
    }

    fn publish(&self, id: &str, health: CameraPictureHealth) {
        lock(&self.status).insert(id.to_owned(), health);
    }

    fn unpublish(&self, id: &str) {
        lock(&self.status).remove(id);
        lock(&self.asked).remove(id);
    }

    /// The picture health of `cameras` as known now.
    pub fn status(&self, cameras: &[CameraId]) -> BTreeMap<CameraId, CameraPictureHealth> {
        let settings = self.settings();
        let published = lock(&self.status).clone();
        let mut out = BTreeMap::new();
        for id in cameras {
            let mut health = published
                .get(id)
                .cloned()
                .unwrap_or_else(|| CameraPictureHealth {
                    status: PictureStatus::NoReference,
                    reason: Some(NOT_CHECKED.into()),
                    ..CameraPictureHealth::default()
                });
            health.enabled = settings.checks(id);
            if !health.enabled {
                health.status = PictureStatus::Disabled;
                health.reason = (!settings.enabled).then(|| TURNED_OFF.into());
                health.findings.clear();
                health.hint = None;
                health.zones_may_not_line_up = false;
            } else if self.is_pending(id) {
                health.status = PictureStatus::Checking;
            } else if health.status == PictureStatus::Disabled {
                // Turned on since; the next tick says more.
                health.status = if health.reference_captured_ms.is_some() {
                    PictureStatus::Ok
                } else {
                    PictureStatus::NoReference
                };
                health.reason = Some(NOT_CHECKED.into());
            }
            out.insert(id.clone(), health);
        }
        out
    }

    /// The reference ("before") and last ("after") pictures of `camera`,
    /// each when there is one taken under its masks and no larger than
    /// [`MAX_IPC_PICTURE`].
    pub async fn pictures(&self, camera: &CameraConfig) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        let store = Arc::clone(&self.store);
        let id = camera.id.clone();
        let masks = store::mask_hash(camera);
        let read = tokio::time::timeout(
            WORK_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let small = |jpeg: Vec<u8>| (jpeg.len() <= MAX_IPC_PICTURE).then_some(jpeg);
                (
                    store.reference_jpeg(&id, &masks).and_then(small),
                    store
                        .load_latest(&id, &masks)
                        .map(|(jpeg, _)| jpeg)
                        .and_then(small),
                )
            }),
        )
        .await;
        match read {
            Ok(Ok(pictures)) => pictures,
            _ => (None, None),
        }
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where pictures of a camera come from (tests give their own).
pub trait FrameSource: Send + Sync {
    /// A small picture of `camera` from a stream already flowing, or
    /// `Ok(None)` when there is none.
    fn frame(&self, camera: CameraConfig) -> BoxFuture<'_, Result<Option<RgbImage>, String>>;
}

/// Pictures from [`crate::snapshot::SnapshotService::capture_passive`] only.
struct Passive(Arc<crate::snapshot::SnapshotService>);

impl FrameSource for Passive {
    fn frame(&self, camera: CameraConfig) -> BoxFuture<'_, Result<Option<RgbImage>, String>> {
        Box::pin(
            self.0
                .capture_passive(camera, CAPTURE_SIZE.0, CAPTURE_SIZE.1),
        )
    }
}

/// The worker's time limits.
#[derive(Debug, Clone, Copy)]
struct Timing {
    start_delay: Duration,
    tick: Duration,
    capture_timeout: Duration,
    work_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            start_delay: START_DELAY,
            tick: TICK,
            capture_timeout: CAPTURE_TIMEOUT,
            work_timeout: WORK_TIMEOUT,
        }
    }
}

/// A loaded reference picture.
struct Reference {
    meta: ReferenceMeta,
    prepared: Prepared,
    colorful: bool,
}

/// What the worker knows of one camera.
#[derive(Default)]
struct CameraRecord {
    tracker: CameraTracker,
    /// The privacy masks ([`store::mask_hash`]) the kept pictures are of.
    masks: String,
    reference: Option<Arc<Reference>>,
    /// Why there is no usable reference, when there was one.
    stale: Option<String>,
    /// Why the last check said nothing.
    reason: Option<String>,
    unavailable: bool,
    last_checked_ms: Option<i64>,
}

/// A camera as the worker needs it, copied out of the state lock.
#[derive(Clone)]
struct View {
    camera: CameraConfig,
    streaming: bool,
    zones_or_masks: bool,
    steerable: bool,
}

/// A picture made ready: its JPEG (the "after" picture) and analysis form.
struct Examined {
    jpeg: Arc<Vec<u8>>,
    prepared: Prepared,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    Scheduled,
    Asked,
    SetReference,
}

fn encode_jpeg(image: &RgbImage) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY)
        .encode_image(image)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

fn decode_jpeg(jpeg: &[u8]) -> Result<RgbImage, String> {
    image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .map(|image| image.to_rgb8())
        .map_err(|error| error.to_string())
}

/// `frame` as JPEG, decoded again (the reference is read from a JPEG too, so
/// compression treats both alike), analysed; the JPEG is saved as the
/// camera's latest picture.
fn examine_blocking(
    store: &ReferenceStore,
    camera: &CameraConfig,
    frame: &RgbImage,
) -> Result<Examined, String> {
    let id = &camera.id;
    let jpeg = encode_jpeg(frame)?;
    let decoded = decode_jpeg(&jpeg)?;
    let prepared = Prepared::from_rgb(&decoded, &camera.privacy_masks).ok_or("Empty picture")?;
    if let Err(error) = store.save_latest(id, &store::mask_hash(camera), &jpeg) {
        tracing::debug!(camera = %id, %error, "Picture health: latest picture not saved");
    }
    Ok(Examined {
        jpeg: Arc::new(jpeg),
        prepared,
        width: frame.width(),
        height: frame.height(),
    })
}

/// A camera's kept state and reference, read from disk.
fn load_record_blocking(
    store: &ReferenceStore,
    camera: &CameraConfig,
) -> (
    Option<tracker::TrackerState>,
    Option<Reference>,
    Option<String>,
) {
    let state = store.load_state(&camera.id);
    let hash = store::mask_hash(camera);
    match store.load_reference(&camera.id, &hash) {
        LoadedReference::Ready { meta, jpeg } => {
            let prepared = decode_jpeg(&jpeg)
                .ok()
                .and_then(|image| Prepared::from_rgb(&image, &camera.privacy_masks));
            match prepared {
                Some(prepared) => {
                    let colorful = Scene::of(&prepared.features).colorful;
                    let reference = Reference {
                        meta,
                        prepared,
                        colorful,
                    };
                    (state, Some(reference), None)
                }
                None => {
                    tracing::warn!(camera = %camera.id, "Picture health reference undecodable; removed");
                    store.remove_reference(&camera.id);
                    (state, None, None)
                }
            }
        }
        LoadedReference::Stale(_) => (state, None, Some(MASKS_CHANGED.into())),
        LoadedReference::Missing | LoadedReference::Corrupt => (state, None, None),
    }
}

/// Whether two picture sizes differ in shape by more than the tolerance.
fn shape_differs(a: (u32, u32), b: (u32, u32)) -> bool {
    let ratio = |(w, h): (u32, u32)| f64::from(w) / f64::from(h.max(1));
    let (ra, rb) = (ratio(a), ratio(b));
    (ra - rb).abs() > SHAPE_TOLERANCE * ra.max(f64::MIN_POSITIVE)
}

/// Run the checks until shutdown.
pub async fn run(
    state: Arc<RwLock<AppState>>,
    hub: Arc<EventHub>,
    shutdown: broadcast::Receiver<()>,
) {
    let (service, snapshots) = {
        let st = state.read().await;
        (Arc::clone(&st.picture_health), Arc::clone(&st.snapshots))
    };
    let Some(inbox) = service.take_inbox() else {
        return;
    };
    let worker = Worker::new(
        state,
        hub,
        service,
        Passive(snapshots),
        crate::events::events_dir(),
        Timing::default(),
    );
    worker.run(inbox, shutdown).await;
}

struct Worker<S> {
    state: Arc<RwLock<AppState>>,
    hub: Arc<EventHub>,
    service: Arc<PictureHealth>,
    source: S,
    /// Where event pictures go ([`crate::events::events_dir`]).
    events_root: PathBuf,
    timing: Timing,
    scheduler: Scheduler,
    records: HashMap<CameraId, CameraRecord>,
    motion: HashMap<CameraId, VecDeque<i64>>,
    started: tokio::time::Instant,
    /// Added to the worker's clock (tests).
    skew_ms: i64,
    /// Every camera counts as streaming (tests: no camera runs there).
    all_streaming: bool,
}

impl<S: FrameSource> Worker<S> {
    fn new(
        state: Arc<RwLock<AppState>>,
        hub: Arc<EventHub>,
        service: Arc<PictureHealth>,
        source: S,
        events_root: PathBuf,
        timing: Timing,
    ) -> Self {
        let interval = i64::from(service.settings().interval_minutes) * 60_000;
        Self {
            state,
            hub,
            service,
            source,
            events_root,
            timing,
            scheduler: Scheduler::new(interval),
            records: HashMap::new(),
            motion: HashMap::new(),
            started: tokio::time::Instant::now(),
            skew_ms: 0,
            all_streaming: false,
        }
    }

    async fn run(
        mut self,
        mut inbox: mpsc::Receiver<Request>,
        mut shutdown: broadcast::Receiver<()>,
    ) {
        let mut notices = self.hub.subscribe();
        let mut listening = true;
        let mut next = tokio::time::Instant::now() + self.timing.start_delay;
        let mut surveyed = false;
        loop {
            tokio::select! {
                _ = shutdown.recv() => break,
                request = inbox.recv() => {
                    let Some(request) = request else { break };
                    tokio::select! {
                        _ = shutdown.recv() => break,
                        () = self.handle(&request) => {}
                    }
                    self.service.done(&request);
                }
                notice = notices.recv(), if listening => match notice {
                    Ok(notice) => self.note_motion(&notice),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => listening = false,
                },
                () = tokio::time::sleep_until(next) => {
                    let stop = tokio::select! {
                        _ = shutdown.recv() => true,
                        () = self.on_tick(&mut surveyed) => false,
                    };
                    if stop {
                        break;
                    }
                    next = tokio::time::Instant::now() + self.period();
                }
            }
        }
    }

    async fn on_tick(&mut self, surveyed: &mut bool) {
        self.service.ensure_loaded().await;
        if !*surveyed {
            *surveyed = true;
            self.survey().await;
        }
        self.scheduled().await;
    }

    /// Until the next scheduled check may start.
    fn period(&self) -> Duration {
        let tick = i64::try_from(self.timing.tick.as_millis()).unwrap_or(i64::MAX);
        Duration::from_millis(self.scheduler.period_ms(tick).unsigned_abs())
    }

    fn mono_ms(&self) -> i64 {
        i64::try_from(self.started.elapsed().as_millis())
            .unwrap_or(i64::MAX)
            .saturating_add(self.skew_ms)
    }

    async fn views(&self) -> Vec<View> {
        let st = self.state.read().await;
        let states = st.supervisor_states();
        st.config
            .cameras
            .iter()
            .map(|camera| View {
                streaming: self.all_streaming
                    || states
                        .get(&camera.id)
                        .is_some_and(|s| matches!(s.as_str(), "streaming" | "recording_ready")),
                zones_or_masks: !camera.motion.zones.is_empty() || camera.is_masked(),
                steerable: camera.onvif.as_ref().is_some_and(|o| o.ptz_url.is_some()),
                camera: camera.clone(),
            })
            .collect()
    }

    async fn view(&self, id: &str) -> Option<View> {
        self.views().await.into_iter().find(|v| v.camera.id == id)
    }

    async fn handle(&mut self, request: &Request) {
        self.service.ensure_loaded().await;
        match request {
            Request::CheckNow(id) => self.check(id, Why::Asked).await,
            Request::SetReference(id) => self.check(id, Why::SetReference).await,
            Request::Forget(id) => self.forget(id).await,
        }
    }

    /// Load every camera's kept state once, so status is known before each
    /// camera's first check.
    async fn survey(&mut self) {
        let settings = self.service.settings();
        for view in self.views().await {
            self.ensure_record(&view).await;
            self.publish(&view, &settings);
        }
    }

    async fn scheduled(&mut self) {
        let now = self.mono_ms();
        let settings = self.service.settings();
        let views = self.views().await;
        self.scheduler
            .set_interval(i64::from(settings.interval_minutes) * 60_000, now);
        let cameras: Vec<(CameraId, bool)> = views
            .iter()
            .map(|v| (v.camera.id.clone(), v.streaming))
            .collect();
        self.scheduler.sync(now, &cameras);
        self.records
            .retain(|id, _| cameras.iter().any(|(camera, _)| camera == id));
        for view in &views {
            self.drop_other_masks(view).await;
        }
        let next = self.scheduler.next_due(now, |id| {
            settings.checks(id) && !self.service.is_pending(id)
        });
        if let Some(id) = next {
            self.check(&id, Why::Scheduled).await;
        }
        let settings = self.service.settings();
        for view in &views {
            if self.records.contains_key(&view.camera.id) {
                self.publish(view, &settings);
            }
        }
    }

    /// The camera's privacy masks changed: what was kept under the old ones
    /// goes at once, whether or not the camera is still checked.
    async fn drop_other_masks(&mut self, view: &View) {
        let id = &view.camera.id;
        let hash = store::mask_hash(&view.camera);
        if self.records.get(id).is_none_or(|r| r.masks == hash) {
            return;
        }
        let store = Arc::clone(&self.service.store);
        let (camera, masks) = (id.clone(), hash.clone());
        let _ = tokio::time::timeout(
            self.timing.work_timeout,
            tokio::task::spawn_blocking(move || {
                // Reading them under the new masks removes the pictures.
                store.load_latest(&camera, &masks);
                store.load_reference(&camera, &masks);
            }),
        )
        .await;
        if let Some(record) = self.records.get_mut(id) {
            if record.reference.take().is_some() {
                record.stale = Some(MASKS_CHANGED.into());
            }
            record.masks = hash;
        }
    }

    async fn ensure_record(&mut self, view: &View) {
        if self.records.contains_key(&view.camera.id) {
            return;
        }
        let store = Arc::clone(&self.service.store);
        let camera = view.camera.clone();
        let loaded = tokio::time::timeout(
            self.timing.work_timeout,
            tokio::task::spawn_blocking(move || load_record_blocking(&store, &camera)),
        )
        .await;
        let mut record = CameraRecord {
            masks: store::mask_hash(&view.camera),
            ..CameraRecord::default()
        };
        match loaded {
            Ok(Ok((state, reference, stale))) => {
                record.tracker = CameraTracker::with_state(state.unwrap_or_default());
                record.reference = reference.map(Arc::new);
                record.stale = stale;
            }
            _ => {
                tracing::debug!(camera = %view.camera.id, "Picture health: kept state not read");
                record.tracker = CameraTracker::with_state(tracker::TrackerState::default());
            }
        }
        self.records.insert(view.camera.id.clone(), record);
    }

    /// Check one camera: take a picture, then compare it with the
    /// reference, or make it the reference.
    async fn check(&mut self, id: &str, why: Why) {
        let Some(view) = self.view(id).await else {
            return;
        };
        let settings = self.service.settings();
        self.ensure_record(&view).await;
        self.drop_other_masks(&view).await;
        if !settings.checks(id) && why != Why::SetReference {
            self.publish(&view, &settings);
            return;
        }
        let Some(mut record) = self.records.remove(id) else {
            return;
        };
        self.check_record(&view, &settings, why, &mut record).await;
        self.records.insert(id.to_owned(), record);
        self.publish(&view, &settings);
    }

    async fn check_record(
        &mut self,
        view: &View,
        settings: &PictureHealthSettings,
        why: Why,
        record: &mut CameraRecord,
    ) {
        let id = view.camera.id.as_str();
        let now = self.mono_ms();
        let captured = tokio::time::timeout(
            self.timing.capture_timeout,
            self.source.frame(view.camera.clone()),
        )
        .await;
        let frame = match captured {
            Ok(Ok(Some(frame))) => Some(frame),
            Ok(Ok(None)) => {
                record.unavailable = true;
                record.reason = Some(WAITING_FOR_PICTURE.into());
                None
            }
            Ok(Err(error)) => {
                tracing::debug!(camera = %id, %error, "Picture health: no picture");
                record.reason = Some(NO_PICTURE.into());
                None
            }
            Err(_) => {
                tracing::debug!(camera = %id, "Picture health: no picture in time");
                record.reason = Some(NO_PICTURE.into());
                None
            }
        };
        let examined = match frame {
            Some(frame) => self.examine(view, frame).await,
            None => None,
        };
        let Some(examined) = examined else {
            self.scheduler.failed(id, now);
            if why == Why::SetReference {
                self.promote_latest(view, record).await;
            }
            return;
        };
        record.unavailable = false;
        record.reason = None;
        record.last_checked_ms = Some(crate::events::now_ms());
        self.scheduler.checked(id, now);
        match why {
            Why::SetReference => {
                self.adopt(view, record, examined, ReferenceSource::User)
                    .await
            }
            Why::Scheduled | Why::Asked => self.judge(view, settings, record, examined).await,
        }
    }

    async fn examine(&self, view: &View, frame: RgbImage) -> Option<Examined> {
        let store = Arc::clone(&self.service.store);
        let camera = view.camera.clone();
        let done = tokio::time::timeout(
            self.timing.work_timeout,
            tokio::task::spawn_blocking(move || examine_blocking(&store, &camera, &frame)),
        )
        .await;
        match done {
            Ok(Ok(Ok(examined))) => Some(examined),
            Ok(Ok(Err(error))) => {
                tracing::debug!(camera = %view.camera.id, %error, "Picture health: picture unusable");
                None
            }
            _ => {
                tracing::debug!(camera = %view.camera.id, "Picture health: analysis did not finish");
                None
            }
        }
    }

    /// Compare a picture with the camera's reference, or take it as the
    /// reference when there is none and it may.
    async fn judge(
        &mut self,
        view: &View,
        settings: &PictureHealthSettings,
        record: &mut CameraRecord,
        examined: Examined,
    ) {
        let id = view.camera.id.as_str();
        let now = self.mono_ms();
        let hash = store::mask_hash(&view.camera);
        if record
            .reference
            .as_ref()
            .is_some_and(|r| r.meta.mask_hash != hash)
        {
            record.reference = None;
            record.stale = Some(MASKS_CHANGED.into());
        }
        if record.reference.as_ref().is_some_and(|r| {
            shape_differs(
                (r.meta.width, r.meta.height),
                (examined.width, examined.height),
            )
        }) {
            record.reference = None;
            record.stale = Some(SHAPE_CHANGED.into());
        }
        let Some(reference) = record.reference.clone() else {
            // No alert without a reference: a first one, if it may be taken.
            // One that no longer fits is replaced only by the user: a camera
            // moved or covered since would become the new normal.
            let streamed = self.scheduler.streaming_for(id, now).unwrap_or(0);
            if settings.auto_reference && record.stale.is_none() {
                if streamed >= AUTO_REFERENCE_AFTER_MS && examined.prepared.clean_for_reference() {
                    self.adopt(view, record, examined, ReferenceSource::Auto)
                        .await;
                } else if streamed < AUTO_REFERENCE_AFTER_MS && view.streaming {
                    let wait = AUTO_REFERENCE_AFTER_MS.saturating_sub(streamed) + 1000;
                    self.scheduler.recheck(id, now.saturating_add(wait));
                }
            }
            return;
        };
        let thresholds = Thresholds::for_sensitivity(settings.sensitivity);
        let analysis = analyze(
            &reference.prepared,
            record.tracker.state.color_capable || reference.colorful,
            &examined.prepared,
            &thresholds,
        );
        // An automatic reference taken in IR at night gives way to the first
        // colour picture of the same scene.
        let upgrade = reference.meta.source == ReferenceSource::Auto
            && !reference.colorful
            && analysis.scene.colorful
            && analysis.matching.c0 >= tracker::COLOUR_MATCH
            && record.tracker.state.active.is_none();
        if upgrade {
            self.adopt(view, record, examined, ReferenceSource::Auto)
                .await;
            return;
        }
        let at_ms = crate::events::now_ms();
        let local_hour = time::OffsetDateTime::from_unix_timestamp(at_ms.div_euclid(1000))
            .ok()
            .map(|at| crate::local_time::local(at).hour());
        let sample = Sample {
            at_ms,
            analysis: &analysis,
            local_hour,
            interval_ms: self.scheduler.interval_ms(),
            motion_last_hour: self.motion_count(id, at_ms),
            thresholds,
            zones_or_masks: view.zones_or_masks,
            steerable: view.steerable,
        };
        let actions = record.tracker.observe(&sample);
        let mut persist = false;
        for action in actions {
            match action {
                Action::Raise { finding, event } => {
                    tracing::info!(camera = %id, kind = finding.kind.slug(), event, "Picture health finding");
                    if event {
                        if let Some(event_id) =
                            self.raise_event(view, &finding, &examined.jpeg).await
                        {
                            record.tracker.set_event(finding.kind, event_id);
                            persist = true;
                        }
                    }
                }
                Action::Clear(kind) => {
                    tracing::info!(camera = %id, kind = kind.slug(), "Picture health finding cleared");
                }
                Action::Recheck(after_ms) => {
                    self.scheduler.recheck(id, now.saturating_add(after_ms));
                }
                Action::Persist => persist = true,
                Action::Hint(_) => {}
            }
        }
        if persist {
            self.save_state(id, record).await;
        }
    }

    /// Make `examined` the camera's reference picture.
    async fn adopt(
        &mut self,
        view: &View,
        record: &mut CameraRecord,
        examined: Examined,
        source: ReferenceSource,
    ) {
        let id = view.camera.id.as_str();
        let meta = ReferenceMeta {
            version: store::VERSION,
            camera_id: id.to_owned(),
            captured_ms: crate::events::now_ms(),
            source,
            width: examined.width,
            height: examined.height,
            mask_hash: store::mask_hash(&view.camera),
            features: examined.prepared.features.clone(),
        };
        let store = Arc::clone(&self.service.store);
        let jpeg = Arc::clone(&examined.jpeg);
        let saved_meta = meta.clone();
        let saved = tokio::time::timeout(
            self.timing.work_timeout,
            tokio::task::spawn_blocking(move || store.save_reference(&saved_meta, &jpeg)),
        )
        .await;
        if !matches!(saved, Ok(Ok(Ok(())))) {
            tracing::warn!(camera = %id, "Picture health reference could not be saved");
            record.reason = Some(NOT_SAVED.into());
            return;
        }
        let colorful = Scene::of(&examined.prepared.features).colorful;
        record.tracker.reset(colorful);
        record.reference = Some(Arc::new(Reference {
            meta,
            prepared: examined.prepared,
            colorful,
        }));
        record.stale = None;
        record.reason = None;
        tracing::info!(camera = %id, ?source, "Picture health reference taken");
        self.save_state(id, record).await;
    }

    /// "This view is correct" without a fresh picture: the last one, when
    /// recent enough.
    async fn promote_latest(&mut self, view: &View, record: &mut CameraRecord) {
        let store = Arc::clone(&self.service.store);
        let id = view.camera.id.clone();
        let masks = view.camera.privacy_masks.clone();
        let hash = store::mask_hash(&view.camera);
        let loaded = tokio::time::timeout(
            self.timing.work_timeout,
            tokio::task::spawn_blocking(move || {
                let (jpeg, age) = store.load_latest(&id, &hash)?;
                if age > LATEST_MAX_AGE {
                    return None;
                }
                let image = decode_jpeg(&jpeg).ok()?;
                let prepared = Prepared::from_rgb(&image, &masks)?;
                Some(Examined {
                    width: image.width(),
                    height: image.height(),
                    jpeg: Arc::new(jpeg),
                    prepared,
                })
            }),
        )
        .await;
        match loaded {
            Ok(Ok(Some(examined))) => {
                self.adopt(view, record, examined, ReferenceSource::User)
                    .await;
            }
            _ => record.reason = Some(NO_PICTURE_TRY_AGAIN.into()),
        }
    }

    /// Raise the Tamper event of a confirmed finding, with the current
    /// picture as its picture; its id.
    async fn raise_event(
        &self,
        view: &View,
        finding: &nw_core::picture_health::Finding,
        jpeg: &Arc<Vec<u8>>,
    ) -> Option<i64> {
        let event = self.hub.start(
            NewEvent::new(
                Some(view.camera.id.clone()),
                EventKind::Tamper,
                EventSource::System,
            )
            .topic(format!("picture_health/{}", finding.kind.slug()))
            .detail(finding.detail.clone()),
        );
        let relative = crate::events::picture_name(event.id, event.start_ms);
        let path = self.events_root.join(&relative);
        let jpeg = Arc::clone(jpeg);
        let written = tokio::time::timeout(
            self.timing.work_timeout,
            tokio::task::spawn_blocking(move || store::write_atomic(&path, &jpeg)),
        )
        .await;
        if matches!(written, Ok(Ok(Ok(())))) {
            self.hub
                .update(event.id, |record| record.thumbnail = Some(relative));
        } else {
            tracing::debug!(camera = %view.camera.id, "Picture health: event picture not saved");
        }
        self.hub.end(event.id);
        Some(event.id)
    }

    async fn save_state(&self, id: &str, record: &CameraRecord) {
        let store = Arc::clone(&self.service.store);
        let id = id.to_owned();
        let state = record.tracker.state.clone();
        let saved = tokio::time::timeout(
            self.timing.work_timeout,
            tokio::task::spawn_blocking(move || store.save_state(&id, &state)),
        )
        .await;
        if !matches!(saved, Ok(Ok(Ok(())))) {
            tracing::debug!("Picture health: state not saved");
        }
    }

    async fn forget(&mut self, id: &str) {
        self.records.remove(id);
        self.motion.remove(id);
        self.scheduler.forget(id);
        self.service.unpublish(id);
        let store = Arc::clone(&self.service.store);
        let id = id.to_owned();
        let removed = tokio::time::timeout(
            self.timing.work_timeout,
            tokio::task::spawn_blocking(move || store.forget(&id)),
        )
        .await;
        if !matches!(removed, Ok(Ok(Ok(())))) {
            tracing::debug!("Picture health: removed camera's files not deleted");
        }
    }

    fn note_motion(&mut self, notice: &EventNotice) {
        let motion = matches!(notice.event.kind, EventKind::Motion | EventKind::Intrusion);
        if notice.phase != EventPhase::Start || !motion {
            return;
        }
        let Some(id) = notice.event.camera_id.as_ref() else {
            return;
        };
        let now = crate::events::now_ms();
        let starts = self.motion.entry(id.clone()).or_default();
        starts.push_back(now);
        while starts
            .front()
            .is_some_and(|at| now.saturating_sub(*at) > MOTION_WINDOW_MS)
            || starts.len() > MAX_MOTION
        {
            starts.pop_front();
        }
    }

    fn motion_count(&self, id: &str, now: i64) -> u32 {
        self.motion.get(id).map_or(0, |starts| {
            let recent = starts
                .iter()
                .filter(|at| now.saturating_sub(**at) <= MOTION_WINDOW_MS)
                .count();
            u32::try_from(recent).unwrap_or(u32::MAX)
        })
    }

    /// Tell clients what is known of the camera now.
    fn publish(&self, view: &View, settings: &PictureHealthSettings) {
        let id = view.camera.id.as_str();
        let Some(record) = self.records.get(id) else {
            return;
        };
        let enabled = settings.checks(id);
        let active = record.tracker.state.active.clone();
        let (status, reason) = if !enabled {
            (PictureStatus::Disabled, None)
        } else if active.is_some() {
            (PictureStatus::Warning, record.reason.clone())
        } else if record.reference.is_none() {
            let waiting = if settings.auto_reference {
                "A reference picture is taken once the camera has streamed cleanly for 10 minutes"
            } else {
                "Confirm the view to take a reference picture"
            };
            let reason = record
                .reason
                .clone()
                .or_else(|| record.stale.clone())
                .unwrap_or_else(|| waiting.to_owned());
            (PictureStatus::NoReference, Some(reason))
        } else if record.unavailable || !view.streaming {
            (PictureStatus::Unavailable, Some(WAITING_FOR_PICTURE.into()))
        } else {
            (PictureStatus::Ok, record.reason.clone())
        };
        let zones = active
            .as_ref()
            .is_some_and(|finding| finding.kind.moves_the_view())
            && view.zones_or_masks;
        let health = CameraPictureHealth {
            status,
            enabled,
            reason,
            findings: active.into_iter().collect(),
            hint: record.tracker.state.hint.clone(),
            last_checked_ms: record.last_checked_ms,
            reference_captured_ms: record.reference.as_ref().map(|r| r.meta.captured_ms),
            zones_may_not_line_up: zones,
        };
        self.service.publish(id, health);
    }
}

#[cfg(test)]
mod tests {
    use super::analyze::test_frames::*;
    use super::*;
    use crate::config::AppConfig;
    use nw_core::picture_health::FindingKind;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Fake {
        frames: Mutex<VecDeque<Result<Option<RgbImage>, String>>>,
        calls: AtomicUsize,
    }

    impl Fake {
        fn push(&self, frame: Result<Option<RgbImage>, String>) {
            lock(&self.frames).push_back(frame);
        }
    }

    impl FrameSource for Arc<Fake> {
        fn frame(&self, _camera: CameraConfig) -> BoxFuture<'_, Result<Option<RgbImage>, String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = lock(&self.frames).pop_front().unwrap_or(Ok(None));
            Box::pin(async move { next })
        }
    }

    struct Rig {
        worker: Worker<Arc<Fake>>,
        fake: Arc<Fake>,
        service: Arc<PictureHealth>,
        hub: Arc<EventHub>,
        root: PathBuf,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn camera(id: &str, zones: bool) -> CameraConfig {
        let mut camera = CameraConfig::new(id, "rtsp://127.0.0.1:9/live");
        camera.id = id.into();
        if zones {
            camera.motion.zones = vec![serde_json::from_value(serde_json::json!({
                "id": "z1", "kind": "include", "points": [[0.1, 0.1], [0.5, 0.1], [0.5, 0.5]]
            }))
            .unwrap()];
        }
        camera
    }

    async fn rig(name: &str, cameras: Vec<CameraConfig>) -> Rig {
        let (worker, fake, service, hub, root) = parts(name, cameras);
        Rig {
            worker,
            fake,
            service,
            hub,
            root,
        }
    }

    type Parts = (
        Worker<Arc<Fake>>,
        Arc<Fake>,
        Arc<PictureHealth>,
        Arc<EventHub>,
        PathBuf,
    );

    fn parts(name: &str, cameras: Vec<CameraConfig>) -> Parts {
        let root = store::tests::temp_root(name);
        let mut config = AppConfig::default();
        config.cameras = cameras;
        let mut state = AppState::with_database(
            config,
            root.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        );
        let service = Arc::new(PictureHealth::new(root.join("ph")));
        let on = PictureHealthSettings {
            enabled: true,
            ..PictureHealthSettings::default()
        };
        service.store.save_settings(&on).unwrap();
        *lock(&service.settings) = on;
        state.picture_health = Arc::clone(&service);
        let hub = Arc::clone(&state.events);
        let fake = Arc::new(Fake::default());
        let mut worker = Worker::new(
            Arc::new(RwLock::new(state)),
            Arc::clone(&hub),
            Arc::clone(&service),
            Arc::clone(&fake),
            root.join("events"),
            Timing {
                start_delay: Duration::ZERO,
                tick: Duration::from_millis(50),
                capture_timeout: Duration::from_secs(5),
                work_timeout: Duration::from_secs(10),
            },
        );
        worker.all_streaming = true;
        (worker, fake, service, hub, root)
    }

    fn status(rig: &Rig, id: &str) -> CameraPictureHealth {
        rig.service.status(&[id.to_owned()]).remove(id).unwrap()
    }

    async fn tamper_events(hub: &EventHub) -> Vec<nw_core::event::EventRecord> {
        let boot = hub.boot().to_owned();
        hub.wait(Some(&boot), Some(0), Duration::ZERO)
            .await
            .notices
            .into_iter()
            .filter(|n| n.phase == EventPhase::Start && n.event.kind == EventKind::Tamper)
            .map(|n| n.event)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn capture_errors_are_silent_and_change_nothing() {
        let mut rig = rig("errors", vec![camera("cam-1", false)]).await;
        rig.fake.push(Err("decoder missing".into()));
        rig.worker.check("cam-1", Why::Asked).await;
        let health = status(&rig, "cam-1");
        assert_eq!(health.status, PictureStatus::NoReference);
        assert_eq!(health.reason.as_deref(), Some(NO_PICTURE));
        assert!(health.findings.is_empty());
        rig.fake.push(Ok(None));
        rig.worker.check("cam-1", Why::Asked).await;
        assert_eq!(
            status(&rig, "cam-1").reason.as_deref(),
            Some(WAITING_FOR_PICTURE)
        );
        assert!(tamper_events(&rig.hub).await.is_empty());
        assert!(!rig
            .service
            .store()
            .camera_dir("cam-1")
            .join("latest.jpg")
            .exists());
        // A camera that is not configured is ignored.
        rig.worker.check("nope", Why::Asked).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_confirmed_finding_raises_one_tamper_event_with_its_picture() {
        let mut rig = rig("finding", vec![camera("cam-1", true)]).await;
        rig.fake.push(Ok(Some(scene(1))));
        rig.worker.check("cam-1", Why::SetReference).await;
        let health = status(&rig, "cam-1");
        assert_eq!(health.status, PictureStatus::Ok, "{health:?}");
        assert!(health.reference_captured_ms.is_some());
        let (before, after) = rig.service.pictures(&camera("cam-1", true)).await;
        assert!(before.unwrap().starts_with(&[0xff, 0xd8]));
        assert!(after.unwrap().starts_with(&[0xff, 0xd8]));
        // Covered: once is not enough, twice is.
        for _ in 0..3 {
            rig.fake.push(Ok(Some(fill([120, 118, 115]))));
        }
        rig.worker.check("cam-1", Why::Asked).await;
        assert_eq!(status(&rig, "cam-1").status, PictureStatus::Ok);
        assert!(tamper_events(&rig.hub).await.is_empty());
        rig.worker.check("cam-1", Why::Asked).await;
        let health = status(&rig, "cam-1");
        assert_eq!(health.status, PictureStatus::Warning);
        assert!(health.zones_may_not_line_up);
        let finding = health.findings.first().unwrap();
        assert_eq!(finding.kind, FindingKind::Covered);
        assert!(finding.detail.contains(tracker::ZONES_WARNING));
        let events = tamper_events(&rig.hub).await;
        assert_eq!(events.len(), 1);
        let boot = rig.hub.boot().to_owned();
        let event = rig.hub.wait(Some(&boot), Some(0), Duration::ZERO).await;
        let ended = event
            .notices
            .iter()
            .find(|n| n.phase == EventPhase::End)
            .unwrap();
        assert_eq!(ended.event.source, EventSource::System);
        assert_eq!(ended.event.topic.as_deref(), Some("picture_health/covered"));
        assert!(ended
            .event
            .detail
            .as_deref()
            .unwrap()
            .contains(tracker::ZONES_WARNING));
        let thumbnail = ended.event.thumbnail.clone().unwrap();
        assert!(rig.root.join("events").join(thumbnail).exists());
        assert_eq!(finding.event_id, Some(ended.event.id));
        // An alert rule for tamper fires for it.
        let rule: crate::alerts::config::AlertRule = serde_json::from_value(serde_json::json!({
            "id": "r", "name": "Tamper", "channels": ["desk"], "kinds": ["tamper"]
        }))
        .unwrap();
        assert!(rule.fires_for(&ended.event));
        // A third covered picture raises nothing more.
        rig.worker.check("cam-1", Why::Asked).await;
        assert_eq!(tamper_events(&rig.hub).await.len(), 1);
        // The state survives a restart: no second event for the same finding.
        let kept = rig.service.store().load_state("cam-1").unwrap();
        assert_eq!(kept.active.unwrap().kind, FindingKind::Covered);
        // "This view is correct" clears it.
        rig.fake.push(Ok(Some(scene(1))));
        rig.worker.check("cam-1", Why::SetReference).await;
        let health = status(&rig, "cam-1");
        assert_eq!(health.status, PictureStatus::Ok);
        assert!(health.findings.is_empty() && !health.zones_may_not_line_up);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_reference_without_a_picture_uses_the_recent_latest_or_says_so() {
        let mut rig = rig("promote", vec![camera("cam-1", false)]).await;
        rig.fake.push(Ok(None));
        rig.worker.check("cam-1", Why::SetReference).await;
        let health = status(&rig, "cam-1");
        assert_eq!(health.status, PictureStatus::NoReference);
        assert_eq!(health.reason.as_deref(), Some(NO_PICTURE_TRY_AGAIN));
        // A picture analysed a moment ago is taken.
        rig.fake.push(Ok(Some(scene(4))));
        rig.worker.check("cam-1", Why::Asked).await;
        rig.fake.push(Err("gone".into()));
        rig.worker.check("cam-1", Why::SetReference).await;
        assert!(status(&rig, "cam-1").reference_captured_ms.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_automatic_reference_waits_for_ten_minutes_of_clean_streaming() {
        let mut rig = rig("auto", vec![camera("cam-1", false)]).await;
        rig.worker.scheduled().await;
        assert_eq!(rig.fake.calls.load(Ordering::SeqCst), 1);
        assert!(status(&rig, "cam-1").reference_captured_ms.is_none());
        rig.worker.skew_ms = AUTO_REFERENCE_AFTER_MS + 2000;
        rig.fake.push(Ok(Some(fill([3, 3, 3]))));
        rig.worker.check("cam-1", Why::Scheduled).await;
        assert!(
            status(&rig, "cam-1").reference_captured_ms.is_none(),
            "a flat picture is no reference"
        );
        rig.fake.push(Ok(Some(scene(5))));
        rig.worker.check("cam-1", Why::Scheduled).await;
        let health = status(&rig, "cam-1");
        assert!(health.reference_captured_ms.is_some(), "{health:?}");
        assert_eq!(health.status, PictureStatus::Ok);
        // Without automatic references, none is taken.
        let mut manual = self::rig("no-auto", vec![camera("cam-1", false)]).await;
        manual
            .service
            .configure(|s| s.auto_reference = false)
            .await
            .unwrap();
        manual.worker.skew_ms = AUTO_REFERENCE_AFTER_MS + 2000;
        manual.worker.scheduler.sync(0, &[("cam-1".into(), true)]);
        manual.fake.push(Ok(Some(scene(5))));
        manual.worker.check("cam-1", Why::Scheduled).await;
        let health = status(&manual, "cam-1");
        assert!(health.reference_captured_ms.is_none());
        assert!(health.reason.unwrap().contains("Confirm the view"));
    }

    /// New masks: pictures that may show what is masked now go at once, and
    /// only the user confirms the new view.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn new_privacy_masks_remove_the_old_pictures_and_ask_for_the_view() {
        let mut rig = rig("masks", vec![camera("cam-1", false)]).await;
        rig.fake.push(Ok(Some(scene(4))));
        rig.worker.check("cam-1", Why::SetReference).await;
        assert!(status(&rig, "cam-1").reference_captured_ms.is_some());
        let dir = rig.service.store.camera_dir("cam-1");
        assert!(dir.join("latest.jpg").exists() && dir.join("reference.jpg").exists());
        // Turned off, the pictures still go.
        rig.service.configure(|s| s.enabled = false).await.unwrap();
        rig.worker.state.write().await.config.cameras[0].privacy_masks =
            vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        rig.worker.scheduled().await;
        assert!(!dir.join("latest.jpg").exists() && !dir.join("reference.jpg").exists());
        rig.service.configure(|s| s.enabled = true).await.unwrap();
        rig.worker.skew_ms = AUTO_REFERENCE_AFTER_MS + 2000;
        rig.fake.push(Ok(Some(scene(5))));
        rig.worker.check("cam-1", Why::Scheduled).await;
        let health = status(&rig, "cam-1");
        assert!(health.reference_captured_ms.is_none(), "{health:?}");
        assert_eq!(health.reason.as_deref(), Some(MASKS_CHANGED));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_disabled_camera_is_never_looked_at() {
        let mut rig = rig("disabled", vec![camera("cam-1", false)]).await;
        rig.service
            .configure(|s| s.set_camera("cam-1", false))
            .await
            .unwrap();
        rig.fake.push(Ok(Some(scene(1))));
        rig.worker.check("cam-1", Why::Asked).await;
        rig.worker.scheduled().await;
        assert_eq!(rig.fake.calls.load(Ordering::SeqCst), 0);
        let health = status(&rig, "cam-1");
        assert_eq!(health.status, PictureStatus::Disabled);
        assert!(!health.enabled);
        // The setting was saved in its own file.
        let saved = PictureHealth::new(rig.root.join("ph"));
        saved.ensure_loaded().await;
        assert!(!saved.settings().checks("cam-1"));
    }

    #[tokio::test]
    async fn check_now_is_coalesced_and_limited() {
        let service = PictureHealth::new(store::tests::temp_root("coalesce"));
        service.configure(|s| s.enabled = true).await.unwrap();
        assert_eq!(service.request(Request::CheckNow("a".into())), Queued::Yes);
        assert!(matches!(
            service.request(Request::CheckNow("a".into())),
            Queued::No(_)
        ));
        assert_eq!(
            service.status(&["a".into()])["a"].status,
            PictureStatus::Checking
        );
        service.done(&Request::CheckNow("a".into()));
        // Still within 30 seconds of the last.
        assert!(matches!(
            service.request(Request::CheckNow("a".into())),
            Queued::No(_)
        ));
        assert_eq!(
            service.request(Request::SetReference("a".into())),
            Queued::Yes
        );
        assert!(matches!(
            service.request(Request::SetReference("a".into())),
            Queued::No(_)
        ));
        assert_eq!(service.request(Request::CheckNow("b".into())), Queued::Yes);
        // A full queue refuses without blocking.
        for i in 0..QUEUE {
            service.request(Request::SetReference(format!("c{i}")));
        }
        assert!(matches!(
            service.request(Request::SetReference("last".into())),
            Queued::No(_)
        ));
        assert!(!service.is_pending("last"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_worker_handles_requests_and_stops_on_shutdown() {
        let (worker, fake, service, _hub, root) = parts("loop", vec![camera("cam-1", false)]);
        let inbox = service.take_inbox().unwrap();
        assert!(service.take_inbox().is_none());
        let (shutdown, rx) = broadcast::channel(1);
        fake.push(Ok(Some(scene(2))));
        let task = tokio::spawn(worker.run(inbox, rx));
        assert_eq!(
            service.request(Request::SetReference("cam-1".into())),
            Queued::Yes
        );
        let started = Instant::now();
        let captured = || service.status(&["cam-1".into()])["cam-1"].reference_captured_ms;
        while captured().is_none() {
            assert!(started.elapsed() < Duration::from_secs(10), "no reference");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        while service.is_pending("cam-1") {
            assert!(started.elapsed() < Duration::from_secs(10), "still pending");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            service.request(Request::Forget("cam-1".into())),
            Queued::Yes
        );
        let dir = service.store().camera_dir("cam-1");
        while dir.exists() {
            assert!(started.elapsed() < Duration::from_secs(10), "not forgotten");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        shutdown.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    /// The real capture path: a masked camera whose source cannot be masked
    /// gives no picture and nothing is written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unmaskable_masked_camera_writes_nothing() {
        let mut masked = CameraConfig::new("Cam", "/dev/video0");
        masked.id = "usb-1".into();
        masked.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        let rig = rig("unmaskable", vec![masked]).await;
        let mut worker = Worker::new(
            Arc::clone(&rig.worker.state),
            Arc::clone(&rig.hub),
            Arc::clone(&rig.service),
            Passive(Arc::new(crate::snapshot::SnapshotService::default())),
            rig.root.join("events"),
            Timing::default(),
        );
        worker.check("usb-1", Why::SetReference).await;
        assert_eq!(
            status(&rig, "usb-1").reason.as_deref(),
            Some(NO_PICTURE_TRY_AGAIN)
        );
        worker.check("usb-1", Why::Asked).await;
        assert_eq!(status(&rig, "usb-1").reason.as_deref(), Some(NO_PICTURE));
        let dir = rig.service.store().camera_dir("usb-1");
        assert!(!dir.join("latest.jpg").exists());
        assert!(!dir.join("reference.jpg").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn motion_is_counted_over_the_last_hour() {
        let mut rig = rig("motion", vec![camera("cam-1", false)]).await;
        for kind in [EventKind::Motion, EventKind::Intrusion, EventKind::Tamper] {
            let event = rig.hub.start(NewEvent::new(
                Some("cam-1".into()),
                kind,
                EventSource::Onvif,
            ));
            rig.worker.note_motion(&EventNotice {
                seq: 1,
                phase: EventPhase::Start,
                event,
            });
        }
        let now = crate::events::now_ms();
        assert_eq!(rig.worker.motion_count("cam-1", now), 2);
        assert_eq!(
            rig.worker.motion_count("cam-1", now + 2 * MOTION_WINDOW_MS),
            0
        );
        assert_eq!(rig.worker.motion_count("cam-2", now), 0);
    }

    #[test]
    fn shapes_within_three_percent_match() {
        assert!(!shape_differs((320, 180), (320, 180)));
        assert!(!shape_differs((320, 180), (318, 180)));
        assert!(shape_differs((320, 180), (240, 180)));
        assert!(!shape_differs((0, 0), (0, 0)));
    }
}
