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
//! [`transcode`] (see the performance rules in `CLAUDE.md`).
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
pub mod queue;
mod rates;
pub mod sound;
mod source;
#[cfg(test)]
pub(crate) mod testing;
pub mod transcode;

use std::collections::HashMap;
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
}

impl SourceKey {
    fn of(camera: &CameraConfig) -> Self {
        Self {
            camera_id: camera.id.clone(),
            url: camera.url.clone(),
            username: camera.username.clone(),
            password_b64: camera.password_b64.clone(),
            tcp: matches!(camera.transport, Transport::Tcp),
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
        self.closed.store(true, Ordering::SeqCst);
        lock(&self.core).close();
        let failures = lock(&self.state).failures;
        self.set_state(Phase::Closed, failures, None, false);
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
}

impl StreamHubs {
    /// A stream of `camera` already connected and streaming, if any: its own
    /// URL first, else another (its sub stream). Asking opens nothing.
    pub fn streaming_source(&self, camera: &CameraConfig) -> Option<CameraConfig> {
        let hubs = lock(&self.hubs);
        let mut open: Vec<&Arc<Hub>> = hubs
            .iter()
            .filter(|(key, hub)| {
                !hub.closed.load(Ordering::SeqCst)
                    && key.camera_id == camera.id
                    && key.username == camera.username
                    && key.password_b64 == camera.password_b64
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

    /// Existing channels only: asking never opens or decodes another stream.
    pub(crate) fn decoded_candidates(&self, camera: &CameraConfig) -> Vec<Arc<decoded::Channel>> {
        lock(&self.hubs)
            .iter()
            .filter(|(key, hub)| {
                !hub.closed.load(Ordering::SeqCst)
                    && key.camera_id == camera.id
                    && key.username == camera.username
                    && key.password_b64 == camera.password_b64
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
        let key = SourceKey::of(camera);
        let mut hubs = lock(&self.hubs);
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
        let hubs = lock(&self.hubs);
        match hubs.get(&SourceKey::of(camera)) {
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
