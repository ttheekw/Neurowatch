//! Shared camera streams: one camera connection per stream, however many
//! parts of the app use it (`docs/plans/2026-10-17-shared-camera-streams.md`).
//!
//! A [`StreamHubs`] registry keeps one hub per resolved source (camera, URL,
//! credentials, transport). A hub receives the camera's compressed video
//! (and sound) on one connection ([`source`]) and hands each unit, by
//! reference, to every [`Subscription`]. Each subscriber has its own bounded
//! queue and overflow rule ([`SubscriberPolicy`]), so one that falls behind
//! loses only its own units. A hub opens its connection with the first
//! subscriber, reconnects on its own with backoff while anyone subscribes,
//! and closes when the last subscriber left and its linger passed.
//!
//! Nothing here decodes: decoding stays with desktop viewing, opt-in
//! analysis and, only for a browser session that asked and an H.265 stream,
//! [`transcode`] (see the performance rules in `CLAUDE.md`). The one
//! exception is a camera with privacy masks: its connection decodes, masks
//! and encodes again ([`privacy`]), so nothing unmasked ever leaves it. A USB
//! camera's connection encodes its raw pictures ([`local`]).
//!
//! Subscribers so far: the recorder (`pipeline::ingest`), and through
//! [`crate::app_state::AppState::subscribe_stream`] extensions (the cloud's
//! browser live view). [`annexb`] turns video units into what WebRTC sends,
//! [`sound`] decodes sound units for listening.

pub mod always;
pub mod annexb;
pub mod core;
pub(crate) mod decoded;
pub mod diagnostics;
pub mod feed;
pub mod frames;
pub mod health;
pub mod local;
pub mod privacy;
pub mod queue;
mod rates;
pub mod sound;
mod source;
#[cfg(test)]
pub(crate) mod testing;
pub mod transcode;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use nw_core::camera::{CameraConfig, Transport};

use crate::pipeline::reachability::Reachability;
pub use queue::{Delivery, Media, Overflow, SubscriberPolicy, Unit};

/// Whether camera media goes through shared connections. On unless
/// `NW_STREAM_HUB=0`: every user then opens a connection of its own, as
/// before (kept as a fallback while the shared one is qualified).
pub fn enabled() -> bool {
    std::env::var("NW_STREAM_HUB").map_or(true, |value| value.trim() != "0")
}

/// Whether `camera`'s media goes through its shared connection: always for
/// a camera with privacy masks, which only that connection blacks out
/// ([`privacy`]), and for a USB camera, whose raw pictures only that
/// connection encodes ([`local`]), whatever `NW_STREAM_HUB` says; else
/// [`enabled`].
pub fn enabled_for(camera: &CameraConfig) -> bool {
    camera.is_masked() || local::is_device(camera) || enabled()
}

/// Whether `camera`'s source can be shared (it has compressed video).
pub fn shareable(camera: &CameraConfig) -> bool {
    source::description(camera).is_some()
}

/// One compressed unit from a camera: a video access unit or an audio frame,
/// as parsed (never decoded). Cloning is a reference-count increment.
#[derive(Clone)]
pub struct SharedUnit {
    pub media: Media,
    pub buffer: gstreamer::Buffer,
    pub caps: gstreamer::Caps,
    /// When it reached the hub, µs since the Unix epoch.
    pub arrived_us: i64,
    /// Assigned by the hub, shared unchanged by every consumer.
    pub frame: Option<frames::Identity>,
}

/// The time of a unit's picture, µs since the Unix epoch: the hub's picture
/// identity (the clock the plugins' drawings and event starts use), else when
/// the unit arrived.
pub fn unit_time_us(unit: &SharedUnit) -> i64 {
    unit.frame.map_or(unit.arrived_us, |frame| frame.time_us)
}

/// A video keyframe whose picture is at or after `min_us`.
pub fn keyframe_since(unit: &SharedUnit, min_us: i64) -> bool {
    unit.keyframe() && unit_time_us(unit) >= min_us
}

/// See [`StreamHubs::pictures_to`]: a keyframe and the pictures after it, the
/// last one the picture asked for.
#[derive(Debug, Clone)]
pub struct PicturesTo {
    pub caps: gstreamer::Caps,
    pub buffers: Vec<gstreamer::Buffer>,
    /// The last picture's time.
    pub time_us: i64,
}

/// The pictures since the latest keyframe, as they are read, at most as many
/// as a hub caches.
#[derive(Default)]
struct PictureRun {
    caps: Option<gstreamer::Caps>,
    buffers: Vec<gstreamer::Buffer>,
    bytes: usize,
}

impl PictureRun {
    /// Add `unit`; the run, once it has reached a picture at or after `at_us`.
    fn push(&mut self, unit: SharedUnit, after_gap: bool, at_us: i64) -> Option<PicturesTo> {
        if unit.media != Media::Video {
            return None;
        }
        let keyframe = unit.keyframe();
        let too_long = self.buffers.len() >= core::GOP_CACHE_UNITS
            || self.bytes + unit.bytes() > core::GOP_CACHE_BYTES;
        if keyframe || after_gap || too_long {
            *self = Self::default();
        }
        if keyframe {
            self.caps = Some(unit.caps.clone());
        }
        // Without its keyframe a picture cannot be decoded.
        let caps = self.caps.as_ref()?;
        let time_us = unit_time_us(&unit);
        self.bytes += unit.bytes();
        self.buffers.push(unit.buffer);
        (time_us >= at_us).then(|| PicturesTo {
            caps: caps.clone(),
            buffers: std::mem::take(&mut self.buffers),
            time_us,
        })
    }
}

impl Unit for SharedUnit {
    fn media(&self) -> Media {
        self.media
    }
    fn keyframe(&self) -> bool {
        self.media == Media::Video
            && !self
                .buffer
                .flags()
                .contains(gstreamer::BufferFlags::DELTA_UNIT)
    }
    fn bytes(&self) -> usize {
        self.buffer.size()
    }
    fn time_ns(&self) -> Option<u64> {
        self.buffer
            .pts()
            .or_else(|| self.buffer.dts())
            .map(gstreamer::ClockTime::nseconds)
    }
    fn video_codec(&self) -> Option<&'static str> {
        match self.caps.structure(0)?.name().as_str() {
            "video/x-h264" => Some("h264"),
            "video/x-h265" => Some("h265"),
            _ => None,
        }
    }
    fn video_size(&self) -> Option<(u32, u32)> {
        let structure = self.caps.structure(0)?;
        let width = structure.get::<i32>("width").ok()?;
        let height = structure.get::<i32>("height").ok()?;
        (width > 0 && height > 0).then_some((width as u32, height as u32))
    }
    fn decode_time_ns(&self) -> Option<u64> {
        self.buffer
            .dts()
            .or_else(|| self.buffer.pts())
            .map(gstreamer::ClockTime::nseconds)
    }
    fn video_profile(&self) -> Option<&'static str> {
        let profile = self.caps.structure(0)?.get::<&str>("profile").ok()?;
        Some(health::profile_name(profile))
    }
}

/// What a camera stream looks like, as last seen: its picture size and
/// measured rates. Kept after the stream closes, so a stream opened now and
/// then (a sub stream shown on a wall) is still known.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VideoFormat {
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Pictures a second, measured from what arrived.
    pub fps: Option<f64>,
    /// Compressed video bits a second, measured: the last minute's average
    /// once 10 s were measured (`Rates::average_video_bps`), else the last second.
    pub video_bps: Option<u64>,
}

/// Where a hub's connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    Streaming,
    /// The connection failed; waiting out a backoff before the next attempt.
    Retrying,
    Closed,
}

/// A hub's connection state, as its subscribers see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubState {
    pub phase: Phase,
    /// Consecutive failed attempts (reset by an attempt that delivered video).
    pub failures: u32,
    /// Why the last attempt failed.
    pub reason: Option<String>,
    /// Whether that attempt had delivered video before failing.
    pub delivered: bool,
    /// Increases with every change, so a subscriber can tell one apart.
    pub generation: u64,
}

/// What identifies a camera connection. Not `Debug`: it holds credentials.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SourceKey {
    camera_id: String,
    url: String,
    username: Option<String>,
    password_b64: Option<String>,
    tcp: bool,
    /// The camera's privacy masks ([`privacy::mask_key`]): a connection
    /// masks what it was opened with, so other masks need another one.
    masks: String,
}

impl SourceKey {
    fn of(camera: &CameraConfig) -> Self {
        Self {
            camera_id: camera.id.clone(),
            url: camera.url.clone(),
            username: camera.username.clone(),
            password_b64: camera.password_b64.clone(),
            tcp: matches!(camera.transport, Transport::Tcp),
            masks: privacy::mask_key(camera),
        }
    }
}

type HubMap = Mutex<HashMap<SourceKey, Arc<Hub>>>;

/// One camera connection and its subscribers.
pub struct Hub {
    key: SourceKey,
    camera: CameraConfig,
    registry: Weak<HubMap>,
    core: Mutex<core::HubCore<SharedUnit>>,
    decoded: Arc<decoded::Channel>,
    frames: Mutex<frames::History>,
    state: Mutex<HubState>,
    /// The camera's audio track label once described (`Some(None)`: none).
    audio_label: Mutex<Option<Option<String>>>,
    /// Since when nobody subscribes, and how long to stay open then.
    idle: Mutex<Option<(Instant, Duration)>>,
    closed: AtomicBool,
    /// The registry is shutting down: close at once.
    shutdown: Arc<AtomicBool>,
    reachability: Option<Arc<Reachability>>,
    /// Longest the camera may send video without a keyframe.
    keyframe_timeout: Duration,
    /// A reconnect asked for from outside, with its reason.
    reconnect: Mutex<Option<String>>,
    /// When the hub's thread last passed its loop
    /// (`recording::progress::now_ms`).
    beat_ms: AtomicU64,
    hung_after: Duration,
    /// Encoders a masked camera's connection gave up ([`privacy`]).
    failed_encoders: Mutex<Vec<&'static str>>,
    /// Tests: the encoder and parser for masked cameras, instead of a
    /// hardware encoder ([`StreamHubs::with_mask_encoder`]).
    #[cfg(test)]
    mask_encoder: Option<String>,
    /// Tests: what stands in for a USB camera's device
    /// ([`StreamHubs::with_capture_source`]).
    #[cfg(test)]
    capture_source: Option<String>,
}

/// A hub whose thread did not pass its loop for this long is stuck (its
/// longest steps, connecting and stopping a pipeline, are bounded far below).
const HUB_HUNG_AFTER: Duration = Duration::from_secs(60);

/// Test switch: every hub's thread stops where it is, as a hung one does.
#[cfg(test)]
pub(crate) static FREEZE_HUB_THREADS: AtomicBool = AtomicBool::new(false);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Hub {
    pub fn camera_id(&self) -> &str {
        &self.key.camera_id
    }

    pub fn state(&self) -> HubState {
        lock(&self.state).clone()
    }

    fn set_state(&self, phase: Phase, failures: u32, reason: Option<String>, delivered: bool) {
        let mut state = lock(&self.state);
        let generation = state.generation + 1;
        *state = HubState {
            phase,
            failures,
            reason,
            delivered,
            generation,
        };
    }

    fn publish(&self, mut unit: SharedUnit) {
        if unit.media == Media::Video {
            unit.frame = Some(lock(&self.frames).record(
                unit.buffer.pts().map(gstreamer::ClockTime::nseconds),
                unit.buffer.dts().map(gstreamer::ClockTime::nseconds),
                unit.arrived_us,
            ));
        }
        lock(&self.core).publish(unit);
    }

    /// The hub's thread is running.
    fn beat(&self) {
        self.beat_ms
            .store(crate::recording::progress::now_ms(), Ordering::Relaxed);
    }

    /// Whether the hub's thread stopped running without closing the hub (it
    /// hangs, or it died): nobody would ever get a unit from it again.
    fn hung(&self) -> bool {
        let last = self.beat_ms.load(Ordering::Relaxed);
        crate::recording::progress::now_ms().saturating_sub(last)
            >= self.hung_after.as_millis() as u64
    }

    /// The reconnect asked for since the last call, if any.
    fn take_reconnect(&self) -> Option<String> {
        lock(&self.reconnect).take()
    }

    fn leave(&self, id: u64) {
        let mut core = lock(&self.core);
        if let Some(policy) = core.unsubscribe(id) {
            if core.subscriber_count() == 0 {
                *lock(&self.idle) = Some((Instant::now(), policy.linger));
            }
        }
    }

    /// Close if nobody subscribes and the linger passed (or the registry
    /// shuts down). Decided under the registry lock, so a subscriber that
    /// arrives at the same moment gets a new hub instead of a closed one.
    fn try_close(self: &Arc<Self>) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return true;
        }
        let Some(registry) = self.registry.upgrade() else {
            self.close_now();
            return true;
        };
        let mut hubs = lock(&registry);
        if !self.shutdown.load(Ordering::SeqCst) {
            if lock(&self.core).subscriber_count() > 0 {
                return false;
            }
            if let Some((since, linger)) = *lock(&self.idle) {
                if since.elapsed() < linger {
                    return false;
                }
            }
        }
        if hubs
            .get(&self.key)
            .is_some_and(|hub| Arc::ptr_eq(hub, self))
        {
            hubs.remove(&self.key);
        }
        drop(hubs);
        self.close_now();
        true
    }

    fn close_now(&self) {
        self.close_with(None);
    }

    /// Close now, saying why to its subscribers (`reason` in its state).
    fn close_with(&self, reason: Option<String>) {
        self.closed.store(true, Ordering::SeqCst);
        lock(&self.core).close();
        let failures = lock(&self.state).failures;
        self.set_state(Phase::Closed, failures, reason, false);
    }

    /// A USB camera whose every encoder failed ([`local`]): leave the
    /// registry and close with `reason`. A later subscriber gets a new hub,
    /// which closes the same way.
    fn give_up(self: &Arc<Self>, reason: String) {
        if let Some(registry) = self.registry.upgrade() {
            let mut hubs = lock(&registry);
            if hubs
                .get(&self.key)
                .is_some_and(|hub| Arc::ptr_eq(hub, self))
            {
                hubs.remove(&self.key);
            }
        }
        self.close_with(Some(reason));
    }
}

/// A subscriber's handle; dropping it unsubscribes.
pub struct Subscription {
    hub: Arc<Hub>,
    id: u64,
    queue: Arc<queue::SubscriberQueue<SharedUnit>>,
}

impl Subscription {
    pub fn frame(&self, seq: u64) -> Option<frames::Identity> {
        lock(&self.hub.frames).get(seq)
    }

    /// The next unit or discontinuity, waiting up to `timeout`; `None` when
    /// nothing came (or the hub closed: see [`Subscription::state`]).
    pub fn recv(&self, timeout: Duration) -> Option<Delivery<SharedUnit>> {
        self.queue.pop(timeout)
    }

    /// Follow with `policy`'s limits from now on.
    pub(crate) fn follow(&self, policy: SubscriberPolicy) {
        self.queue.follow(policy);
    }

    /// See [`queue::SubscriberQueue::started_with`].
    pub(crate) fn started_with(&self) -> Option<(u64, u64)> {
        self.queue.started_with()
    }

    pub fn state(&self) -> HubState {
        self.hub.state()
    }

    pub(crate) fn decoded(&self) -> Arc<decoded::Channel> {
        Arc::clone(&self.hub.decoded)
    }

    /// The camera's audio track label, once its stream was described.
    pub fn audio_label(&self) -> Option<Option<String>> {
        lock(&self.hub.audio_label).clone()
    }

    /// Units this subscriber lost by falling behind.
    pub fn dropped(&self) -> u64 {
        self.queue.dropped()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.leave(self.id);
    }
}

/// Every open camera connection, one per resolved source.
#[derive(Clone, Default)]
pub struct StreamHubs {
    hubs: Arc<HubMap>,
    shutdown: Arc<AtomicBool>,
    /// The last format seen of each source (see [`StreamHubs::video_format`]).
    formats: Arc<Mutex<HashMap<SourceKey, VideoFormat>>>,
    /// H.265 streams transcoded for browsers (see [`transcode`]).
    transcodes: Arc<transcode::Registry>,
    /// Instead of [`source::KEYFRAME_TIMEOUT`] (tests).
    keyframe_timeout: Option<Duration>,
    /// Instead of [`HUB_HUNG_AFTER`] (tests).
    hung_after: Option<Duration>,
    /// Each camera's privacy masks as configured now, by camera id, once
    /// set ([`StreamHubs::set_privacy_masks`]). Every subscription uses
    /// these, whatever copy of the camera's settings its subscriber holds.
    masks: Arc<Mutex<HashMap<String, Vec<nw_core::privacy::PrivacyMask>>>>,
    /// USB cameras being recorded, by camera id
    /// ([`StreamHubs::set_capture_recorded`]): only these are encoded on
    /// their shared connection.
    recorded_captures: Arc<Mutex<HashSet<String>>>,
    /// Instead of a hardware encoder for masked cameras (tests).
    #[cfg(test)]
    mask_encoder: Option<String>,
    /// Instead of a USB camera's device (tests).
    #[cfg(test)]
    capture_source: Option<String>,
}

impl StreamHubs {
    /// Make `masks` camera `camera_id`'s privacy masks from now on: every
    /// subscription to the camera gets them, and its connections opened
    /// with other masks are closed at once (their subscribers see the
    /// connection end), so a session opened before the change, holding the
    /// camera's old settings, never goes on reading unmasked video.
    pub fn set_privacy_masks(&self, camera_id: &str, masks: &[nw_core::privacy::PrivacyMask]) {
        let mut current = CameraConfig::new("", "");
        current.privacy_masks = masks.to_vec();
        let wanted = privacy::mask_key(&current);
        let stale: Vec<Arc<Hub>> = {
            // Under the registry lock, which `subscribe` reads the masks
            // under: a subscription either comes first and is closed here,
            // or opens its connection with the new masks.
            let mut hubs = lock(&self.hubs);
            {
                let mut known = lock(&self.masks);
                if known.get(camera_id).map(Vec::as_slice) == Some(masks) {
                    return;
                }
                known.insert(camera_id.to_owned(), masks.to_vec());
            }
            let keys: Vec<SourceKey> = hubs
                .keys()
                .filter(|key| key.camera_id == camera_id && key.masks != wanted)
                .cloned()
                .collect();
            keys.iter().filter_map(|key| hubs.remove(key)).collect()
        };
        for hub in stale {
            tracing::info!(cam_id = %camera_id, "Camera connection closed: its privacy masks changed");
            hub.close_now();
        }
    }

    /// `camera` with its privacy masks as configured now (see
    /// [`StreamHubs::set_privacy_masks`]); as it is for a camera never set.
    fn current(&self, camera: &CameraConfig) -> CameraConfig {
        let mut current = camera.clone();
        if let Some(masks) = lock(&self.masks).get(&camera.id) {
            current.privacy_masks.clone_from(masks);
        }
        current
    }

    /// A stream of `camera` already connected and streaming, if any: its own
    /// URL first, else another (its sub stream). Asking opens nothing.
    pub fn streaming_source(&self, camera: &CameraConfig) -> Option<CameraConfig> {
        let masks = privacy::mask_key(&self.current(camera));
        let hubs = lock(&self.hubs);
        let mut open: Vec<&Arc<Hub>> = hubs
            .iter()
            .filter(|(key, hub)| {
                !hub.closed.load(Ordering::SeqCst)
                    && key.camera_id == camera.id
                    && key.username == camera.username
                    && key.password_b64 == camera.password_b64
                    && key.masks == masks
                    && hub.state().phase == Phase::Streaming
            })
            .map(|(_, hub)| hub)
            .collect();
        open.sort_by_key(|hub| hub.camera.url != camera.url);
        open.first().map(|hub| hub.camera.clone())
    }

    /// A keyframe from a stream of `camera` that is already streaming (its
    /// GOP cache gives one at once), or `None`: never opens a connection.
    /// Blocking, at most `timeout`.
    pub fn open_keyframe(
        &self,
        camera: &CameraConfig,
        timeout: Duration,
    ) -> Option<(gstreamer::Caps, gstreamer::Buffer)> {
        let source = self.streaming_source(camera)?;
        let subscription = self
            .subscribe(&source, SubscriberPolicy::snapshot(), None)
            .ok()?;
        let deadline = Instant::now() + timeout;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match subscription.recv(left) {
                Some(Delivery::Unit { unit, .. }) if unit.keyframe() => {
                    return Some((unit.caps, unit.buffer));
                }
                Some(_) => {}
                None => return None,
            }
        }
        None
    }

    /// What decodes to the first picture at or after `at_us` (µs since the
    /// Unix epoch, the clock of [`frames::Identity::time_us`]) of a stream of
    /// `camera` that is already streaming: the pictures from the keyframe
    /// before it on. A camera may send a keyframe only every ten seconds or
    /// more: the hub's cached GOP has the ones since the last. When that
    /// began after `at_us`, its keyframe is the picture. Waits at most
    /// `timeout`. Never opens a connection. Blocking.
    pub fn pictures_to(
        &self,
        camera: &CameraConfig,
        at_us: i64,
        timeout: Duration,
    ) -> Option<PicturesTo> {
        let source = self.streaming_source(camera)?;
        let subscription = self
            .subscribe(&source, SubscriberPolicy::event_picture(), None)
            .ok()?;
        let deadline = Instant::now() + timeout;
        let mut run = PictureRun::default();
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match subscription.recv(left)? {
                Delivery::Unit { unit, after_gap } => {
                    if let Some(found) = run.push(unit, after_gap, at_us) {
                        return Some(found);
                    }
                }
                Delivery::Discontinuity { .. } => run = PictureRun::default(),
            }
        }
        None
    }

    /// The first keyframe of a stream of `camera` that is already streaming
    /// whose picture time is at or after `min_us` (µs since the Unix epoch,
    /// the clock of [`frames::Identity::time_us`]), with that time. Waits at
    /// most `timeout` (keyframes come every second or two); the cached,
    /// older group of pictures is skipped. Never opens a connection.
    /// Blocking.
    pub fn keyframe_since(
        &self,
        camera: &CameraConfig,
        min_us: i64,
        timeout: Duration,
    ) -> Option<(gstreamer::Caps, gstreamer::Buffer, i64)> {
        let source = self.streaming_source(camera)?;
        let subscription = self
            .subscribe(&source, SubscriberPolicy::snapshot(), None)
            .ok()?;
        let deadline = Instant::now() + timeout;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match subscription.recv(left) {
                Some(Delivery::Unit { unit, .. }) if keyframe_since(&unit, min_us) => {
                    let time = unit_time_us(&unit);
                    return Some((unit.caps, unit.buffer, time));
                }
                Some(_) => {}
                None => return None,
            }
        }
        None
    }

    /// Whether the camera's connection is open and holds pictures a new
    /// subscriber can start from.
    pub(crate) fn has_pictures(&self, camera: &CameraConfig) -> bool {
        let hub = {
            let hubs = lock(&self.hubs);
            hubs.get(&SourceKey::of(&self.current(camera))).cloned()
        };
        hub.is_some_and(|hub| !hub.closed.load(Ordering::SeqCst) && lock(&hub.core).cached().0 > 0)
    }

    /// Existing channels only: asking never opens or decodes another stream.
    pub(crate) fn decoded_candidates(&self, camera: &CameraConfig) -> Vec<Arc<decoded::Channel>> {
        let masks = privacy::mask_key(&self.current(camera));
        lock(&self.hubs)
            .iter()
            .filter(|(key, hub)| {
                !hub.closed.load(Ordering::SeqCst)
                    && key.camera_id == camera.id
                    && key.username == camera.username
                    && key.password_b64 == camera.password_b64
                    && key.masks == masks
                    && (key.url == camera.url
                        || camera.sub_url.as_deref() == Some(key.url.as_str()))
            })
            .map(|(_, hub)| Arc::clone(&hub.decoded))
            .collect()
    }
    /// Subscribe to `camera`'s stream (its `url`), opening the connection if
    /// none is open. `reachability` lets a hub waiting out a backoff retry at
    /// once when the camera answered elsewhere (its first subscriber's is used).
    pub fn subscribe(
        &self,
        camera: &CameraConfig,
        policy: SubscriberPolicy,
        reachability: Option<Arc<Reachability>>,
    ) -> Result<Subscription, String> {
        let mut hubs = lock(&self.hubs);
        // The masks are read under the registry lock (see
        // `set_privacy_masks`).
        let current = self.current(camera);
        let camera = &current;
        let key = SourceKey::of(camera);
        if self.shutdown.load(Ordering::SeqCst) {
            return Err("shutting down".into());
        }
        let existing = hubs.get(&key).cloned();
        if let Some(stuck) = existing
            .as_ref()
            .filter(|hub| !hub.closed.load(Ordering::SeqCst) && hub.hung())
        {
            // Its subscribers waited for ever, each looking healthy, and a
            // new one was handed the same dead connection.
            tracing::error!(cam_id = %camera.id, "A camera connection stopped running; opening a new one");
            hubs.remove(&key);
            stuck.close_now();
        }
        let hub = match existing {
            Some(hub) if !hub.closed.load(Ordering::SeqCst) => hub,
            _ => {
                let hub = Arc::new(Hub {
                    key: key.clone(),
                    camera: camera.clone(),
                    registry: Arc::downgrade(&self.hubs),
                    core: Mutex::default(),
                    decoded: Arc::default(),
                    frames: Mutex::default(),
                    state: Mutex::new(HubState {
                        phase: Phase::Connecting,
                        failures: 0,
                        reason: None,
                        delivered: false,
                        generation: 0,
                    }),
                    audio_label: Mutex::new(None),
                    idle: Mutex::new(None),
                    closed: AtomicBool::new(false),
                    shutdown: Arc::clone(&self.shutdown),
                    reachability,
                    keyframe_timeout: self.keyframe_timeout.unwrap_or(source::KEYFRAME_TIMEOUT),
                    reconnect: Mutex::new(None),
                    beat_ms: AtomicU64::new(crate::recording::progress::now_ms()),
                    hung_after: self.hung_after.unwrap_or(HUB_HUNG_AFTER),
                    failed_encoders: Mutex::default(),
                    #[cfg(test)]
                    mask_encoder: self.mask_encoder.clone(),
                    #[cfg(test)]
                    capture_source: self.capture_source.clone(),
                });
                let runner = Arc::clone(&hub);
                std::thread::Builder::new()
                    .name(format!("hub-{}", camera.id))
                    .spawn(move || source::run(runner))
                    .map_err(|error| format!("could not start the camera connection: {error}"))?;
                hubs.insert(key, Arc::clone(&hub));
                tracing::debug!(cam_id = %camera.id, "Camera connection opened for its first subscriber");
                hub
            }
        };
        let (id, queue) = lock(&hub.core).subscribe(policy);
        *lock(&hub.idle) = None;
        drop(hubs);
        Ok(Subscription { hub, id, queue })
    }

    /// Drop and open again `camera`'s connection (its `url`), if one is
    /// open: every subscriber sees a discontinuity and then the new stream,
    /// with a new parser. For a connection that delivers video nothing can
    /// use; `false` when none is open.
    pub fn reconnect(&self, camera: &CameraConfig, reason: &str) -> bool {
        let key = SourceKey::of(&self.current(camera));
        let hubs = lock(&self.hubs);
        match hubs.get(&key) {
            Some(hub) if !hub.closed.load(Ordering::SeqCst) => {
                *lock(&hub.reconnect) = Some(reason.to_owned());
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_hung_after(mut self, limit: Duration) -> Self {
        self.hung_after = Some(limit);
        self
    }

    /// Encode masked cameras and USB cameras with `chain` (an encoder named
    /// `hub_mask_enc`, then its parser) instead of a hardware encoder: this
    /// test computer may have none (tests only; the product never uses a
    /// CPU encoder).
    #[cfg(test)]
    pub(crate) fn with_mask_encoder(mut self, chain: &str) -> Self {
        self.mask_encoder = Some(chain.to_owned());
        self
    }

    /// Read USB cameras from `source` (elements giving raw pictures, e.g.
    /// `videotestsrc`) instead of their device, which this test computer
    /// does not have (tests only).
    #[cfg(test)]
    pub(crate) fn with_capture_source(mut self, source: &str) -> Self {
        self.capture_source = Some(source.to_owned());
        self
    }

    /// Whether `camera` is a USB camera its shared connection could encode
    /// ([`local::encodes`]), recorded or not.
    pub fn capture_encodable(&self, camera: &CameraConfig) -> bool {
        #[cfg(test)]
        if self.mask_encoder.is_some() {
            return local::encodes_with(camera, || true);
        }
        local::encodes(camera)
    }

    /// Whether `camera` is a USB camera that is being recorded and its
    /// shared connection encodes ([`Self::capture_encodable`]); then
    /// everything on this computer reads it there. A USB camera that is not
    /// recorded is read from its device, as before.
    pub fn encodes_capture(&self, camera: &CameraConfig) -> bool {
        lock(&self.recorded_captures).contains(&camera.id) && self.capture_encodable(camera)
    }

    /// Note whether USB camera `camera_id` is being recorded (given a recording
    /// folder); whether that changed. When it stops being recorded, its open
    /// connections close at once, so its device is free for the desktop
    /// view's own pipeline without waiting for a linger.
    pub fn set_capture_recorded(&self, camera_id: &str, recorded: bool) -> bool {
        let changed = {
            let mut recorded_captures = lock(&self.recorded_captures);
            if recorded {
                recorded_captures.insert(camera_id.to_owned())
            } else {
                recorded_captures.remove(camera_id)
            }
        };
        if changed && !recorded {
            let open: Vec<Arc<Hub>> = {
                let mut hubs = lock(&self.hubs);
                let keys: Vec<SourceKey> = hubs
                    .iter()
                    .filter(|(key, hub)| {
                        key.camera_id == camera_id && local::is_device(&hub.camera)
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                keys.iter().filter_map(|key| hubs.remove(key)).collect()
            };
            for hub in open {
                tracing::info!(cam_id = %camera_id, "USB camera connection closed: it is no longer recorded");
                hub.close_now();
            }
        }
        changed
    }

    /// A shorter keyframe limit than a camera gets (tests).
    #[cfg(test)]
    pub(crate) fn with_keyframe_timeout(mut self, limit: Duration) -> Self {
        self.keyframe_timeout = Some(limit);
        self
    }

    /// Open camera connections.
    pub fn open_count(&self) -> usize {
        lock(&self.hubs).len()
    }

    /// Open connections and their subscribers, per camera.
    pub fn summary(&self) -> Vec<(String, usize)> {
        lock(&self.hubs)
            .values()
            .map(|hub| {
                (
                    hub.camera_id().to_owned(),
                    lock(&hub.core).subscriber_count(),
                )
            })
            .collect()
    }

    /// Close every connection now (backend shutdown).
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.transcodes.shutdown();
        let hubs: Vec<_> = lock(&self.hubs).drain().map(|(_, hub)| hub).collect();
        for hub in hubs {
            hub.close_now();
        }
    }
}
