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
//! Shown large ([`Tile::poll`] with `large`), a tile whose pictures are too
//! small for it adds a decoder of the camera's main stream. The small stream,
//! enlarged, is shown until the main one's pictures are of now, then the main
//! ones; the small one goes on underneath, so going back is as smooth and a
//! main stream that stops shows nothing worse.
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

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use gstreamer::prelude::*;
use gstreamer_video::{VideoConverter, VideoFrameExt, VideoFrameRef, VideoInfo};
use nw_core::camera::{CameraConfig, MAIN_STREAM, SUB_STREAM};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::streams::decoded;
use crate::streams::feed::VideoFeed;
use crate::streams::{Delivery, Media, Phase, SubscriberPolicy, Subscription, Unit};

use super::super::config::{CompositeConfig, EnlargedStream};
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
/// The same for a large tile's main stream.
const MAX_LARGE_DECODE: (u32, u32) = (1920, 1080);
/// [`BACKLOG_BYTES`] until a decoder has caught up: it starts with everything
/// since the camera's last keyframe, which may be ten seconds and more.
const START_BACKLOG_BYTES: u64 = 24 * 1024 * 1024;
/// A small stream's decoder that has not caught up by then shows what it has.
const PATIENCE: Duration = Duration::from_secs(3);
/// A unit that arrived at most this long ago is of now.
const NOW_US: i64 = 300_000;
/// A decoded picture at most this far behind the decoder's input is too.
const BEHIND: gstreamer::ClockTime = gstreamer::ClockTime::from_mseconds(500);
/// A decoder that has caught up shows its pictures after this long.
const SETTLE: Duration = Duration::from_millis(150);
/// A main stream without a new picture for this long gives way to the small
/// one until it has one again.
const LARGE_FRESH: Duration = Duration::from_millis(1500);

/// What a composite view reads from the application (crate-only: the
/// decoded-picture channels are).
pub(crate) trait ViewInputs: Send + Sync {
    /// The cameras running now; `None` when they cannot be read at once
    /// (asked again on the next tick).
    fn cameras(&self) -> Option<Vec<CameraConfig>>;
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

/// The cameras and a stream's settings at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub cameras: Vec<CameraConfig>,
    pub settings: CompositeConfig,
}

/// The application's cameras and shared connections.
pub struct AppInputs {
    state: Arc<RwLock<AppState>>,
}

impl AppInputs {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }
}

impl ViewInputs for AppInputs {
    fn cameras(&self) -> Option<Vec<CameraConfig>> {
        let state = self.state.try_read().ok()?;
        Some(state.config.cameras.clone())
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
        state.subscribe_stream(&camera.id, stream, tile_policy())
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

/// How a tile's decoder reads its camera: from what it sent since its last
/// keyframe on. Without that, a tile of a camera with far keyframes stands
/// still until the next one.
pub fn tile_policy() -> SubscriberPolicy {
    SubscriberPolicy {
        whole_gop: true,
        ..SubscriberPolicy::restream_tile()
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
    /// What each drawing takes its pictures from now ([`UsesSlot`]).
    uses: Mutex<HashMap<u64, Vec<Use>>>,
    /// Numbers for the drawings.
    drawings: AtomicU64,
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

    /// Whether it is shown large for its activity.
    pub fn is_forward(&self) -> bool {
        self.forward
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

/// `info` as one of whole pictures, its lines where they are.
///
/// Many cameras mark their stream as possibly interlaced and send whole
/// pictures. GStreamer then shrinks the odd and the even lines apart, which
/// doubles the lines of small text (the camera's clock) and steps edges.
fn whole(info: &VideoInfo) -> VideoInfo {
    if !marked_interlaced(info) {
        return info.clone();
    }
    VideoInfo::builder(info.format(), info.width(), info.height())
        .interlace_mode(gstreamer_video::VideoInterlaceMode::Progressive)
        .flags(info.flags())
        .size(info.size())
        .offset(info.offset())
        .stride(info.stride())
        .par(info.par())
        .fps(info.fps())
        .chroma_site(info.chroma_site())
        .colorimetry(&info.colorimetry())
        .build()
        .unwrap_or_else(|_| info.clone())
}

/// The pictures entering `pad` are scaled as [`whole`] ones.
fn take_whole(pad: &gstreamer::Pad) {
    pad.add_probe(gstreamer::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
        if let Some(gstreamer::PadProbeData::Event(event)) = &mut info.data {
            let plain = match event.view() {
                gstreamer::EventView::Caps(caps) => whole_caps(caps.caps()),
                _ => None,
            };
            if let Some(plain) = plain {
                *event = gstreamer::event::Caps::builder(&plain)
                    .seqnum(event.seqnum())
                    .build();
            }
        }
        gstreamer::PadProbeReturn::Ok
    });
}

/// `caps` without the mark, if they have it and lay a picture out the same
/// way without (the colours of a few heights are elsewhere then).
fn whole_caps(caps: &gstreamer::CapsRef) -> Option<gstreamer::Caps> {
    let marked = VideoInfo::from_caps(caps).ok()?;
    if !marked_interlaced(&marked) {
        return None;
    }
    let mut plain = caps.to_owned();
    plain.make_mut().set("interlace-mode", "progressive");
    let info = VideoInfo::from_caps(&plain).ok()?;
    (info.offset() == marked.offset()).then_some(plain)
}

/// Both kinds hold a picture's lines in their places, unlike the kinds that
/// send one field at a time.
fn marked_interlaced(info: &VideoInfo) -> bool {
    use gstreamer_video::VideoInterlaceMode::{Interleaved, Mixed};
    matches!(info.interlace_mode(), Interleaved | Mixed)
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
        let input = whole(&VideoInfo::from_caps(sample.caps()?).ok()?);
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

/// How wide `sample`'s picture is (0: unknown).
fn picture_width(sample: &gstreamer::Sample) -> u32 {
    sample
        .caps()
        .and_then(|caps| VideoInfo::from_caps(caps).ok())
        .map_or(0, |info| info.width())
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
    most: (u32, u32),
    started: Instant,
    /// Since when its pictures are of now ([`Self::latest_of_now`]).
    caught_up: Option<Instant>,
    progress: Arc<Progress>,
    src: gstreamer_app::AppSrc,
    _count: Counted,
}

/// How far a tile's decoder has got.
#[derive(Default)]
struct Progress {
    /// It was given a picture of now: what it still has before that one is
    /// in its input.
    live: AtomicBool,
    /// The time (ns) of the last picture that left its input.
    taken: AtomicU64,
}

/// The largest picture worth making for a tile the size of `cell`, `most` at
/// the most.
fn largest_for(cell: Rect, most: (u32, u32)) -> (u32, u32) {
    (
        cell.width.clamp(MIN_DECODE.0, most.0),
        cell.height.clamp(MIN_DECODE.1, most.1),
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
        let largest = largest_for(cell, self.most);
        if largest != self.largest {
            self.largest = largest;
            self.size.set_property("caps", size_caps(largest));
        }
    }

    /// Decode `camera`'s `stream` (its sub stream is the main one when it has
    /// none).
    fn start(
        camera: &CameraConfig,
        stream: &'static str,
        inputs: &dyn ViewInputs,
        cell: Rect,
        fps: u32,
        counters: &Arc<Counters>,
    ) -> Result<Self, String> {
        gstreamer::init().map_err(|error| error.to_string())?;
        let subscription = inputs.open(camera, stream)?;
        let most = if stream == MAIN_STREAM {
            MAX_LARGE_DECODE
        } else {
            MAX_DECODE
        };
        // Pictures the view has no use for are dropped before the work of
        // converting and scaling them, not after.
        let description = format!(
            "appsrc name=src format=time is-live=true block=false ! decodebin ! \
             videorate drop-only=true max-rate={} ! videoconvert ! \
             videoscale name=scale ! capsfilter name=size ! appsink name=sink sync=false max-buffers=2 drop=true",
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
        if let Some(pad) = element("scale")?.static_pad("sink") {
            take_whole(&pad);
        }
        let largest = largest_for(cell, most);
        let size = element("size")?;
        size.set_property("caps", size_caps(largest));
        let progress = Arc::new(Progress::default());
        if let Some(pad) = src.static_pad("src") {
            let progress = Arc::clone(&progress);
            pad.add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
                if let Some(time) = info.buffer().and_then(|buffer| buffer.pts()) {
                    progress.taken.store(time.nseconds(), Ordering::SeqCst);
                }
                gstreamer::PadProbeReturn::Ok
            });
        }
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
            let (src, progress) = (src.clone(), Arc::clone(&progress));
            std::thread::Builder::new()
                .name("restream-tile".into())
                .spawn(move || {
                    feed(subscription, src, &progress, &stop, &camera_id);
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
            most,
            started: Instant::now(),
            caught_up: None,
            progress,
            src,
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

    /// As [`Self::latest`], but nothing until it has caught up: a decoder
    /// that started with what the camera sent since its last keyframe goes
    /// through that first, faster than it happened.
    fn latest_of_now(&mut self) -> Option<gstreamer::Sample> {
        let sample = self.latest()?;
        if self.caught_up.is_none() {
            let time = sample.buffer()?.pts()?;
            let taken = self.progress.taken.load(Ordering::SeqCst);
            let now = self.progress.live.load(Ordering::SeqCst)
                && little_waits(&self.src)
                && time + BEHIND >= gstreamer::ClockTime::from_nseconds(taken);
            self.caught_up = now.then(Instant::now);
        }
        // What the decoder still held is gone through by then.
        let settled = self.caught_up.is_some_and(|at| at.elapsed() >= SETTLE);
        settled.then_some(sample)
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

/// Whether a decoder's input is down to its last pictures. Counted in
/// pictures: those of a quiet scene are so small that seconds of them are few
/// bytes.
fn little_waits(src: &gstreamer_app::AppSrc) -> bool {
    src.property::<u64>("current-level-buffers") <= 2
}

/// The feeder thread: the camera's pictures into the tile's decoder,
/// skipping to the next keyframe when the decoder is behind.
fn feed(
    subscription: Subscription,
    src: gstreamer_app::AppSrc,
    progress: &Progress,
    stop: &AtomicBool,
    camera_id: &str,
) {
    let mut feed = VideoFeed::new(src.clone());
    let (mut skipping, mut caught_up) = (false, false);
    while !stop.load(Ordering::SeqCst) {
        match subscription.recv(POLL) {
            Some(Delivery::Unit { unit, after_gap }) => {
                if unit.media != Media::Video {
                    continue;
                }
                let waiting = feed.backlog_bytes();
                caught_up |= progress.live.load(Ordering::SeqCst) && little_waits(&src);
                let most = if caught_up {
                    BACKLOG_BYTES
                } else {
                    START_BACKLOG_BYTES
                };
                if waiting > most {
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
                if super::now_unix_us().saturating_sub(unit.arrived_us) <= NOW_US {
                    progress.live.store(true, Ordering::SeqCst);
                }
            }
            Some(Delivery::Discontinuity { .. }) => feed.restart(),
            None if subscription.state().phase == Phase::Closed => break,
            None => {}
        }
    }
    tracing::debug!(cam_id = %camera_id, "Restreaming tile decoder stopped");
}

/// Where a tile's pictures come from.
#[derive(Debug, Clone)]
pub(crate) enum Pictures {
    /// Decoded already for something else, on the connection of this channel.
    Shared(Weak<decoded::Channel>),
    /// Decoded for the tile, from this stream of the camera.
    Own(&'static str),
}

/// A camera stream a combined stream shows, for Diagnostics.
#[derive(Debug, Clone)]
pub(crate) struct Use {
    pub name: String,
    pub kind: &'static str,
    pub camera_id: String,
    pub pictures: Pictures,
}

impl Counters {
    /// What the drawings take their pictures from now.
    pub(crate) fn uses(&self) -> Vec<Use> {
        let uses = self.uses.lock().unwrap_or_else(PoisonError::into_inner);
        uses.values().flatten().cloned().collect()
    }
}

/// One drawing's entry in [`Counters::uses`], gone with it.
pub(crate) struct UsesSlot {
    counters: Arc<Counters>,
    drawing: u64,
}

impl UsesSlot {
    pub fn new(counters: &Arc<Counters>) -> Self {
        Self {
            counters: Arc::clone(counters),
            drawing: counters.drawings.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Held only to put the list down: the reader waits for no drawing.
    pub fn set(&self, uses: Vec<Use>) {
        let mut all = self
            .counters
            .uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        all.insert(self.drawing, uses);
    }
}

impl Drop for UsesSlot {
    fn drop(&mut self) {
        self.counters
            .uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.drawing);
    }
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
    /// Whose picture that was.
    shared_from: Option<Weak<decoded::Channel>>,
    /// The widest shared picture used lately: pictures of a smaller stream
    /// shared at the same time are left alone.
    shared_width: u32,
    own: Option<OwnDecoder>,
    retry_at: Option<Instant>,
    /// Shown large, the small stream's pictures are too small for it.
    wants_main: bool,
    main: Option<OwnDecoder>,
    main_retry_at: Option<Instant>,
    /// When the main stream's decoder last gave a picture.
    last_main: Option<Instant>,
    /// It may not decode its camera and nothing shares pictures of it.
    unavailable: bool,
    picture: Option<Canvas>,
    scaler: Scaler,
    main_scaler: Scaler,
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
            shared_from: None,
            shared_width: 0,
            own: None,
            retry_at: None,
            wants_main: false,
            main: None,
            main_retry_at: None,
            last_main: None,
            unavailable: false,
            picture: None,
            scaler: Scaler::default(),
            main_scaler: Scaler::default(),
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
            self.small_again();
            self.receivers.clear();
            self.checked = None;
        }
        self.camera.clone_from(camera);
    }

    /// The view now draws another size at `fps`: it appears at its new
    /// place at once, with the picture it has until the next one.
    pub(crate) fn resize(&mut self, fps: u32) {
        self.place = Place::default();
        if fps != self.fps {
            self.fps = fps;
            self.own = None;
            self.small_again();
            self.receivers.clear();
            self.checked = None;
        }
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

    /// Whether it shows its camera's main stream, decoded for it, now.
    pub fn on_main(&self) -> bool {
        self.main.is_some() && self.last_main.is_some()
    }

    /// What it takes its pictures from now.
    pub(crate) fn pictures(&self, now: Instant) -> impl Iterator<Item = Pictures> {
        let shared = self
            .last_shared
            .is_some_and(|at| now.saturating_duration_since(at) < SHARED_FRESH);
        let shared = self.shared_from.clone().filter(|_| shared);
        let main = self.main.is_some().then_some(Pictures::Own(MAIN_STREAM));
        let sub = self.own.is_some().then_some(Pictures::Own(SUB_STREAM));
        [shared.map(Pictures::Shared), main, sub]
            .into_iter()
            .flatten()
    }

    /// Back to the small stream; its next picture replaces the main one's.
    fn small_again(&mut self) {
        self.wants_main = false;
        self.main = None;
        self.last_main = None;
        self.main_retry_at = None;
    }

    /// Show `picture`, made for `cell` from one `width` wide.
    fn take(&mut self, picture: Canvas, width: u32, large: bool) {
        // It had to be enlarged, by more than anyone would not notice.
        if large && picture.width() > width.saturating_add(width / 8) {
            self.wants_main = true;
        }
        self.picture = Some(picture);
    }

    /// The main stream of a tile shown large: started when it is wanted
    /// (`may_start`), its pictures shown once they are of now. Whether it
    /// tried to start.
    fn poll_main(&mut self, cell: Rect, now: Instant, may_start: bool) -> bool {
        let mut started = false;
        let due = self.main_retry_at.is_none_or(|at| now >= at);
        if self.main.is_none() && due && may_start {
            if self.inputs.decoding_blocked() || !self.inputs.can_open(&self.camera, MAIN_STREAM) {
                self.main_retry_at = Some(now + RETRY_AFTER);
            } else {
                started = true;
                match self.decode(MAIN_STREAM, cell) {
                    Ok(main) => self.main = Some(main),
                    Err(error) => {
                        tracing::debug!(cam_id = %self.camera.id, %error, "Restreaming tile keeps the sub stream");
                        self.main_retry_at = Some(now + RETRY_AFTER);
                    }
                }
            }
        }
        let Some(main) = &mut self.main else {
            return started;
        };
        main.fit(cell);
        if let Some(sample) = main.latest_of_now() {
            if let Some(picture) = self.main_scaler.picture(&sample, cell) {
                self.picture = Some(picture);
                self.last_main = Some(now);
            }
        }
        if let Some(problem) = main.problem() {
            tracing::debug!(cam_id = %self.camera.id, %problem, "Restreaming tile is back on the sub stream");
            self.main = None;
            self.main_retry_at = Some(now + RETRY_AFTER);
        }
        if self
            .last_main
            .is_some_and(|at| now.saturating_duration_since(at) >= LARGE_FRESH)
        {
            self.last_main = None;
        }
        started
    }

    /// Look for a new picture to show in `cell`: a shared one first, else
    /// from its own decoder, which it starts and stops as needed (starting
    /// one only when `may_start`; `true` when it tried to). `large`: it is
    /// shown large and may use the camera's main stream. Never waits.
    pub fn poll(
        &mut self,
        cell: Rect,
        large: Option<EnlargedStream>,
        now: Instant,
        may_start: bool,
    ) -> bool {
        let large = large == Some(EnlargedStream::Main)
            && self.camera.stream_url(SUB_STREAM).as_deref() != Some(self.camera.url.as_str());
        if !large {
            self.small_again();
        }
        let started = self.wants_main && self.poll_main(cell, now, may_start);
        self.poll_small(cell, large, now, may_start && !started) || started
    }

    /// The pictures of the small stream (or whatever is shared), shown
    /// unless the main stream's are.
    fn poll_small(&mut self, cell: Rect, large: bool, now: Instant, may_start: bool) -> bool {
        self.refresh_candidates(now);
        if let Some((picture, width)) = self.take_shared(cell, now) {
            if self.last_main.is_none() {
                self.take(picture, width, large);
            }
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
            let sample = if own.started.elapsed() < PATIENCE {
                own.latest_of_now()
            } else {
                own.latest()
            }
            .filter(|_| self.last_main.is_none());
            failed = own.problem();
            if let Some(sample) = sample {
                if let Some(picture) = self.scaler.picture(&sample, cell) {
                    self.take(picture, picture_width(&sample), large);
                }
            }
        }
        if let Some(problem) = failed {
            tracing::debug!(cam_id = %self.camera.id, %problem, "Restreaming tile decoder failed; trying again later");
            self.own = None;
            self.retry_at = Some(now + RETRY_AFTER);
        }
        started
    }

    fn decode(&self, stream: &'static str, cell: Rect) -> Result<OwnDecoder, String> {
        OwnDecoder::start(
            &self.camera,
            stream,
            self.inputs.as_ref(),
            cell,
            self.fps,
            &self.counters,
        )
    }

    fn start_own(&mut self, cell: Rect, now: Instant) {
        match self.decode(SUB_STREAM, cell) {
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
                // At the view's own rate: somebody watches it, and the wall
                // may show the camera much slower.
                let receiver = candidate.subscribe_at(self.fps);
                self.receivers.push((candidate, receiver));
            }
        }
    }

    /// A fresh shared picture, scaled for `cell`, and how wide it was, if one
    /// came. With both of the camera's streams shared, the larger one's.
    fn take_shared(&mut self, cell: Rect, now: Instant) -> Option<(Canvas, u32)> {
        if self
            .last_shared
            .is_none_or(|at| now.saturating_duration_since(at) >= SHARED_FRESH)
        {
            self.shared_width = 0;
        }
        let shown = self.last_main.is_none();
        let mut found: Option<(Canvas, u32)> = None;
        for (channel, receiver) in &mut self.receivers {
            let Some((frame, _stable)) = receiver.take() else {
                continue;
            };
            let width = picture_width(&frame.sample);
            if width < self.shared_width {
                continue;
            }
            // Under the main stream it only has to be there.
            let cell = if shown { cell } else { Rect::new(0, 0, 2, 2) };
            // Scaled now and the sample let go at once: holding a decoder's
            // picture could starve its buffer pool.
            if let Some(picture) = self.scaler.picture(&frame.sample, cell) {
                self.shared_width = width;
                self.shared_from = Some(Arc::downgrade(channel));
                found = Some((picture, width));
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
        fn cameras(&self) -> Option<Vec<CameraConfig>> {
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

    /// A picture of thin horizontal lines whose caps say `mode`.
    fn lined(format: &str, height: u32, mode: &str) -> gstreamer::Sample {
        let mut caps = striped(format, 640, height).caps().unwrap().to_owned();
        caps.make_mut().set("interlace-mode", mode);
        // The marks may make room for one more line of colour.
        let mut data = vec![128u8; VideoInfo::from_caps(&caps).unwrap().size()];
        for (row, line) in data[..640 * height as usize].chunks_mut(640).enumerate() {
            line.fill(if row % 5 < 2 { 235 } else { 16 });
        }
        gstreamer::Sample::builder()
            .buffer(&gstreamer::Buffer::from_slice(data))
            .caps(&caps)
            .build()
    }

    fn column(picture: &Canvas) -> Vec<u8> {
        (0..picture.height())
            .map(|y| picture.pixel(100, y).unwrap().y)
            .collect()
    }

    /// Doubled lines in the camera's clock (2026-12-28): a stream marked as
    /// possibly interlaced was shrunk by its odd and even lines apart.
    #[test]
    fn a_stream_marked_interlaced_is_shrunk_as_whole_pictures() {
        // 270: half of it is odd, where the marks lay the colours out apart.
        for (height, cell) in [
            (480, Rect::new(0, 0, 426, 320)),
            (270, Rect::new(0, 0, 400, 168)),
        ] {
            for format in ["NV12", "I420"] {
                let shrunk = |mode| {
                    let sample = lined(format, height, mode);
                    Scaler::default().smooth(&sample, cell)
                };
                let clean = column(&shrunk("progressive").unwrap());
                for mode in ["mixed", "interleaved"] {
                    let marked = shrunk(mode).unwrap();
                    assert_eq!(column(&marked), clean, "{format} {height} {mode}");
                    assert_eq!(marked.pixel(100, 90).unwrap().v, 128);
                }
            }
        }
    }

    /// The same in the tile's own decoder, which shrinks most pictures.
    #[test]
    fn a_tiles_decoder_shrinks_marked_pictures_whole() {
        let shrunk = |mode: &str, height: u32| {
            let sample = lined("I420", height, "progressive");
            let pipeline = crate::pipeline::builder::build(
                "appsrc name=src format=time ! videoconvert ! videoscale name=scale ! \
                 capsfilter name=size ! appsink name=sink sync=false",
            )
            .unwrap();
            let by_name = |name: &str| pipeline.by_name(name).unwrap();
            take_whole(&by_name("scale").static_pad("sink").unwrap());
            by_name("size").set_property("caps", size_caps((320, 180)));
            let src = by_name("src").downcast::<gstreamer_app::AppSrc>().unwrap();
            let mut caps = sample.caps().unwrap().to_owned();
            caps.make_mut().set("interlace-mode", mode);
            src.set_caps(Some(&caps));
            let sink = by_name("sink")
                .downcast::<gstreamer_app::AppSink>()
                .unwrap();
            pipeline.set_state(gstreamer::State::Playing).unwrap();
            let pull = || {
                let mut buffer = sample.buffer_owned().unwrap();
                buffer.make_mut().set_pts(gstreamer::ClockTime::ZERO);
                src.push_buffer(buffer).unwrap();
                let made = sink.try_pull_sample(gstreamer::ClockTime::from_seconds(5));
                let made = made.expect("no picture");
                let info = VideoInfo::from_caps(made.caps().unwrap()).unwrap();
                let whole = Rect::new(0, 0, info.width(), info.height());
                column(&scaled_picture(&made, whole).unwrap())
            };
            let first = pull();
            // Another tile size: still whole.
            by_name("size").set_property("caps", size_caps((420, 260)));
            let second = pull();
            pipeline.set_state(gstreamer::State::Null).unwrap();
            (first, second)
        };
        let clean = shrunk("progressive", 480);
        assert_ne!(clean.0.len(), clean.1.len());
        for mode in ["mixed", "interleaved"] {
            assert_eq!(shrunk(mode, 480), clean, "{mode}");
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
        gstreamer::init().unwrap();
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
            tile.poll(cell, None, Instant::now(), true);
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
    fn a_running_tile_asks_for_its_views_rate_and_a_closed_one_for_nothing() {
        let channel = Arc::new(Channel::default());
        let inputs = FakeInputs::new(vec![Arc::clone(&channel)]);
        let now = Instant::now();
        let tile = |fps| {
            Tile::new(
                CameraConfig::new("Gate", "rtsp://camera.invalid/main"),
                Arc::clone(&inputs) as Arc<dyn ViewInputs>,
                Arc::new(Counters::default()),
                fps,
                now,
            )
        };
        let (mut slow, mut fast) = (tile(10), tile(25));
        assert_eq!(channel.wanted_millifps(), 0);
        slow.poll(Rect::new(0, 0, 640, 360), None, now, true);
        assert_eq!(channel.wanted_millifps(), 10_000);
        fast.poll(Rect::new(0, 0, 640, 360), None, now, true);
        assert_eq!(channel.wanted_millifps(), 25_000);
        drop(fast);
        assert_eq!(channel.wanted_millifps(), 10_000);
        drop(slow);
        assert_eq!(channel.wanted_millifps(), 0, "the wall alone again");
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
        tile.poll(cell, None, start, true);
        tile.poll(cell, None, start + SHARED_GRACE / 2, true);
        assert_eq!(
            inputs.opened.load(Ordering::SeqCst),
            0,
            "waits for a shared picture"
        );
        tile.poll(cell, None, start + SHARED_GRACE, true);
        assert_eq!(
            inputs.opened.load(Ordering::SeqCst),
            1,
            "then opens the sub stream"
        );
        // It could not: tried again only after a while.
        assert!(!tile.decoding());
        tile.poll(
            cell,
            None,
            start + SHARED_GRACE + Duration::from_secs(1),
            true,
        );
        assert_eq!(inputs.opened.load(Ordering::SeqCst), 1);
        tile.poll(cell, None, start + SHARED_GRACE + RETRY_AFTER, true);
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
        fn cameras(&self) -> Option<Vec<CameraConfig>> {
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
            assert!(!tile.poll(cell, None, start + SHARED_GRACE, true));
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
        tile.poll(Rect::new(0, 0, 64, 36), None, now, true);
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
        tile.poll(Rect::new(0, 0, 64, 36), None, now + CANDIDATES_EVERY, true);
        assert!(tile.receivers.is_empty());
    }
}
