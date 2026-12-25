//! One camera's picture on a composite view.
//!
//! A tile first looks for pictures NeuroWatch already decodes for this
//! camera (a desktop wall's or an always-on decoder's, shared through
//! [`decoded::Channel`]): taking one is a reference, scaled down at once
//! and let go, so the decoder never waits for the view and nothing is
//! decoded twice. Only when no such picture comes does the tile decode the
//! camera's sub stream (its main stream when it has none) itself, from the
//! shared camera connection: never a connection of its own.
//!
//! Isolation:
//! - The tile's subscription is bounded and droppable
//!   ([`SubscriberPolicy::restream_tile`]): a tile that falls behind skips
//!   to the next keyframe, the camera's other subscribers never notice.
//! - Its decoder's input is bounded too (units are skipped to the next
//!   keyframe when it is behind) and its output keeps only the latest
//!   pictures (`appsink drop=true`): the composite never holds it up.
//! - Settings and cameras are read without waiting ([`ViewInputs`] uses
//!   `try_read`): a busy application only delays a view's update.
//! - A decoder that fails ends this tile's decoding only; it is tried again
//!   a little later.
//! - A tile never opens a camera that is not being sent already (a USB
//!   camera that is not recorded) and decodes nothing where this computer
//!   cannot run the desktop wall's decoders; it shows shared pictures or a
//!   placeholder.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer::prelude::*;
use gstreamer_video::{VideoConverter, VideoFrameExt, VideoFrameRef, VideoInfo};
use nw_core::camera::{CameraConfig, SUB_STREAM};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::streams::decoded;
use crate::streams::feed::VideoFeed;
use crate::streams::{Delivery, Media, Phase, SubscriberPolicy, Subscription, Unit};

use super::super::config::CompositeConfig;
use super::super::layout::{even, letterbox, Rect};
use super::super::relay::{forwards, not_forwarded};
use super::art::ease;
use super::canvas::{Canvas, Image, PixelFormat};

/// How often a tile looks again for decoders sharing its camera.
const CANDIDATES_EVERY: Duration = Duration::from_secs(2);
/// How long a new tile waits for a shared picture before decoding itself.
pub const SHARED_GRACE: Duration = Duration::from_millis(1500);
/// A tile decoding itself goes back to shared pictures, and one using
/// shared pictures starts decoding itself, when the other kind has been
/// there (or missing) this long.
const SHARED_FRESH: Duration = Duration::from_millis(1500);
/// Waits before a tile tries its own decoder again after it failed.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How long the decoder's feeder waits for a unit before looking around.
const POLL: Duration = Duration::from_millis(200);
/// Compressed bytes waiting in the decoder's input beyond which units are
/// skipped to the next keyframe.
const BACKLOG_BYTES: u64 = 4 * 1024 * 1024;
/// Largest picture a tile's own decoder makes, and the smallest it asks
/// for (pictures are scaled again into the tile).
const MAX_DECODE: (u32, u32) = (960, 540);
const MIN_DECODE: (u32, u32) = (160, 90);

/// What a composite view reads from the application (crate-only: the
/// decoded-picture channels are).
pub(crate) trait ViewInputs: Send + Sync {
    /// The cameras running now and the composite settings; `None` when
    /// they cannot be read at once (asked again on the next tick).
    fn snapshot(&self) -> Option<Snapshot>;
    /// Subscribe to `camera`'s `stream` through its shared connection.
    fn open(&self, camera: &CameraConfig, stream: &'static str) -> Result<Subscription, String>;
    /// Whether `camera`'s `stream` may be opened at all
    /// ([`super::super::relay::forwards`]).
    fn can_open(&self, _camera: &CameraConfig, _stream: &'static str) -> bool {
        true
    }
    /// Whether tiles must not decode here
    /// (`hwaccel::live_view_block_reason`, as for the desktop wall).
    fn decoding_blocked(&self) -> bool {
        false
    }
    /// The decoded-picture channels of `camera`'s open connections (asking
    /// opens or decodes nothing).
    fn decoded(&self, camera: &CameraConfig) -> Vec<Arc<decoded::Channel>>;
}

/// The cameras and composite settings at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub cameras: Vec<CameraConfig>,
    pub settings: CompositeConfig,
}

/// The application's cameras, settings and shared connections.
pub struct AppInputs {
    state: Arc<RwLock<AppState>>,
}

impl AppInputs {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }
}

impl ViewInputs for AppInputs {
    fn snapshot(&self) -> Option<Snapshot> {
        let state = self.state.try_read().ok()?;
        Some(Snapshot {
            cameras: state.config.cameras.clone(),
            settings: state.config.restream.composite.clone(),
        })
    }

    fn open(&self, camera: &CameraConfig, stream: &'static str) -> Result<Subscription, String> {
        let state = self
            .state
            .try_read()
            .map_err(|_| "the application is busy".to_owned())?;
        if let Some(url) = camera.stream_url(stream) {
            if !forwards(&state.streams, camera, &url) {
                return Err(not_forwarded(&url).to_owned());
            }
        }
        state.subscribe_stream(&camera.id, stream, SubscriberPolicy::restream_tile())
    }

    fn can_open(&self, camera: &CameraConfig, stream: &'static str) -> bool {
        let Ok(state) = self.state.try_read() else {
            // Unknown now; `open` checks again.
            return true;
        };
        camera
            .stream_url(stream)
            .is_none_or(|url| forwards(&state.streams, camera, &url))
    }

    fn decoding_blocked(&self) -> bool {
        crate::pipeline::hwaccel::live_view_block_reason().is_some()
    }

    fn decoded(&self, camera: &CameraConfig) -> Vec<Arc<decoded::Channel>> {
        self.state
            .try_read()
            .map(|state| state.streams.decoded_candidates(camera))
            .unwrap_or_default()
    }
}

/// What the composite views are doing, for the status and the tests.
#[derive(Debug, Default)]
pub struct Counters {
    /// Views composing now.
    pub views: AtomicUsize,
    /// Encoders running now.
    pub encoders: AtomicUsize,
    /// Camera tiles on a running view now.
    pub tiles: AtomicUsize,
    /// Tiles decoding their camera themselves now.
    pub own_decoders: AtomicUsize,
    /// Own decoders started so far.
    pub own_decoder_starts: AtomicU64,
    /// Shared decoded pictures used so far.
    pub shared_pictures: AtomicU64,
}

impl Counters {
    /// Whether nothing at all runs: no view, encoder, tile or decoder.
    pub fn idle(&self) -> bool {
        self.views.load(Ordering::SeqCst) == 0
            && self.encoders.load(Ordering::SeqCst) == 0
            && self.tiles.load(Ordering::SeqCst) == 0
            && self.own_decoders.load(Ordering::SeqCst) == 0
    }
}

/// One counted running thing; uncounted on drop.
pub struct Counted {
    counter: Arc<Counters>,
    pick: fn(&Counters) -> &AtomicUsize,
}

impl Counted {
    pub fn new(counter: &Arc<Counters>, pick: fn(&Counters) -> &AtomicUsize) -> Self {
        pick(counter).fetch_add(1, Ordering::SeqCst);
        Self {
            counter: Arc::clone(counter),
            pick,
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        (self.pick)(&self.counter).fetch_sub(1, Ordering::SeqCst);
    }
}

/// How long a tile takes to move to a new place.
pub const MOVE: Duration = Duration::from_millis(900);

/// Where a tile is drawn, gliding to where it belongs.
#[derive(Debug, Clone, Copy, Default)]
pub struct Place {
    from: Rect,
    to: Rect,
    since: Option<Instant>,
    /// Shown large for its activity: framed.
    forward: bool,
    turned: Option<Instant>,
}

impl Place {
    /// It belongs at `to` from `now` on. A tile without a place yet appears
    /// there, growing into it when `grow` (the view was already showing).
    pub fn aim(&mut self, to: Rect, forward: bool, grow: bool, now: Instant) {
        if forward != self.forward {
            self.forward = forward;
            self.turned = Some(now);
        }
        if to == self.to {
            return;
        }
        if !self.to.is_empty() {
            self.from = self.at(now);
            self.since = Some(now);
        } else if grow {
            let (width, height) = (even(to.width * 3 / 4), even(to.height * 3 / 4));
            self.from = Rect::new(
                even(to.x + (to.width - width) / 2),
                even(to.y + (to.height - height) / 2),
                width,
                height,
            );
            self.since = Some(now);
        }
        self.to = to;
    }

    fn part(since: Option<Instant>, now: Instant) -> f32 {
        since.map_or(1.0, |at| {
            ease(now.saturating_duration_since(at).as_secs_f32() / MOVE.as_secs_f32())
        })
    }

    /// Where it is at `now`.
    pub fn at(&self, now: Instant) -> Rect {
        let part = Self::part(self.since, now);
        if part >= 1.0 {
            return self.to;
        }
        let between = |from: u32, to: u32| {
            even((from as f32 + (to as f32 - from as f32) * part).round() as u32)
        };
        Rect::new(
            between(self.from.x, self.to.x),
            between(self.from.y, self.to.y),
            between(self.from.width, self.to.width),
            between(self.from.height, self.to.height),
        )
    }

    /// Where it is going.
    pub fn target(&self) -> Rect {
        self.to
    }

    /// How strongly its frame shows (0..=1).
    pub fn framed(&self, now: Instant) -> f32 {
        let part = Self::part(self.turned, now);
        match (self.forward, self.turned) {
            (true, _) => part,
            (false, Some(_)) => 1.0 - part,
            (false, None) => 0.0,
        }
    }
}

/// Run `draw` on the picture of `sample` (NV12 or I420 in system memory);
/// `None` for other pictures.
fn with_image<R>(sample: &gstreamer::Sample, draw: impl FnOnce(&Image<'_>) -> R) -> Option<R> {
    let info = gstreamer_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let format = match info.format() {
        gstreamer_video::VideoFormat::Nv12 => PixelFormat::Nv12,
        gstreamer_video::VideoFormat::I420 => PixelFormat::I420,
        _ => return None,
    };
    let buffer = sample.buffer()?;
    let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).ok()?;
    let strides = frame.plane_stride();
    let stride = |index: usize| {
        strides
            .get(index)
            .and_then(|stride| usize::try_from(*stride).ok())
            .unwrap_or(0)
    };
    let plane = |index: u32| frame.plane_data(index).unwrap_or_default();
    let image = match format {
        PixelFormat::Nv12 => Image {
            format,
            width: info.width(),
            height: info.height(),
            planes: [plane(0), plane(1), &[]],
            strides: [stride(0), stride(1), 0],
        },
        PixelFormat::I420 => Image {
            format,
            width: info.width(),
            height: info.height(),
            planes: [plane(0), plane(1), plane(2)],
            strides: [stride(0), stride(1), stride(2)],
        },
    };
    Some(draw(&image))
}

/// Shrinks a tile's pictures smoothly: every source pixel counts, where
/// taking the nearest one turned edges and small text jagged. Kept from
/// picture to picture (making one costs more than using it) and made again
/// when the picture's or the tile's size changes.
#[derive(Default)]
struct Scaler {
    made: Option<Scaling>,
}

struct Scaling {
    input: VideoInfo,
    output: VideoInfo,
    converter: VideoConverter,
}

impl Scaling {
    /// From `input` to an I420 picture of `width` × `height`; the colours
    /// are left as they are.
    fn new(input: &VideoInfo, width: u32, height: u32) -> Option<Self> {
        let output = VideoInfo::builder(gstreamer_video::VideoFormat::I420, width, height)
            .fps(input.fps())
            .interlace_mode(input.interlace_mode())
            .colorimetry(&input.colorimetry())
            .build()
            .ok()?;
        let mut config = gstreamer_video::VideoConverterConfig::new();
        config.set_resampler_method(gstreamer_video::VideoResamplerMethod::Linear);
        config.set_chroma_resampler_method(gstreamer_video::VideoResamplerMethod::Linear);
        Some(Self {
            input: input.clone(),
            converter: VideoConverter::new(input, &output, Some(config)).ok()?,
            output,
        })
    }

    fn run(&self, buffer: &gstreamer::BufferRef) -> Option<gstreamer::Sample> {
        let source = VideoFrameRef::from_buffer_ref_readable(buffer, &self.input).ok()?;
        let mut scaled = gstreamer::Buffer::with_size(self.output.size()).ok()?;
        {
            let writable = scaled.get_mut()?;
            let mut target =
                VideoFrameRef::from_buffer_ref_writable(writable, &self.output).ok()?;
            self.converter.frame_ref(&source, &mut target);
        }
        let caps = self.output.to_caps().ok()?;
        Some(
            gstreamer::Sample::builder()
                .buffer(&scaled)
                .caps(&caps)
                .build(),
        )
    }
}

impl Scaler {
    /// `sample`'s picture scaled to fit `cell`, as [`scaled_picture`].
    fn picture(&mut self, sample: &gstreamer::Sample, cell: Rect) -> Option<Canvas> {
        // Anything the converter does not take is drawn the plain way.
        self.smooth(sample, cell)
            .or_else(|| scaled_picture(sample, cell))
    }

    fn smooth(&mut self, sample: &gstreamer::Sample, cell: Rect) -> Option<Canvas> {
        let input = VideoInfo::from_caps(sample.caps()?).ok()?;
        if !matches!(
            input.format(),
            gstreamer_video::VideoFormat::Nv12 | gstreamer_video::VideoFormat::I420
        ) {
            return None;
        }
        let fit = fitted(input.width(), input.height(), cell);
        let (width, height) = (even(fit.width).max(2), even(fit.height).max(2));
        if (width, height) == (input.width(), input.height()) {
            return None; // Already its size: copied as it is.
        }
        let current = self.made.take().filter(|made| {
            made.input == input && (made.output.width(), made.output.height()) == (width, height)
        });
        let made = match current {
            Some(made) => made,
            None => Scaling::new(&input, width, height)?,
        };
        let scaled = made.run(sample.buffer()?);
        self.made = Some(made);
        scaled_picture(&scaled?, Rect::new(0, 0, width, height))
    }
}

/// Where a `width` × `height` picture goes in a tile the size of `cell`.
fn fitted(width: u32, height: u32, cell: Rect) -> Rect {
    letterbox(
        width,
        height,
        Rect::new(0, 0, cell.width.max(2), cell.height.max(2)),
    )
}

/// `sample`'s picture scaled to fit `cell` (its shape kept) by its nearest
/// pixels, as a picture of the tile's own; the sample itself is not kept.
pub fn scaled_picture(sample: &gstreamer::Sample, cell: Rect) -> Option<Canvas> {
    with_image(sample, |image| {
        let fit = fitted(image.width, image.height, cell);
        let mut picture = Canvas::new(fit.width, fit.height);
        let (width, height) = (picture.width(), picture.height());
        picture.blit(image, Rect::new(0, 0, width, height));
        picture
    })
}

/// A tile's own decoding of its camera.
struct OwnDecoder {
    pipeline: gstreamer::Pipeline,
    /// Limits the pictures' size ([`Self::fit`]).
    size: gstreamer::Element,
    largest: (u32, u32),
    sink: gstreamer_app::AppSink,
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    _count: Counted,
}

/// The largest picture worth making for a tile the size of `cell`.
fn largest_for(cell: Rect) -> (u32, u32) {
    (
        cell.width.clamp(MIN_DECODE.0, MAX_DECODE.0),
        cell.height.clamp(MIN_DECODE.1, MAX_DECODE.1),
    )
}

fn size_caps((width, height): (u32, u32)) -> gstreamer::Caps {
    gstreamer::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field(
            "width",
            gstreamer::IntRange::new(2, i32::try_from(width).unwrap_or(960)),
        )
        .field(
            "height",
            gstreamer::IntRange::new(2, i32::try_from(height).unwrap_or(540)),
        )
        .field("pixel-aspect-ratio", gstreamer::Fraction::new(1, 1))
        .build()
}

impl OwnDecoder {
    /// The tile is the size of `cell` now: the next pictures are made for it.
    fn fit(&mut self, cell: Rect) {
        let largest = largest_for(cell);
        if largest != self.largest {
            self.largest = largest;
            self.size.set_property("caps", size_caps(largest));
        }
    }

    fn start(
        camera: &CameraConfig,
        inputs: &dyn ViewInputs,
        cell: Rect,
        fps: u32,
        counters: &Arc<Counters>,
    ) -> Result<Self, String> {
        gstreamer::init().map_err(|error| error.to_string())?;
        // The sub stream (the main one when the camera has none).
        let subscription = inputs.open(camera, SUB_STREAM)?;
        // Pictures the view has no use for are dropped before the work of
        // converting and scaling them, not after.
        let description = format!(
            "appsrc name=src format=time is-live=true block=false ! decodebin ! \
             videorate drop-only=true max-rate={} ! videoconvert ! videoscale ! \
             capsfilter name=size ! appsink name=sink sync=false max-buffers=2 drop=true",
            fps.max(1)
        );
        let pipeline = crate::pipeline::builder::build(&description).map_err(|e| e.to_string())?;
        let element = |name: &str| {
            pipeline
                .by_name(name)
                .ok_or_else(|| format!("the tile decoder has no {name}"))
        };
        let src = element("src")?
            .downcast::<gstreamer_app::AppSrc>()
            .map_err(|_| "the tile decoder input is not an appsrc".to_owned())?;
        let sink = element("sink")?
            .downcast::<gstreamer_app::AppSink>()
            .map_err(|_| "the tile decoder output is not an appsink".to_owned())?;
        let largest = largest_for(cell);
        let size = element("size")?;
        size.set_property("caps", size_caps(largest));
        if pipeline.set_state(gstreamer::State::Playing).is_err() {
            let _ = pipeline.set_state(gstreamer::State::Null);
            return Err("the tile decoder could not start".into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let feeder = {
            let stop = Arc::clone(&stop);
            let ended = Arc::clone(&ended);
            let camera_id = camera.id.clone();
            std::thread::Builder::new()
                .name("restream-tile".into())
                .spawn(move || {
                    feed(subscription, src, &stop, &camera_id);
                    ended.store(true, Ordering::SeqCst);
                })
        };
        if let Err(error) = feeder {
            let _ = pipeline.set_state(gstreamer::State::Null);
            return Err(format!("could not start the tile decoder: {error}"));
        }
        counters.own_decoder_starts.fetch_add(1, Ordering::SeqCst);
        Ok(Self {
            pipeline,
            size,
            largest,
            sink,
            stop,
            ended,
            _count: Counted::new(counters, |c| &c.own_decoders),
        })
    }

    /// The newest decoded picture since the last call. Never waits.
    fn latest(&self) -> Option<gstreamer::Sample> {
        let mut latest = None;
        while let Some(sample) = self.sink.try_pull_sample(gstreamer::ClockTime::ZERO) {
            latest = Some(sample);
        }
        latest
    }

    /// Why it cannot go on, if it cannot.
    fn problem(&self) -> Option<String> {
        if self.ended.load(Ordering::SeqCst) {
            return Some("the camera stream ended".into());
        }
        let bus = self.pipeline.bus()?;
        while let Some(message) = bus.pop_filtered(&[gstreamer::MessageType::Error]) {
            if let gstreamer::MessageView::Error(error) = message.view() {
                return Some(error.error().to_string());
            }
        }
        None
    }
}

impl Drop for OwnDecoder {
    fn drop(&mut self) {
        // The feeder sees the flag (or its next push fails) and ends by
        // itself, dropping the subscription: nothing here waits for it.
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

/// The feeder thread: the camera's pictures into the tile's decoder,
/// skipping to the next keyframe when the decoder is behind.
fn feed(
    subscription: Subscription,
    src: gstreamer_app::AppSrc,
    stop: &AtomicBool,
    camera_id: &str,
) {
    let mut feed = VideoFeed::new(src);
    let mut skipping = false;
    while !stop.load(Ordering::SeqCst) {
        match subscription.recv(POLL) {
            Some(Delivery::Unit { unit, after_gap }) => {
                if unit.media != Media::Video {
                    continue;
                }
                if feed.backlog_bytes() > BACKLOG_BYTES {
                    skipping = true;
                }
                let gap = after_gap || skipping;
                if skipping {
                    if !unit.keyframe() {
                        continue;
                    }
                    skipping = false;
                }
                if feed.push(&unit, gap, true).is_err() {
                    // The pipeline stopped.
                    break;
                }
            }
            Some(Delivery::Discontinuity { .. }) => feed.restart(),
            None if subscription.state().phase == Phase::Closed => break,
            None => {}
        }
    }
    tracing::debug!(cam_id = %camera_id, "Restreaming tile decoder stopped");
}

/// One camera's tile on a running view.
pub struct Tile {
    camera: CameraConfig,
    inputs: Arc<dyn ViewInputs>,
    counters: Arc<Counters>,
    fps: u32,
    receivers: Vec<(Arc<decoded::Channel>, decoded::Receiver)>,
    checked: Option<Instant>,
    started: Instant,
    last_shared: Option<Instant>,
    own: Option<OwnDecoder>,
    retry_at: Option<Instant>,
    /// It may not decode its camera and nothing shares pictures of it.
    unavailable: bool,
    picture: Option<Canvas>,
    scaler: Scaler,
    pub place: Place,
    _count: Counted,
}

impl Tile {
    pub(crate) fn new(
        camera: CameraConfig,
        inputs: Arc<dyn ViewInputs>,
        counters: Arc<Counters>,
        fps: u32,
        now: Instant,
    ) -> Self {
        let count = Counted::new(&counters, |c| &c.tiles);
        Self {
            camera,
            inputs,
            counters,
            fps,
            receivers: Vec::new(),
            checked: None,
            started: now,
            last_shared: None,
            own: None,
            retry_at: None,
            unavailable: false,
            picture: None,
            scaler: Scaler::default(),
            place: Place::default(),
            _count: count,
        }
    }

    pub fn camera(&self) -> &CameraConfig {
        &self.camera
    }

    /// Take the camera's new settings: its name at once; a new address
    /// or login restarts its own decoder.
    pub fn update(&mut self, camera: &CameraConfig) {
        let reconnect = self.camera.url != camera.url
            || self.camera.sub_url != camera.sub_url
            || self.camera.username != camera.username
            || self.camera.password_b64 != camera.password_b64;
        if reconnect {
            self.own = None;
            self.receivers.clear();
            self.checked = None;
        }
        self.camera.clone_from(camera);
    }

    /// Show `picture` (tests).
    #[cfg(test)]
    pub fn show(&mut self, picture: Canvas) {
        self.picture = Some(picture);
    }

    /// The latest picture, scaled to fit the tile it was taken for.
    pub fn picture(&self) -> Option<&Canvas> {
        self.picture.as_ref()
    }

    /// Whether no picture can be had for it now.
    pub fn unavailable(&self) -> bool {
        self.unavailable
    }

    /// Whether it decodes its camera itself now.
    pub fn decoding(&self) -> bool {
        self.own.is_some()
    }

    /// Look for a new picture to show in `cell`: a shared one first, else
    /// from its own decoder, which it starts and stops as needed (starting
    /// one only when `may_start`; `true` when it tried to). Never waits.
    pub fn poll(&mut self, cell: Rect, now: Instant, may_start: bool) -> bool {
        self.refresh_candidates(now);
        if let Some(picture) = self.take_shared(cell) {
            self.picture = Some(picture);
            self.last_shared = Some(now);
            self.counters
                .shared_pictures
                .fetch_add(1, Ordering::Relaxed);
        }
        let shared_fresh = self
            .last_shared
            .is_some_and(|at| now.saturating_duration_since(at) < SHARED_FRESH);
        if shared_fresh {
            self.unavailable = false;
            // Someone else decodes this camera: ours is not needed.
            if self.own.take().is_some() {
                tracing::debug!(cam_id = %self.camera.id, "Restreaming tile uses shared pictures again");
            }
            return false;
        }
        let mut started = false;
        if self.own.is_none() {
            let waited = now.saturating_duration_since(self.started) >= SHARED_GRACE;
            let may_retry = self.retry_at.is_none_or(|at| now >= at);
            if waited && may_retry {
                if self.inputs.decoding_blocked() || !self.inputs.can_open(&self.camera, SUB_STREAM)
                {
                    self.unavailable = true;
                    // Not a picture that has stopped moving.
                    self.picture = None;
                    self.retry_at = Some(now + RETRY_AFTER);
                } else if may_start {
                    self.unavailable = false;
                    self.start_own(cell, now);
                    started = true;
                }
            }
        }
        let mut failed = None;
        if let Some(own) = &mut self.own {
            own.fit(cell);
            if let Some(sample) = own.latest() {
                if let Some(picture) = self.scaler.picture(&sample, cell) {
                    self.picture = Some(picture);
                }
            }
            failed = own.problem();
        }
        if let Some(problem) = failed {
            tracing::debug!(cam_id = %self.camera.id, %problem, "Restreaming tile decoder failed; trying again later");
            self.own = None;
            self.retry_at = Some(now + RETRY_AFTER);
        }
        started
    }

    fn start_own(&mut self, cell: Rect, now: Instant) {
        match OwnDecoder::start(
            &self.camera,
            self.inputs.as_ref(),
            cell,
            self.fps,
            &self.counters,
        ) {
            Ok(own) => {
                tracing::debug!(cam_id = %self.camera.id, "Restreaming tile decodes its camera's sub stream");
                self.own = Some(own);
                self.retry_at = None;
            }
            Err(error) => {
                tracing::debug!(cam_id = %self.camera.id, %error, "Restreaming tile could not decode its camera");
                self.retry_at = Some(now + RETRY_AFTER);
            }
        }
    }

    /// Follow the camera's decoded-picture channels as connections open
    /// and close.
    fn refresh_candidates(&mut self, now: Instant) {
        if self
            .checked
            .is_some_and(|at| now.saturating_duration_since(at) < CANDIDATES_EVERY)
        {
            return;
        }
        self.checked = Some(now);
        let candidates = self.inputs.decoded(&self.camera);
        self.receivers.retain(|(channel, _)| {
            candidates
                .iter()
                .any(|candidate| Arc::ptr_eq(candidate, channel))
        });
        for candidate in candidates {
            if !self
                .receivers
                .iter()
                .any(|(channel, _)| Arc::ptr_eq(channel, &candidate))
            {
                let receiver = candidate.subscribe();
                self.receivers.push((candidate, receiver));
            }
        }
    }

    /// A fresh shared picture, scaled for `cell`, if one came.
    fn take_shared(&mut self, cell: Rect) -> Option<Canvas> {
        let mut found = None;
        for (_, receiver) in &mut self.receivers {
            let Some((frame, _stable)) = receiver.take() else {
                continue;
            };
            // Scaled now and the sample let go at once: holding a decoder's
            // picture could starve its buffer pool.
            if let Some(picture) = self.scaler.picture(&frame.sample, cell) {
                found = Some(picture);
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::streams::decoded::{Channel, Publisher};

    /// Inputs with chosen decoded channels; opening always fails (counted).
    struct FakeInputs {
        channels: Mutex<Vec<Arc<Channel>>>,
        opened: AtomicUsize,
    }

    impl FakeInputs {
        fn new(channels: Vec<Arc<Channel>>) -> Arc<Self> {
            Arc::new(Self {
                channels: Mutex::new(channels),
                opened: AtomicUsize::new(0),
            })
        }
    }

    impl ViewInputs for FakeInputs {
        fn snapshot(&self) -> Option<Snapshot> {
            None
        }
        fn open(&self, _: &CameraConfig, _: &'static str) -> Result<Subscription, String> {
            self.opened.fetch_add(1, Ordering::SeqCst);
            Err("no camera here".into())
        }
        fn decoded(&self, _: &CameraConfig) -> Vec<Arc<decoded::Channel>> {
            self.channels.lock().unwrap().clone()
        }
    }

    /// A 64 × 36 NV12 sample of one colour, as a desktop decoder shares it.
    fn nv12_sample(luma: u8) -> gstreamer::Sample {
        gstreamer::init().unwrap();
        let mut data = vec![luma; 64 * 36];
        data.extend(vec![128u8; 64 * 36 / 2]);
        let buffer = gstreamer::Buffer::from_slice(data);
        let caps: gstreamer::Caps = "video/x-raw,format=NV12,width=64,height=36,framerate=10/1"
            .parse()
            .unwrap();
        gstreamer::Sample::builder()
            .buffer(&buffer)
            .caps(&caps)
            .build()
    }

    #[test]
    fn a_shared_picture_is_scaled_to_fit_its_tile() {
        let sample = nv12_sample(200);
        let picture = scaled_picture(&sample, Rect::new(0, 0, 320, 320)).unwrap();
        // 16:9 kept in a square tile.
        assert_eq!((picture.width(), picture.height()), (320, 180));
        assert_eq!(picture.pixel(10, 10).unwrap().y, 200);
        // Pictures it cannot read are left alone.
        let rgb: gstreamer::Caps = "video/x-raw,format=RGB,width=2,height=2".parse().unwrap();
        let other = gstreamer::Sample::builder()
            .buffer(&gstreamer::Buffer::from_slice(vec![0u8; 12]))
            .caps(&rgb)
            .build();
        assert!(scaled_picture(&other, Rect::new(0, 0, 32, 32)).is_none());
        let bare = gstreamer::Sample::builder().build();
        assert!(scaled_picture(&bare, Rect::new(0, 0, 32, 32)).is_none());
    }

    #[test]
    fn a_tile_glides_to_its_new_place_and_never_leaves_the_way() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let (small, large) = (Rect::new(960, 0, 320, 180), Rect::new(0, 0, 960, 540));
        let mut place = Place::default();
        place.aim(small, false, false, start);
        assert_eq!((place.at(start), place.framed(start)), (small, 0.0));
        place.aim(large, true, true, start);
        assert_eq!(place.at(start), small);
        let mut last = small;
        for ms in (0..=900).step_by(50) {
            let now = place.at(at(ms));
            assert!(now.width >= last.width && now.x <= last.x, "{now:?}");
            assert_eq!((now.x | now.y | now.width | now.height) % 2, 0);
            last = now;
        }
        assert_eq!((last, place.framed(at(900))), (large, 1.0));
        // Turned back half-way: from where it is, no jump.
        place.aim(small, false, true, at(2000));
        let halfway = place.at(at(2450));
        place.aim(large, true, true, at(2450));
        assert_eq!(place.at(at(2450)), halfway);
    }

    /// A picture of one-pixel black and white columns.
    fn striped(format: &str, width: u32, height: u32) -> gstreamer::Sample {
        gstreamer::init().unwrap();
        let (w, h) = (width as usize, height as usize);
        let mut data: Vec<u8> = (0..w * h)
            .map(|at| if at % w % 2 == 0 { 16 } else { 235 })
            .collect();
        data.extend(vec![128u8; w * h / 2]);
        let caps: gstreamer::Caps =
            format!("video/x-raw,format={format},width={width},height={height},framerate=10/1")
                .parse()
                .unwrap();
        gstreamer::Sample::builder()
            .buffer(&gstreamer::Buffer::from_slice(data))
            .caps(&caps)
            .build()
    }

    #[test]
    fn shrinking_blends_pixels_instead_of_skipping_them() {
        let cell = Rect::new(0, 0, 320, 180);
        for format in ["NV12", "I420"] {
            let sample = striped(format, 1280, 720);
            let nearest = scaled_picture(&sample, cell).unwrap();
            assert_eq!(nearest.pixel(100, 90).unwrap().y, 16, "all white lost");
            let mut scaler = Scaler::default();
            let smooth = scaler.picture(&sample, cell).unwrap();
            assert_eq!((smooth.width(), smooth.height()), (320, 180));
            let pixel = smooth.pixel(100, 90).unwrap();
            assert!((100..=150).contains(&pixel.y), "{format}: {pixel:?}");
            assert!((126..=130).contains(&pixel.u), "{format}: {pixel:?}");
            // Another tile size: scaled for that one.
            let small = scaler.picture(&sample, Rect::new(0, 0, 160, 90)).unwrap();
            assert_eq!((small.width(), small.height()), (160, 90));
            // Its own size: exactly the pixels it came with.
            let whole = scaler.picture(&sample, Rect::new(0, 0, 1280, 720)).unwrap();
            assert_eq!(whole.pixel(101, 90).unwrap().y, 235);
        }
    }

    /// How long scaling one picture takes: `cargo test -- --ignored
    /// --nocapture scaling_cost`.
    #[test]
    #[ignore = "a measurement"]
    fn scaling_cost() {
        for (width, height) in [(640, 360), (1920, 1080), (3840, 2160)] {
            let sample = striped("NV12", width, height);
            let cell = Rect::new(0, 0, 320, 180);
            let mut scaler = Scaler::default();
            let time = |run: &mut dyn FnMut()| {
                run();
                let start = Instant::now();
                (0..200).for_each(|_| run());
                start.elapsed().as_secs_f64() * 1000.0 / 200.0
            };
            let nearest = time(&mut || drop(scaled_picture(&sample, cell)));
            let smooth = time(&mut || drop(scaler.picture(&sample, cell)));
            eprintln!("{width}x{height}: nearest {nearest:.3} ms, smooth {smooth:.3} ms");
        }
    }

    #[test]
    fn a_shared_decoder_is_reused_and_nothing_is_decoded_twice() {
        let channel = Arc::new(Channel::default());
        let inputs = FakeInputs::new(vec![Arc::clone(&channel)]);
        let counters = Arc::new(Counters::default());
        let camera = CameraConfig::new("Gate", "rtsp://camera.invalid/main");
        let start = Instant::now();
        let mut tile = Tile::new(
            camera,
            Arc::clone(&inputs) as Arc<dyn ViewInputs>,
            Arc::clone(&counters),
            10,
            start,
        );
        assert_eq!(counters.tiles.load(Ordering::SeqCst), 1);
        // A desktop decoder publishing this camera's pictures meanwhile.
        let publisher = Publisher::new(Arc::clone(&channel), &gstreamer::Pipeline::new());
        let cell = Rect::new(0, 0, 640, 360);
        let deadline = start + Duration::from_secs(3);
        while Instant::now() < deadline {
            // Only after the tile subscribed does the decoder share (it
            // shares nothing while nobody reads).
            tile.poll(cell, Instant::now(), true);
            publisher.publish(&nv12_sample(180));
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(tile.picture().is_some(), "the shared picture is shown");
        assert_eq!(tile.picture().unwrap().pixel(5, 5).unwrap().y, 180);
        assert!(counters.shared_pictures.load(Ordering::SeqCst) > 10);
        assert!(!tile.decoding());
        assert_eq!(
            inputs.opened.load(Ordering::SeqCst),
            0,
            "no stream of its own"
        );
        assert_eq!(counters.own_decoder_starts.load(Ordering::SeqCst), 0);
        drop(tile);
        assert!(counters.idle());
    }

    #[test]
    fn without_a_shared_decoder_it_decodes_itself_after_a_grace_and_retries_later() {
        let inputs = FakeInputs::new(Vec::new());
        let counters = Arc::new(Counters::default());
        let camera = CameraConfig::new("Yard", "rtsp://camera.invalid/main");
        let start = Instant::now();
        let mut tile = Tile::new(
            camera,
            Arc::clone(&inputs) as Arc<dyn ViewInputs>,
            Arc::clone(&counters),
            10,
            start,
        );
        let cell = Rect::new(0, 0, 320, 180);
        tile.poll(cell, start, true);
        tile.poll(cell, start + SHARED_GRACE / 2, true);
        assert_eq!(
            inputs.opened.load(Ordering::SeqCst),
            0,
            "waits for a shared picture"
        );
        tile.poll(cell, start + SHARED_GRACE, true);
        assert_eq!(
            inputs.opened.load(Ordering::SeqCst),
            1,
            "then opens the sub stream"
        );
        // It could not: tried again only after a while.
        assert!(!tile.decoding());
        tile.poll(cell, start + SHARED_GRACE + Duration::from_secs(1), true);
        assert_eq!(inputs.opened.load(Ordering::SeqCst), 1);
        tile.poll(cell, start + SHARED_GRACE + RETRY_AFTER, true);
        assert_eq!(inputs.opened.load(Ordering::SeqCst), 2);
        assert!(tile.picture().is_none());
        assert_eq!(counters.own_decoders.load(Ordering::SeqCst), 0);
    }

    /// Inputs that refuse: a camera not being sent, or decoding blocked.
    struct Refusing {
        blocked: bool,
        inner: Arc<FakeInputs>,
    }

    impl ViewInputs for Refusing {
        fn snapshot(&self) -> Option<Snapshot> {
            None
        }
        fn open(&self, c: &CameraConfig, s: &'static str) -> Result<Subscription, String> {
            self.inner.open(c, s)
        }
        fn can_open(&self, _: &CameraConfig, _: &'static str) -> bool {
            self.blocked
        }
        fn decoding_blocked(&self) -> bool {
            self.blocked
        }
        fn decoded(&self, c: &CameraConfig) -> Vec<Arc<decoded::Channel>> {
            self.inner.decoded(c)
        }
    }

    #[test]
    fn a_refused_or_blocked_tile_opens_nothing_and_says_so() {
        for blocked in [false, true] {
            let inner = FakeInputs::new(Vec::new());
            let inputs = Arc::new(Refusing {
                blocked,
                inner: Arc::clone(&inner),
            });
            let start = Instant::now();
            let mut tile = Tile::new(
                CameraConfig::new("USB", "/dev/video99"),
                inputs,
                Arc::new(Counters::default()),
                10,
                start,
            );
            let cell = Rect::new(0, 0, 320, 180);
            assert!(!tile.poll(cell, start + SHARED_GRACE, true));
            assert!(tile.unavailable(), "blocked: {blocked}");
            assert!(!tile.decoding());
            assert_eq!(inner.opened.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn the_applications_tiles_never_open_an_unrecorded_usb_camera() {
        let camera = CameraConfig::new("USB", "/dev/video99");
        let mut config = crate::config::AppConfig::default();
        config.cameras = vec![camera.clone()];
        let path = std::env::temp_dir().join(format!("nw-tile-{}.json", uuid::Uuid::new_v4()));
        let inputs = AppInputs::new(Arc::new(RwLock::new(AppState::with_database(
            config,
            path,
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        ))));
        assert!(!inputs.can_open(&camera, SUB_STREAM));
        let error = inputs.open(&camera, SUB_STREAM).err().unwrap();
        assert!(error.contains("being recorded"), "{error}");
    }

    #[test]
    fn a_renamed_camera_keeps_its_tile_and_a_new_address_drops_its_channels() {
        let channel = Arc::new(Channel::default());
        let inputs = FakeInputs::new(vec![Arc::clone(&channel)]);
        let counters = Arc::new(Counters::default());
        let camera = CameraConfig::new("Gate", "rtsp://camera.invalid/main");
        let now = Instant::now();
        let mut tile = Tile::new(
            camera.clone(),
            Arc::clone(&inputs) as Arc<dyn ViewInputs>,
            counters,
            10,
            now,
        );
        tile.poll(Rect::new(0, 0, 64, 36), now, true);
        assert_eq!(tile.receivers.len(), 1);
        let mut renamed = camera.clone();
        renamed.name = "Front gate".into();
        tile.update(&renamed);
        assert_eq!(tile.camera().name, "Front gate");
        assert_eq!(tile.receivers.len(), 1, "a name is not a new connection");
        let mut moved = renamed.clone();
        moved.url = "rtsp://camera.invalid/other".into();
        tile.update(&moved);
        assert!(tile.receivers.is_empty());
        // Channels that went away are let go.
        inputs.channels.lock().unwrap().clear();
        tile.poll(Rect::new(0, 0, 64, 36), now + CANDIDATES_EVERY, true);
        assert!(tile.receivers.is_empty());
    }
}
