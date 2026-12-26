//! Independent open-source, one-picture snapshots. Cache encoded recording
//! keyframes without decoding; a request alone starts a short-lived decoder.
use crate::taps::KeyframeSink;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

pub const MAX_JPEG_BYTES: usize = 128 * 1024;
/// Longest an event waits for a keyframe at or after its start.
const KEYFRAME_WAIT: Duration = Duration::from_secs(4);
/// A plugin draws a picture some time after it arrives: the box is read this
/// long after the picture's time.
const DRAWING_DELAY_US: i64 = 800_000;
const MAX_KEYFRAME_BYTES: usize = 8 * 1024 * 1024;
const TAIL: &str = "videoconvert ! videoscale name=snapshot_scale ! video/x-raw,width=640,height=360,pixel-aspect-ratio=1/1 ! jpegenc quality=75 snapshot=true ! appsink name=snapshot_sink max-buffers=1 drop=true sync=false";
/// A decoded picture kept as it is, in square pixels and at most 1920 × 1080
/// (the shape kept), for an event picture to be drawn on or cropped
/// ([`crate::events::picture`]).
const FRAME_TAIL: &str = "videoconvert ! videoscale ! video/x-raw,format=RGB,pixel-aspect-ratio=1/1,width=[16,1920],height=[16,1080] ! appsink name=snapshot_sink max-buffers=1 drop=true sync=false";
/// A small decoded picture for picture health ([`SnapshotService::capture_passive`]):
/// `FRAME_TAIL` fitted within `{w}` × `{h}`, the shape kept.
const SMALL_FRAME_TAIL: &str = "videoconvert ! videoscale ! video/x-raw,format=RGB,pixel-aspect-ratio=1/1,width=[16,{w}],height=[16,{h}] ! appsink name=snapshot_sink max-buffers=1 drop=true sync=false";
/// Largest picture [`SnapshotService::capture_passive`] decodes to.
const MAX_SMALL_FRAME: (u32, u32) = (640, 360);
/// Longest [`SnapshotService::capture_passive`] waits for an open stream's keyframe.
const PASSIVE_KEYFRAME_WAIT: Duration = Duration::from_secs(2);
/// Longest it waits for the snapshots under way.
const SPARE_SLOT_WAIT: Duration = Duration::from_secs(5);
/// A better picture of an event (its highest score) is taken at most this
/// long after the scored picture; later, the moment has passed.
const BEST_AFTER_US: i64 = 2_500_000;
/// A better picture must score at least this much more than the last one.
const BEST_GAIN: f32 = 0.05;
/// At most this many better pictures for one event, at most one per
/// [`BEST_GAP`].
const MAX_RETAKES: u8 = 6;
const BEST_GAP: Duration = Duration::from_secs(2);
/// How often waiting better pictures are looked at.
const BEST_TICK: Duration = Duration::from_millis(500);
/// Pictures of events made at once.
const MAX_MAKING: usize = 2;
/// New events waiting for their first picture while [`MAX_MAKING`] others are
/// made; past it the oldest go without.
const MAX_WAITING: usize = 64;
/// A first picture that could not be made is tried again this many times…
const MAX_TRIES_AGAIN: u8 = 2;
/// …this long after the last try.
const TRY_AGAIN_AFTER: Duration = Duration::from_secs(2);
/// An event waiting longer goes without: the picture would show another
/// moment.
const MAX_WAIT: Duration = Duration::from_secs(30);
/// Events followed for a better picture at once.
const MAX_FOLLOWED: usize = 128;

/// A snapshot: a 640 × 360 JPEG, and the shape (width / height, as shown)
/// of the camera's picture in it. A picture of another shape is centred
/// between black bars.
#[derive(Debug)]
pub struct Picture {
    pub jpeg: Vec<u8>,
    pub aspect: Option<f64>,
}

/// What a snapshot decodes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// A finished [`Picture`] (`TAIL`).
    Jpeg,
    /// The decoded picture itself (`FRAME_TAIL`).
    Frame,
}

impl Output {
    fn tail(self) -> &'static str {
        match self {
            Self::Jpeg => TAIL,
            Self::Frame => FRAME_TAIL,
        }
    }
}

/// A decoded snapshot: a finished JPEG, or the picture to make one from.
#[derive(Debug)]
pub enum Decoded {
    Jpeg(Picture),
    Frame(image::RgbImage),
}

impl Decoded {
    /// The event picture to save, and what it shows: a finished JPEG as it
    /// is (its note added), a frame made as `style` says with `rect` (the
    /// object's box on this very picture). A frame that cannot be made so
    /// is saved whole. `box_elsewhere`: the event's box is of another moment.
    pub fn event_picture(
        self,
        rect: Option<[f32; 4]>,
        box_elsewhere: bool,
        style: crate::events::picture::Style,
    ) -> Result<(Vec<u8>, crate::events::picture::Note), String> {
        use crate::events::picture;
        match self {
            Self::Jpeg(made) => {
                let note = picture::Note {
                    aspect: made.aspect,
                    box_elsewhere,
                    ..picture::Note::default()
                };
                Ok((picture::with_note(made.jpeg, &note, MAX_JPEG_BYTES), note))
            }
            Self::Frame(frame) => {
                picture::render_noting(&frame, rect, box_elsewhere, style, MAX_JPEG_BYTES).or_else(
                    |_| {
                        let whole = picture::Style::default();
                        picture::render_noting(&frame, None, box_elsewhere, whole, MAX_JPEG_BYTES)
                    },
                )
            }
        }
    }
}

#[derive(Clone)]
struct Keyframe {
    caps: gstreamer::Caps,
    buffer: gstreamer::Buffer,
    seen: Instant,
}
pub struct SnapshotService {
    streams: Arc<crate::streams::StreamHubs>,
    cache: Mutex<HashMap<String, Keyframe>>,
    used: AtomicUsize,
    slots: Arc<tokio::sync::Semaphore>,
    /// One picture for picture health at a time ([`Self::capture_passive`]).
    /// Decoding it takes one of `slots` too, and only while both are free.
    passive: Arc<tokio::sync::Semaphore>,
}
impl Default for SnapshotService {
    fn default() -> Self {
        Self {
            streams: Arc::default(),
            cache: Mutex::default(),
            used: AtomicUsize::new(0),
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
            passive: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}
impl KeyframeSink for SnapshotService {
    fn record(&self, id: &str, caps: gstreamer::Caps, buffer: gstreamer::Buffer) {
        if buffer.size() > MAX_KEYFRAME_BYTES || buffer.size() == 0 {
            return;
        }
        if let Ok(mut cache) = self.cache.try_lock() {
            let bytes = buffer.size();
            if let Some(old) = cache.insert(
                id.to_owned(),
                Keyframe {
                    caps,
                    buffer,
                    seen: Instant::now(),
                },
            ) {
                self.used.fetch_sub(old.buffer.size(), Ordering::Relaxed);
            }
            self.used.fetch_add(bytes, Ordering::Relaxed);
            while self.used.load(Ordering::Relaxed) > 32 * 1024 * 1024 || cache.len() > 1024 {
                let oldest = cache
                    .iter()
                    .min_by_key(|(_, frame)| frame.seen)
                    .map(|(id, _)| id.clone());
                if let Some(old) = oldest.and_then(|id| cache.remove(&id)) {
                    self.used.fetch_sub(old.buffer.size(), Ordering::Relaxed);
                } else {
                    break;
                }
            }
        }
    }
    /// Forgets the camera's pictures under any of its masks too.
    fn forget(&self, id: &str) {
        if let Ok(mut cache) = self.cache.lock() {
            let cached: Vec<String> = cache
                .keys()
                .filter(|key| crate::streams::privacy::cache_id_of(key, id))
                .cloned()
                .collect();
            for key in cached {
                if let Some(old) = cache.remove(&key) {
                    self.used.fetch_sub(old.buffer.size(), Ordering::Relaxed);
                }
            }
        }
    }
}
/// Whether a picture of `camera` is taken from its shared connection. A
/// camera with privacy masks always is (only that connection masks it); one
/// whose source cannot be shared is not captured at all. A recorded USB
/// camera that connection encodes is too: its device takes one reader at a
/// time.
fn shared_capture(
    streams: &crate::streams::StreamHubs,
    camera: &nw_core::camera::CameraConfig,
) -> Result<bool, String> {
    if camera.is_masked() {
        return if crate::streams::shareable(camera) {
            Ok(true)
        } else {
            Err(crate::pipeline::UNMASKABLE_SOURCE.into())
        };
    }
    Ok(
        (crate::streams::enabled() && crate::pipeline::builder::shared_view_supported(&camera.url))
            || streams.encodes_capture(camera),
    )
}

impl SnapshotService {
    pub fn new(streams: Arc<crate::streams::StreamHubs>) -> Self {
        Self {
            streams,
            ..Self::default()
        }
    }
    fn latest(&self, id: &str) -> Option<Keyframe> {
        self.cache
            .lock()
            .ok()?
            .get(id)
            .filter(|f| f.seen.elapsed() < Duration::from_secs(10))
            .cloned()
    }
    pub async fn capture(&self, camera: nw_core::camera::CameraConfig) -> Result<Vec<u8>, String> {
        self.capture_picture(camera)
            .await
            .map(|picture| picture.jpeg)
    }

    /// [`Self::capture`] with where the camera's picture is in it.
    pub async fn capture_picture(
        &self,
        camera: nw_core::camera::CameraConfig,
    ) -> Result<Picture, String> {
        let shared = shared_capture(&self.streams, &camera)?;
        self.capture_from(camera, shared).await
    }

    async fn capture_from(
        &self,
        camera: nw_core::camera::CameraConfig,
        shared: bool,
    ) -> Result<Picture, String> {
        match self
            .capture_inner(camera, shared, None, Output::Jpeg)
            .await?
        {
            (Decoded::Jpeg(picture), _) => Ok(picture),
            (Decoded::Frame(_), _) => Err("Snapshot picture missing".into()),
        }
    }

    /// An event's picture: with `since_us`, the first one whose time is at or
    /// after it (µs since the Unix epoch, the picture clock of plugin
    /// drawings), with that time, however long ago the camera's last keyframe
    /// was; it waits a few seconds for it on an open stream. Without one in time (or without an open stream, or
    /// without `since_us`) it gives what [`Self::capture`] gives, with no
    /// time. Decoded to `output`.
    pub async fn capture_event(
        &self,
        camera: nw_core::camera::CameraConfig,
        since_us: Option<i64>,
        output: Output,
    ) -> Result<(Decoded, Option<i64>), String> {
        let shared = shared_capture(&self.streams, &camera)?;
        self.capture_inner(camera, shared, since_us, output).await
    }

    /// A small decoded picture of `camera`, at most `width` × `height` (the
    /// shape kept), from a stream that is already flowing: the recording's
    /// cached keyframe (at most 10 s old), else the keyframe of a shared
    /// connection that is already streaming. It never opens a connection or
    /// a device, and decodes only while both shared snapshot slots are free
    /// (no more than two pictures are ever decoded at once, and nobody's
    /// snapshot waits for a free slot because of it): `Ok(None)` when
    /// no such picture is there, or while another passive picture is being
    /// decoded. A masked camera gives only masked pictures (its masked
    /// connection, or the cache kept under its masks); one whose source
    /// cannot be masked is refused. For picture health
    /// ([`crate::picture_health`]).
    pub async fn capture_passive(
        &self,
        camera: nw_core::camera::CameraConfig,
        width: u32,
        height: u32,
    ) -> Result<Option<image::RgbImage>, String> {
        let shared = shared_capture(&self.streams, &camera)?;
        let Ok(permit) = self.passive.clone().try_acquire_owned() else {
            return Ok(None);
        };
        let cached = self.latest(&crate::streams::privacy::picture_cache_id(&camera));
        let streams = Arc::clone(&self.streams);
        let slots = Arc::clone(&self.slots);
        let tail = SMALL_FRAME_TAIL
            .replace("{w}", &width.clamp(16, MAX_SMALL_FRAME.0).to_string())
            .replace("{h}", &height.clamp(16, MAX_SMALL_FRAME.1).to_string());
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let keyframe = match cached {
                Some(keyframe) => keyframe,
                None if shared => match streams.open_keyframe(&camera, PASSIVE_KEYFRAME_WAIT) {
                    Some((caps, buffer)) => Keyframe {
                        caps,
                        buffer,
                        seen: Instant::now(),
                    },
                    None => return Ok(None),
                },
                None => return Ok(None),
            };
            let Some(_slot) = spare_slot(&slots) else {
                return Ok(None);
            };
            match decode_keyframe_with(&keyframe, &tail, Output::Frame)? {
                Decoded::Frame(frame) => Ok(Some(frame)),
                Decoded::Jpeg(_) => Err("Snapshot picture missing".to_owned()),
            }
        })
        .await
        .map_err(|_| "Snapshot worker stopped".to_owned())?
    }

    /// The first picture of an open stream of `camera` whose time is from
    /// `from_us` to `until_us`, with that time; `Ok(None)` when there is none
    /// (the stream is not open, or no such picture came in time).
    /// Never opens a connection, never another picture: the better picture
    /// of an event, near its best-scored moment.
    pub async fn capture_between(
        &self,
        camera: nw_core::camera::CameraConfig,
        from_us: i64,
        until_us: i64,
        output: Output,
    ) -> Result<Option<(Decoded, i64)>, String> {
        if !shared_capture(&self.streams, &camera)? {
            return Ok(None);
        }
        let wait = until_us.saturating_sub(crate::events::now_ms().saturating_mul(1000));
        if wait <= 0 {
            return Ok(None);
        }
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| "Snapshot workers are busy; try again".to_owned())?;
        let streams = Arc::clone(&self.streams);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let wait = Duration::from_micros(wait as u64).min(KEYFRAME_WAIT);
            let Some(found) = streams.pictures_to(&camera, from_us, wait) else {
                return Ok(None);
            };
            if found.time_us > until_us {
                return Ok(None);
            }
            decode_last(&found, output).map(|decoded| Some((decoded, found.time_us)))
        })
        .await
        .map_err(|_| "Snapshot worker stopped".to_owned())?
    }

    async fn capture_inner(
        &self,
        camera: nw_core::camera::CameraConfig,
        shared: bool,
        since_us: Option<i64>,
        output: Output,
    ) -> Result<(Decoded, Option<i64>), String> {
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| "Snapshot workers are busy; try again".to_owned())?;
        let frame = self.latest(&crate::streams::privacy::picture_cache_id(&camera));
        let streams = Arc::clone(&self.streams);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if let Some(min_us) = since_us.filter(|_| shared) {
                if let Some(found) = streams.pictures_to(&camera, min_us, KEYFRAME_WAIT) {
                    match decode_last(&found, output) {
                        Ok(picture) => return Ok((picture, Some(found.time_us))),
                        Err(error) => tracing::debug!(
                            cam_id = %camera.id, pictures = found.buffers.len(), %error,
                            "Event picture: its moment could not be decoded"
                        ),
                    }
                    // The next keyframe is a later moment, but a known one.
                    if let Some((caps, buffer, time_us)) =
                        streams.keyframe_since(&camera, min_us, KEYFRAME_WAIT)
                    {
                        let picked = Keyframe {
                            caps,
                            buffer,
                            seen: Instant::now(),
                        };
                        if let Ok(picture) = decode_keyframe(&picked, output) {
                            return Ok((picture, Some(time_us)));
                        }
                    }
                }
            }
            if let Some(frame) = frame {
                if let Ok(picture) = decode_keyframe(&frame, output) {
                    return Ok((picture, None));
                }
            }
            if shared {
                return decode_keyframe(&shared_keyframe(&streams, &camera)?, output)
                    .map(|picture| (picture, None));
            }
            let pipeline =
                crate::pipeline::builder::build(&stream_snapshot_pipeline(&camera, output))
                    .map_err(|_| "The snapshot stream could not be opened".to_owned())?;
            take_output(&pipeline, output).map(|picture| (picture, None))
        })
        .await
        .map_err(|_| "Snapshot worker stopped".to_owned())?
    }
}

fn shared_keyframe(
    streams: &crate::streams::StreamHubs,
    camera: &nw_core::camera::CameraConfig,
) -> Result<Keyframe, String> {
    use crate::streams::{Delivery, SubscriberPolicy, Unit};
    // A stream already connected gives its cached keyframe at once: never
    // connect to the camera's main stream only for a picture (a thumbnail is
    // small) while its sub stream is open.
    if let Some((caps, buffer)) = streams.open_keyframe(camera, Duration::from_secs(2)) {
        return Ok(Keyframe {
            caps,
            buffer,
            seen: Instant::now(),
        });
    }
    let subscription = streams.subscribe(camera, SubscriberPolicy::snapshot(), None)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(Delivery::Unit { unit, .. }) =
            subscription.recv(deadline.saturating_duration_since(Instant::now()))
        {
            if unit.keyframe() {
                return Ok(Keyframe {
                    caps: unit.caps,
                    buffer: unit.buffer,
                    seen: Instant::now(),
                });
            }
        }
        if subscription.state().phase == crate::streams::Phase::Closed {
            break;
        }
    }
    Err("No snapshot keyframe arrived within five seconds".into())
}

/// One picture straight from the camera's stream. A stream joined between
/// keyframes would otherwise decode to a grey smear (`avdec_*` outputs
/// pictures whose reference frames it never saw): only keyframes reach the
/// decoder, so the first picture is a whole one.
fn stream_snapshot_pipeline(camera: &nw_core::camera::CameraConfig, output: Output) -> String {
    let source = crate::pipeline::builder::select_pipeline(
        camera,
        crate::pipeline::hwaccel::HwAccelKind::Software,
    );
    let prefix = source
        .split("appsink name=frame_sink")
        .next()
        .unwrap_or("")
        .replace("video/x-raw,format=RGB", "video/x-raw")
        .replace(
            "application/x-rtp,media=video ! decodebin",
            "application/x-rtp,media=video ! parsebin ! \
             identity drop-buffer-flags=delta-unit silent=true ! decodebin",
        );
    format!("{prefix}{}", output.tail())
}

/// Keep the cloud's keyframes (thumbnails) and local snapshots independent, with no decoder
/// or file I/O on recording's streaming thread.
pub struct KeyframeFanout {
    pub local: Arc<SnapshotService>,
    pub cloud: Option<Arc<dyn KeyframeSink>>,
}
impl KeyframeSink for KeyframeFanout {
    fn record(&self, id: &str, caps: gstreamer::Caps, buffer: gstreamer::Buffer) {
        self.local.record(id, caps.clone(), buffer.clone());
        if let Some(cloud) = &self.cloud {
            cloud.record(id, caps, buffer);
        }
    }
    fn forget(&self, id: &str) {
        self.local.forget(id);
        if let Some(cloud) = &self.cloud {
            cloud.forget(id);
        }
    }
}

/// One of the two snapshot slots, once both are free; none when snapshots
/// keep them busy for [`SPARE_SLOT_WAIT`]. Blocking.
fn spare_slot(slots: &Arc<tokio::sync::Semaphore>) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let deadline = Instant::now() + SPARE_SLOT_WAIT;
    loop {
        if slots.available_permits() >= 2 {
            if let Ok(slot) = Arc::clone(slots).try_acquire_owned() {
                return Some(slot);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn decode_keyframe(frame: &Keyframe, output: Output) -> Result<Decoded, String> {
    decode_last_of(&frame.caps, std::slice::from_ref(&frame.buffer), output)
}

/// [`decode_keyframe`] through `tail`, which ends as `output`'s does.
fn decode_keyframe_with(frame: &Keyframe, tail: &str, output: Output) -> Result<Decoded, String> {
    decode_through(
        &frame.caps,
        std::slice::from_ref(&frame.buffer),
        tail,
        output,
    )
}

/// The last of `pictures`: the others are decoded only for it.
fn decode_last(pictures: &crate::streams::PicturesTo, output: Output) -> Result<Decoded, String> {
    decode_last_of(&pictures.caps, &pictures.buffers, output)
}

fn decode_last_of(
    caps: &gstreamer::Caps,
    buffers: &[gstreamer::Buffer],
    output: Output,
) -> Result<Decoded, String> {
    decode_through(caps, buffers, output.tail(), output)
}

fn decode_through(
    caps: &gstreamer::Caps,
    buffers: &[gstreamer::Buffer],
    tail: &str,
    output: Output,
) -> Result<Decoded, String> {
    let pipeline = crate::pipeline::builder::build(&format!(
        "appsrc name=snapshot_source format=time ! decodebin \
         ! identity name=snapshot_gate silent=true ! {tail}"
    ))
    .map_err(|_| "Snapshot decoder unavailable".to_owned())?;
    let _guard = StopPipeline(pipeline.clone());
    let source = pipeline
        .by_name("snapshot_source")
        .ok_or("Snapshot source missing")?
        .downcast::<gstreamer_app::AppSrc>()
        .map_err(|_| "Invalid snapshot source")?;
    source.set_caps(Some(caps));
    // From zero on, a camera's timestamps being whatever they are; without
    // them, in order.
    let first = buffers.first().and_then(|buffer| buffer.pts());
    let time_of = |at: usize, buffer: &gstreamer::Buffer| match (first, buffer.pts()) {
        (Some(first), Some(pts)) => pts.saturating_sub(first),
        _ => gstreamer::ClockTime::from_mseconds(40 * at as u64),
    };
    let last = buffers
        .last()
        .map(|buffer| time_of(buffers.len() - 1, buffer))
        .ok_or("Snapshot picture missing")?;
    if buffers.len() > 1 {
        // Pictures before the last go no further than the decoder.
        let from = last.saturating_sub(gstreamer::ClockTime::from_mseconds(1));
        pipeline
            .by_name("snapshot_gate")
            .and_then(|gate| gate.static_pad("sink"))
            .ok_or("Snapshot output missing")?
            .add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
                match info.buffer().and_then(|buffer| buffer.pts()) {
                    Some(pts) if pts < from => gstreamer::PadProbeReturn::Drop,
                    _ => gstreamer::PadProbeReturn::Ok,
                }
            });
    }
    for (at, buffer) in buffers.iter().enumerate() {
        // The media itself is shared, not copied.
        let mut buffer = buffer.copy();
        let time = time_of(at, &buffer);
        let buffer_mut = buffer.make_mut();
        buffer_mut.set_pts(time);
        buffer_mut.set_dts(gstreamer::ClockTime::NONE);
        if at == 0 {
            buffer_mut.set_dts(gstreamer::ClockTime::ZERO);
        }
        source
            .push_buffer(buffer)
            .map_err(|_| "Snapshot input failed")?;
    }
    source
        .end_of_stream()
        .map_err(|_| "Snapshot input failed")?;
    take_output(&pipeline, output)
}

fn take_output(pipeline: &gstreamer::Pipeline, output: Output) -> Result<Decoded, String> {
    match output {
        Output::Jpeg => take_picture(pipeline).map(Decoded::Jpeg),
        Output::Frame => take_frame(pipeline).map(Decoded::Frame),
    }
}

/// The decoded RGB picture a `FRAME_TAIL` pipeline gives.
fn take_frame(pipeline: &gstreamer::Pipeline) -> Result<image::RgbImage, String> {
    use gstreamer_video::prelude::VideoFrameExt;
    let _guard = StopPipeline(pipeline.clone());
    let sink = pipeline
        .by_name("snapshot_sink")
        .ok_or("Snapshot output missing")?
        .downcast::<gstreamer_app::AppSink>()
        .map_err(|_| "Invalid snapshot output")?;
    crate::pipeline::hwaccel::software_only_in(pipeline.upcast_ref());
    pipeline
        .set_state(gstreamer::State::Playing)
        .map_err(|_| "Snapshot stream failed")?;
    let sample = sink
        .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
        .ok_or("No snapshot picture arrived within five seconds")?;
    let info = sample
        .caps()
        .and_then(|caps| gstreamer_video::VideoInfo::from_caps(caps).ok())
        .filter(|info| info.format() == gstreamer_video::VideoFormat::Rgb)
        .ok_or("Snapshot picture unreadable")?;
    let frame = gstreamer_video::VideoFrame::from_buffer_readable(
        sample.buffer_owned().ok_or("Snapshot picture missing")?,
        &info,
    )
    .map_err(|_| "Snapshot picture unreadable")?;
    let (width, height) = (info.width() as usize, info.height() as usize);
    let stride = frame
        .plane_stride()
        .first()
        .and_then(|stride| usize::try_from(*stride).ok())
        .ok_or("Snapshot picture unreadable")?;
    let data = frame
        .plane_data(0)
        .map_err(|_| "Snapshot picture unreadable")?;
    if width == 0
        || height == 0
        || stride < width * 3
        || data.len() < stride * (height - 1) + width * 3
    {
        return Err("Snapshot picture unreadable".into());
    }
    let mut pixels = Vec::with_capacity(width * height * 3);
    for row in data.chunks(stride).take(height) {
        pixels.extend_from_slice(row.get(..width * 3).ok_or("Snapshot picture unreadable")?);
    }
    image::RgbImage::from_raw(info.width(), info.height(), pixels)
        .ok_or_else(|| "Snapshot picture unreadable".to_owned())
}
struct StopPipeline(gstreamer::Pipeline);
impl Drop for StopPipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gstreamer::State::Null);
    }
}
fn take_picture(pipeline: &gstreamer::Pipeline) -> Result<Picture, String> {
    let _guard = StopPipeline(pipeline.clone());
    let sink = pipeline
        .by_name("snapshot_sink")
        .ok_or("Snapshot output missing")?
        .downcast::<gstreamer_app::AppSink>()
        .map_err(|_| "Invalid snapshot output")?;
    crate::pipeline::hwaccel::software_only_in(pipeline.upcast_ref());
    pipeline
        .set_state(gstreamer::State::Playing)
        .map_err(|_| "Snapshot stream failed")?;
    let sample = sink
        .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
        .ok_or("No snapshot picture arrived within five seconds")?;
    let data = sample
        .buffer()
        .ok_or("Snapshot picture missing")?
        .map_readable()
        .map_err(|_| "Snapshot picture unreadable")?;
    if data.len() > MAX_JPEG_BYTES || !data.as_slice().starts_with(&[255, 216]) {
        return Err("Snapshot picture is too large or invalid".into());
    }
    // The decoded picture's shape as shown (its pixels need not be square).
    let aspect = pipeline
        .by_name("snapshot_scale")
        .and_then(|scale| scale.static_pad("sink"))
        .and_then(|pad| pad.current_caps())
        .and_then(|caps| gstreamer_video::VideoInfo::from_caps(&caps).ok())
        .filter(|info| info.width() > 0 && info.height() > 0 && info.par().denom() > 0)
        .map(|info| {
            f64::from(info.width()) * f64::from(info.par().numer())
                / (f64::from(info.height()) * f64::from(info.par().denom()))
        });
    Ok(Picture {
        jpeg: data.as_slice().to_vec(),
        aspect,
    })
}

pub fn thumbnail_path(relative: &str) -> Result<PathBuf, String> {
    picture_in(&crate::events::events_dir(), relative)
}

/// The event picture `relative` names in `root`: `<day>/<id>.jpg`, or
/// `<id>.jpg` as saved until 2026-12-15. Anything else is refused.
pub fn picture_in(root: &std::path::Path, relative: &str) -> Result<PathBuf, String> {
    let (day, file) = match relative.split_once('/') {
        Some((day, file)) => (Some(day), file),
        None => (None, relative),
    };
    if day.is_some_and(|day| !crate::pipeline::builder::is_date_stamp(day)) {
        return Err("Invalid event picture path".into());
    }
    let id = file
        .strip_suffix(".jpg")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| "Invalid event picture path".to_owned())?;
    let name = format!("{id}.jpg");
    if file != name {
        return Err("Invalid event picture path".into());
    }
    Ok(match day {
        Some(day) => root.join(day).join(name),
        None => root.join(name),
    })
}

/// An event followed for its picture by [`run`].
#[derive(Debug, Clone)]
struct Followed {
    event: nw_core::event::EventRecord,
    /// A picture of it is being made now.
    busy: bool,
    /// It has a saved picture.
    saved: bool,
    /// The saved picture's own time, when known (a keyframe of an open
    /// stream).
    picture_us: Option<i64>,
    /// The score the saved picture was taken for.
    score: f32,
    /// The saved picture has the event's box.
    boxed: bool,
    retakes: u8,
    /// When a picture of it was last asked for or made.
    last: Instant,
    /// When it ended.
    ended: Option<Instant>,
}

impl Followed {
    fn new(event: nw_core::event::EventRecord) -> Self {
        Self {
            score: event.score.unwrap_or(0.0),
            event,
            busy: true,
            saved: false,
            picture_us: None,
            boxed: false,
            retakes: 0,
            last: Instant::now(),
            ended: None,
        }
    }

    /// Still worth following: open (a better picture may come), just ended
    /// (one may still be taken), or a picture of it is being made.
    fn followed(&self) -> bool {
        let open = self.ended.is_none() && self.retakes < MAX_RETAKES;
        let just_ended = self
            .ended
            .is_some_and(|ended| ended.elapsed() < Duration::from_micros(BEST_AFTER_US as u64));
        let making = self.busy && self.last.elapsed() < Duration::from_secs(60);
        open || just_ended || making
    }
}

/// A new event waiting for its first picture, or having it made.
#[derive(Debug)]
struct Waiting {
    event: nw_core::event::EventRecord,
    since: Instant,
    /// Not tried before this.
    due: Instant,
    tried_again: u8,
}

/// The new events waiting for their first picture, oldest first.
#[derive(Debug, Default)]
struct WaitingLine(std::collections::VecDeque<Waiting>);

impl WaitingLine {
    fn add(&mut self, event: nw_core::event::EventRecord, now: Instant) {
        self.push(Waiting {
            event,
            since: now,
            due: now,
            tried_again: 0,
        });
    }

    /// Wait again after a try that made no picture; `false` when it has had
    /// its tries.
    fn again(&mut self, mut waiting: Waiting, now: Instant) -> bool {
        if waiting.tried_again >= MAX_TRIES_AGAIN {
            return false;
        }
        waiting.tried_again += 1;
        waiting.due = now + TRY_AGAIN_AFTER;
        self.push(waiting);
        true
    }

    fn push(&mut self, waiting: Waiting) {
        self.0.push_back(waiting);
        while self.0.len() > MAX_WAITING {
            if let Some(dropped) = self.0.pop_front() {
                tracing::debug!(id = dropped.event.id, "Event picture: too many waiting");
            }
        }
    }

    /// The next event to make a picture of now, if one is due.
    fn next(&mut self, now: Instant) -> Option<Waiting> {
        self.0.retain(|waiting| {
            let in_time = now.saturating_duration_since(waiting.since) < MAX_WAIT;
            if !in_time {
                tracing::debug!(id = waiting.event.id, "Event picture: waited too long");
            }
            in_time
        });
        let at = self.0.iter().position(|waiting| waiting.due <= now)?;
        self.0.remove(at)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The better-scored picture event `followed` should be taken again for
/// now, if any: one noted later than its picture, scoring at least
/// [`BEST_GAIN`] more, while a keyframe near it can still be had, at most
/// [`MAX_RETAKES`] times and one per [`BEST_GAP`].
fn better_picture(
    followed: &Followed,
    best: Option<crate::events::ScoredPicture>,
    now_us: i64,
) -> Option<crate::events::ScoredPicture> {
    let best = best?;
    let due = followed.saved
        && !followed.busy
        && followed.retakes < MAX_RETAKES
        && followed.last.elapsed() >= BEST_GAP
        && best.score >= followed.score + BEST_GAIN
        && followed.picture_us.is_none_or(|picture| {
            best.time_us > picture + crate::plugin_host::event_box::TOLERANCE_US
        })
        && now_us < best.time_us + BEST_AFTER_US;
    due.then_some(best)
}

/// How one picture of an event turned out.
struct Made {
    id: i64,
    /// Saved: its time, the score it was taken for and whether it has the
    /// event's box. `None`: nothing new was saved.
    saved: Option<(Option<i64>, f32, bool)>,
}

/// What making an event's picture needs.
#[derive(Clone)]
struct Makers {
    pictures: Arc<SnapshotService>,
    hub: Arc<crate::events::EventHub>,
    db: Arc<std::sync::Mutex<rusqlite::Connection>>,
    plugins: Arc<crate::plugin_host::PluginHost>,
    style: crate::events::picture::Style,
}

impl Makers {
    fn of(state: &crate::app_state::AppState) -> Self {
        Self {
            pictures: Arc::clone(&state.snapshots),
            hub: Arc::clone(&state.events),
            db: Arc::clone(&state.db),
            plugins: Arc::clone(&state.plugins),
            style: crate::events::picture::Style::of(&state.config.events),
        }
    }

    /// The box on the picture of `picture_us` of a plugin's `event`: the
    /// drawing of that very picture, once the plugin has drawn it.
    async fn box_on(
        &self,
        event: &nw_core::event::EventRecord,
        picture_us: i64,
        reference: Option<[f32; 4]>,
    ) -> Option<[f32; 4]> {
        let wait = (picture_us + DRAWING_DELAY_US - crate::events::now_ms() * 1000).max(0);
        tokio::time::sleep(Duration::from_micros(wait as u64)).await;
        let history = self.plugins.overlays.history.clone()?;
        let servers = event
            .topic
            .as_deref()
            .map(|topic| {
                let mut servers = self.plugins.servers_of_manifest(topic);
                servers.push(topic.to_owned());
                servers
            })
            .unwrap_or_default();
        let camera_id = event.camera_id.clone()?;
        let label = event.detail.clone();
        tokio::task::spawn_blocking(move || {
            crate::plugin_host::event_box::lookup(
                &history,
                &camera_id,
                &servers,
                picture_us,
                label.as_deref(),
                reference,
            )
        })
        .await
        .ok()
        .flatten()
    }

    /// Save `jpeg` as the picture `relative` (whole or not at all).
    async fn save(relative: &str, jpeg: Vec<u8>) -> bool {
        let Ok(path) = thumbnail_path(relative) else {
            return false;
        };
        let saved = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let temporary = path.with_extension("jpg.part");
            std::fs::write(&temporary, jpeg)?;
            std::fs::rename(temporary, path)
        })
        .await;
        matches!(saved, Ok(Ok(())))
    }

    /// Give event `id` its picture `relative`, and `rect` as its box when
    /// there is one: in the hub while it is open, else where it is stored
    /// (and tell the apps it changed).
    async fn attach(&self, id: i64, relative: String, rect: Option<[f32; 4]>) {
        let updated = self.hub.update(id, |event| {
            event.thumbnail = Some(relative.clone());
            if rect.is_some() {
                event.bbox = rect;
            }
        });
        if updated.is_some() {
            return;
        }
        let hub = Arc::clone(&self.hub);
        let db = Arc::clone(&self.db);
        let stored = tokio::task::spawn_blocking(move || {
            hub.flush();
            let conn = db.lock().ok()?;
            let _ = conn.execute(
                "UPDATE events SET thumbnail=?1 WHERE id=?2",
                rusqlite::params![relative, id],
            );
            if let Some(rect) = rect {
                if let Ok(json) = serde_json::to_string(&rect) {
                    let _ = conn.execute(
                        "UPDATE events SET bbox=?1 WHERE id=?2",
                        rusqlite::params![json, id],
                    );
                }
            }
            crate::events::store::get(&conn, id).ok().flatten()
        })
        .await
        .ok()
        .flatten();
        if let Some(record) = stored {
            self.hub.changed(record);
        }
    }

    /// Whether the box `event` started with is of another moment than its
    /// picture of `picture_us` (`None`: not known), which then has none.
    fn box_elsewhere(event: &nw_core::event::EventRecord, picture_us: Option<i64>) -> bool {
        let start_us = event.start_ms.saturating_mul(1000);
        picture_us.is_none_or(|picture| {
            picture.abs_diff(start_us) > crate::plugin_host::event_box::TOLERANCE_US as u64
        })
    }

    /// The picture of a new event. A plugin's event: the first picture at
    /// or after its start, and its box the drawing of that picture.
    async fn first(
        self,
        camera: nw_core::camera::CameraConfig,
        event: nw_core::event::EventRecord,
    ) -> Made {
        let id = event.id;
        let nothing = Made { id, saved: None };
        let from_plugin = event.source == nw_core::event::EventSource::Plugin;
        // Only a plugin's box is known on the very picture: other events'
        // pictures are made as always.
        let output = if from_plugin && !self.style.plain() {
            Output::Frame
        } else {
            Output::Jpeg
        };
        let since = from_plugin.then(|| event.start_ms.saturating_mul(1000));
        let Ok((decoded, picture_us)) = self.pictures.capture_event(camera, since, output).await
        else {
            return nothing;
        };
        let relative = crate::events::picture_name(id, event.start_ms);
        let rect = match (picture_us, from_plugin) {
            (Some(picture_us), true) => {
                let reference = self.hub.open_event(id).and_then(|open| open.bbox);
                self.box_on(&event, picture_us, reference).await
            }
            _ => None,
        };
        let elsewhere = rect.is_none() && Self::box_elsewhere(&event, picture_us);
        let made = tokio::task::spawn_blocking({
            let style = self.style;
            move || decoded.event_picture(rect, elsewhere, style)
        })
        .await;
        let Ok(Ok((jpeg, _))) = made else {
            return nothing;
        };
        if !Self::save(&relative, jpeg).await {
            return nothing;
        }
        self.attach(id, relative, rect).await;
        Made {
            id,
            saved: Some((picture_us, event.score.unwrap_or(0.0), rect.is_some())),
        }
    }

    /// A better picture of an event that has one: the one of its best-scored
    /// moment, `best`. Kept only when it has the event's box, or
    /// when the picture it replaces had none either.
    async fn better(
        self,
        camera: nw_core::camera::CameraConfig,
        followed: Followed,
        best: crate::events::ScoredPicture,
    ) -> Made {
        let event = followed.event;
        let id = event.id;
        let nothing = Made { id, saved: None };
        let output = if self.style.plain() {
            Output::Jpeg
        } else {
            Output::Frame
        };
        let taken = self
            .pictures
            .capture_between(camera, best.time_us, best.time_us + BEST_AFTER_US, output)
            .await;
        let Ok(Some((decoded, picture_us))) = taken else {
            return nothing;
        };
        let reference = best
            .bbox
            .or_else(|| self.hub.open_event(id).and_then(|open| open.bbox));
        let rect = self.box_on(&event, picture_us, reference).await;
        if rect.is_none() && followed.boxed {
            return nothing;
        }
        let elsewhere = rect.is_none() && Self::box_elsewhere(&event, Some(picture_us));
        let made = tokio::task::spawn_blocking({
            let style = self.style;
            move || decoded.event_picture(rect, elsewhere, style)
        })
        .await;
        let Ok(Ok((jpeg, _))) = made else {
            return nothing;
        };
        let relative = crate::events::picture_name(id, event.start_ms);
        if !Self::save(&relative, jpeg).await {
            return nothing;
        }
        tracing::debug!(id, score = best.score, "Event picture: a better-scored one");
        self.attach(id, relative, rect).await;
        Made {
            id,
            saved: Some((Some(picture_us), best.score, rect.is_some())),
        }
    }
}

/// Event pictures. Only two image requests can be active; event producers
/// never wait for them. A new event's picture comes first: while two are
/// being made it waits its turn ([`WaitingLine`]), and one that failed is
/// tried again. A better one (a higher score its plugin reported on a later
/// picture) is taken only while nothing else is being made or waits.
pub async fn run(
    state: Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    use nw_core::event::EventPhase;
    let hub = Arc::clone(&state.read().await.events);
    let mut notices = hub.subscribe();
    let mut tasks: tokio::task::JoinSet<Made> = tokio::task::JoinSet::new();
    let mut followed: std::collections::BTreeMap<i64, Followed> = Default::default();
    let mut waiting = WaitingLine::default();
    // First pictures being made now.
    let mut making: HashMap<i64, Waiting> = HashMap::new();
    let mut tick = tokio::time::interval(BEST_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let mut look_at: Vec<i64> = Vec::new();
        tokio::select! {
            _ = shutdown.recv() => break,
            joined = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Ok(made)) = joined {
                    let mut again = false;
                    if let (Some(first), None) = (making.remove(&made.id), &made.saved) {
                        again = waiting.again(first, Instant::now());
                        if !again {
                            tracing::debug!(id = made.id, "Event picture: none could be made");
                        }
                    }
                    // One tried again stays busy.
                    if let Some(entry) = followed.get_mut(&made.id).filter(|_| !again) {
                        entry.busy = false;
                        entry.last = Instant::now();
                        if let Some((picture_us, score, boxed)) = made.saved {
                            if entry.saved {
                                entry.retakes += 1;
                            }
                            entry.saved = true;
                            entry.picture_us = picture_us;
                            entry.score = score;
                            entry.boxed = boxed;
                        }
                    }
                }
                // A task that stopped leaves its event busy: it ages out.
                if tasks.is_empty() {
                    making.clear();
                }
            },
            _ = tick.tick(), if !followed.is_empty() || !waiting.is_empty() => {
                look_at = followed.keys().copied().collect();
            },
            notice = notices.recv() => {
                let notice = match notice { Ok(notice) => notice, Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue, Err(_) => break };
                let id = notice.event.id;
                if notice.phase != EventPhase::Start {
                    if let Some(entry) = followed.get_mut(&id) {
                        if notice.phase == EventPhase::End {
                            entry.ended.get_or_insert_with(Instant::now);
                        }
                        look_at.push(id);
                    }
                    // Not followed: an event of another source, or one whose
                    // first picture was not made.
                } else if notice.event.kind.is_activity() && notice.event.camera_id.is_some() {
                    waiting.add(notice.event, Instant::now());
                }
            }
        }
        // First pictures, as many at once as may be made.
        while tasks.len() < MAX_MAKING {
            let Some(next) = waiting.next(Instant::now()) else {
                break;
            };
            let (camera, makers) = {
                let state = state.read().await;
                (
                    state
                        .config
                        .cameras
                        .iter()
                        .find(|c| Some(c.id.as_str()) == next.event.camera_id.as_deref())
                        .cloned(),
                    Makers::of(&state),
                )
            };
            let Some(camera) = camera else {
                continue;
            };
            let id = next.event.id;
            if next.event.source == nw_core::event::EventSource::Plugin {
                match followed.get_mut(&id) {
                    Some(entry) => entry.last = Instant::now(),
                    None => {
                        let mut entry = Followed::new(next.event.clone());
                        // It may have ended while it waited.
                        if hub.open_event(id).is_none() {
                            entry.ended = Some(Instant::now());
                        }
                        followed.insert(id, entry);
                    }
                }
            }
            tasks.spawn(makers.first(camera, next.event.clone()));
            making.insert(id, next);
        }
        // Better pictures, while no other picture is being made or waits.
        let now_us = crate::events::now_ms().saturating_mul(1000);
        for id in look_at {
            if !tasks.is_empty() || !waiting.is_empty() {
                break;
            }
            let Some(entry) = followed.get(&id) else {
                continue;
            };
            let Some(best) = better_picture(entry, hub.scored_picture(id), now_us) else {
                continue;
            };
            let (camera, makers) = {
                let state = state.read().await;
                (
                    state
                        .config
                        .cameras
                        .iter()
                        .find(|c| Some(c.id.as_str()) == entry.event.camera_id.as_deref())
                        .cloned(),
                    Makers::of(&state),
                )
            };
            let Some(camera) = camera else {
                continue;
            };
            let entry = entry.clone();
            if let Some(follow) = followed.get_mut(&id) {
                follow.busy = true;
                follow.last = Instant::now();
            }
            tasks.spawn(makers.better(camera, entry, best));
        }
        // Forget events whose moment for a better picture has passed.
        followed.retain(|_, entry| entry.followed());
        while followed.len() > MAX_FOLLOWED {
            followed.pop_first();
        }
    }
    tasks.abort_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taps::KeyframeSink;

    /// Tests that point event pictures at a private data directory run one at a time.
    static DATA_HOME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn followed(picture_us: Option<i64>, score: f32) -> Followed {
        let event: nw_core::event::EventRecord = serde_json::from_value(serde_json::json!({
            "id": 1, "camera_id": "c", "kind": "object", "source": "plugin",
            "start_ms": 0, "end_ms": null
        }))
        .unwrap();
        let mut followed = Followed::new(event);
        followed.busy = false;
        followed.saved = true;
        followed.picture_us = picture_us;
        followed.score = score;
        followed.last = Instant::now() - BEST_GAP;
        followed
    }

    /// A better picture is taken for a clearly higher score on a later
    /// picture, while a keyframe near it can still be had; never for the
    /// same picture again, nor too often.
    #[test]
    fn a_better_picture_is_taken_only_for_a_clearly_better_later_score() {
        let at = |time_us: i64, score: f32| {
            Some(crate::events::ScoredPicture {
                time_us,
                score,
                bbox: None,
            })
        };
        let picture = followed(Some(10_000_000), 0.5);
        let now = 12_000_000;
        assert_eq!(
            better_picture(&picture, at(11_000_000, 0.8), now),
            at(11_000_000, 0.8)
        );
        // No score on a named picture (a plugin that does not say): today's.
        assert_eq!(better_picture(&picture, None, now), None);
        // Not clearly better.
        assert_eq!(better_picture(&picture, at(11_000_000, 0.52), now), None);
        // The saved picture's own moment, give or take the drawings' tolerance.
        assert_eq!(better_picture(&picture, at(10_400_000, 0.9), now), None);
        // Its moment has passed: no keyframe near it any more.
        assert_eq!(
            better_picture(&picture, at(11_000_000, 0.9), 11_000_000 + BEST_AFTER_US),
            None
        );
        // A picture of no known time (a cached one) can be bettered.
        let cached = followed(None, 0.5);
        assert!(better_picture(&cached, at(1, 0.9), 2).is_some());
        // Not while one is being made, before the first is saved, too soon
        // after the last one, or past the most.
        for change in [
            (|f: &mut Followed| f.busy = true) as fn(&mut Followed),
            |f| f.saved = false,
            |f| f.last = Instant::now(),
            |f| f.retakes = MAX_RETAKES,
        ] {
            let mut picture = followed(Some(10_000_000), 0.5);
            change(&mut picture);
            assert_eq!(better_picture(&picture, at(11_000_000, 0.9), now), None);
        }
        // Followed while open, shortly after its end, and while being made.
        let mut picture = followed(Some(10_000_000), 0.5);
        assert!(picture.followed());
        picture.ended = Some(Instant::now());
        assert!(picture.followed());
        picture.ended = Some(Instant::now() - Duration::from_secs(5));
        assert!(!picture.followed());
        picture.busy = true;
        assert!(picture.followed());
    }

    /// Pictures to draw on keep their shape in square pixels and are at most
    /// 1920 × 1080.
    #[test]
    fn frames_for_event_pictures_are_square_pixelled_and_bounded() {
        gstreamer::init().unwrap();
        for (caps, expected) in [
            ("width=320,height=240", (320, 240)),
            ("width=240,height=240,pixel-aspect-ratio=4/3", (320, 240)),
            ("width=3840,height=2160", (1920, 1080)),
            ("width=2560,height=1920", (1440, 1080)),
        ] {
            let pipeline = crate::pipeline::builder::build(&format!(
                "videotestsrc num-buffers=1 ! video/x-raw,{caps} ! {FRAME_TAIL}"
            ))
            .unwrap();
            let frame = take_frame(&pipeline).unwrap();
            assert_eq!(frame.dimensions(), expected, "{caps}");
        }
        // A finished JPEG gets its note, saying its shape.
        let pipeline = crate::pipeline::builder::build(&format!(
            "videotestsrc num-buffers=1 ! video/x-raw,width=320,height=240 ! {TAIL}"
        ))
        .unwrap();
        let picture = take_picture(&pipeline).unwrap();
        let (jpeg, note) = Decoded::Jpeg(picture)
            .event_picture(
                Some([0.1, 0.1, 0.2, 0.2]),
                false,
                crate::events::picture::Style::default(),
            )
            .unwrap();
        assert!((note.aspect.unwrap() - 4.0 / 3.0).abs() < 1e-6 && !note.boxed);
        assert_eq!(
            crate::events::picture::note_of(&jpeg),
            Some(crate::events::picture::Note::parse(&note.text()).unwrap())
        );
    }

    /// A plugin's event on a masked camera, with event pictures boxed and
    /// cropped: its picture is first the one at its start, then the one near
    /// the higher score its plugin reported on a later picture, each with the
    /// box drawn there. The mask stays black in both.
    #[tokio::test]
    async fn a_plugin_events_picture_moves_to_its_best_score_masked_boxed_and_cropped() {
        use crate::streams::{StreamHubs, SubscriberPolicy};
        use nw_core::event::{EventKind, EventSource};
        // A keyframe every second, given in the chain: these software
        // encoders do not take the hub's keyframe interval once they run
        // (the hardware ones a masked camera uses do).
        gstreamer::init().unwrap();
        let encoder = if gstreamer::ElementFactory::find("x264enc").is_some() {
            "x264enc speed-preset=ultrafast tune=zerolatency key-int-max=25 \
             name=hub_mask_enc ! h264parse config-interval=-1"
        } else if gstreamer::ElementFactory::find("vp8enc").is_some() {
            "vp8enc deadline=1 keyframe-max-dist=25 name=hub_mask_enc"
        } else {
            eprintln!("skipping: neither x264enc nor vp8enc is installed");
            return;
        };
        let _env = DATA_HOME.lock().await;
        let data = std::env::temp_dir().join(format!("nw-snapshot-best-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        std::env::set_var("XDG_DATA_HOME", &data);
        let fixture = crate::streams::testing::CameraFile::white_mjpeg(1000);
        let mut camera = fixture.camera.clone();
        camera.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 1.0)];
        let mut config = crate::config::AppConfig::default();
        config.cameras.push(camera.clone());
        config.events.draw_box = true;
        config.events.crop_to_object = true;
        let mut app = crate::app_state::AppState::with_database(
            config,
            data.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        );
        let streams = Arc::new(StreamHubs::default().with_mask_encoder(encoder));
        app.snapshots = Arc::new(SnapshotService::new(Arc::clone(&streams)));
        let (hub, history) = (
            Arc::clone(&app.events),
            app.plugins.overlays.history.clone().unwrap(),
        );
        let state = Arc::new(tokio::sync::RwLock::new(app));
        // Something records it, so its (masked) connection is open.
        let _open = streams
            .subscribe(&camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while streams.streaming_source(&camera).is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
        let task = tokio::spawn(run(Arc::clone(&state), shutdown_rx));
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The plugin drew the car at `first` until 3 s in, then at `later`;
        // both across the mask's edge.
        let start_us = crate::events::now_ms() * 1000;
        let (first, later) = ([0.4, 0.4, 0.2, 0.2], [0.35, 0.3, 0.3, 0.3]);
        for step in -10..140i64 {
            let time_us = start_us + step * 100_000;
            let rect = if time_us < start_us + 3_000_000 {
                first
            } else {
                later
            };
            let offered = history.offer(crate::plugin_host::history::DrawingRecord {
                id: 0,
                camera_id: camera.id.clone(),
                plugin: "nw.test".into(),
                layer: "boxes".into(),
                frame: None,
                time_us,
                ttl_ms: 1000,
                on_wall: true,
                items: vec![nw_analytics_protocol::messages::OverlayItem::Box {
                    rect,
                    label: Some("Car 80%".into()),
                    style: Default::default(),
                    fill: false,
                }],
            });
            assert!(offered);
            if step % 20 == 0 {
                assert!(history.flush());
            }
        }
        assert!(history.flush());
        let mut event = crate::events::NewEvent::new(
            Some(camera.id.clone()),
            EventKind::Object,
            EventSource::Plugin,
        )
        .topic("nw.test")
        .detail("Car");
        event.score = Some(0.4);
        let started = hub.start_at(event, start_us / 1000);
        let picture_of = |rect: [f32; 4]| {
            let hub = Arc::clone(&hub);
            async move {
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    let event = hub.open_event(started.id).unwrap();
                    if event.thumbnail.is_some() && event.bbox == Some(rect) {
                        return event;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "no picture with {rect:?}: {event:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        };
        let at_start = picture_of(first).await;
        let path = data
            .join("neurowatch/events")
            .join(at_start.thumbnail.unwrap());
        let first_jpeg = std::fs::read(&path).unwrap();
        // Then a clearly higher score, measured on a picture 6 s in.
        assert!(hub.note_scored_picture(
            started.id,
            crate::events::ScoredPicture {
                time_us: start_us + 6_000_000,
                score: 0.9,
                bbox: Some(later),
            },
        ));
        picture_of(later).await;
        let better_jpeg = std::fs::read(&path).unwrap();
        assert_ne!(first_jpeg, better_jpeg, "the picture was replaced");
        for (jpeg, rect) in [(&first_jpeg, first), (&better_jpeg, later)] {
            let note = crate::events::picture::note_of(jpeg).expect("a note");
            assert!(note.boxed, "the box is drawn");
            let region = note.region.expect("cropped to the car");
            assert!(region[0] <= rect[0] && region[0] + region[2] >= rect[0] + rect[2]);
            let picture = image::load_from_memory(jpeg).unwrap().to_rgb8();
            assert_eq!(picture.dimensions(), (640, 360));
            // Where the mask's edge (x = 0.5 of the camera picture) falls.
            let aspect = note.aspect.unwrap() as f32;
            let shown_width = (360.0 * aspect).min(640.0);
            let left = (640.0 - shown_width) / 2.0;
            let edge = left + (0.5 - region[0]) / region[2] * shown_width;
            let (mut white_left, mut white_right) = (0, 0);
            for (x, _, pixel) in picture.enumerate_pixels() {
                let white = pixel.0.iter().all(|v| *v >= 200);
                if (x as f32) < edge - 8.0 {
                    white_left += usize::from(white);
                } else if (x as f32) > edge + 8.0 {
                    white_right += usize::from(white);
                }
            }
            assert_eq!(white_left, 0, "nothing of the scene inside the mask");
            assert!(white_right > 1000, "the scene outside it: {white_right}");
        }
        shutdown.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        streams.shutdown();
        let _ = std::fs::remove_dir_all(&data);
    }

    /// A camera that sends a keyframe only every ten seconds or more: an
    /// event's picture is still the one of its moment, at once, not the last
    /// keyframe's.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_events_picture_is_of_its_moment_between_far_keyframes() {
        use crate::streams::{Delivery, StreamHubs, SubscriberPolicy};
        gstreamer::init().unwrap();
        if gstreamer::ElementFactory::find("x264enc").is_none() {
            eprintln!("skipping: x264enc is not installed");
            return;
        }
        let fixture = crate::streams::testing::CameraFile::one_keyframe(500);
        let camera = fixture.camera.clone();
        let streams = Arc::new(StreamHubs::default());
        let service = SnapshotService::new(Arc::clone(&streams));
        let open = streams
            .subscribe(&camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        // The times of the camera's pictures, from its first (only) keyframe.
        let times = tokio::task::spawn_blocking(move || {
            let mut times = Vec::new();
            while times.len() < 80 {
                match open.recv(Duration::from_secs(5)) {
                    Some(Delivery::Unit { unit, .. }) => {
                        times.push(crate::streams::unit_time_us(&unit));
                    }
                    _ => panic!("the camera stopped"),
                }
            }
            (open, times)
        });
        let (_open, times) = times.await.unwrap();
        for at in [30usize, 65] {
            let asked = Instant::now();
            // An event's start is in whole ms.
            let since = times[at] / 1000 * 1000;
            // From the shared connection, as an RTSP camera is.
            let (decoded, time_us) = service
                .capture_inner(camera.clone(), true, Some(since), Output::Frame)
                .await
                .unwrap();
            assert_eq!(time_us, Some(times[at]), "its own picture");
            assert!(asked.elapsed() < Duration::from_secs(3), "no waiting");
            let Decoded::Frame(picture) = decoded else {
                panic!("a frame was asked for");
            };
            // The ball is where it is on that picture.
            let raw = |frame: usize| {
                let pipeline = crate::pipeline::builder::build(&format!(
                    "videotestsrc num-buffers={} pattern=ball \
                     ! video/x-raw,format=I420,width=320,height=240,framerate=25/1 \
                     ! identity name=last ! {FRAME_TAIL}",
                    frame + 1
                ))
                .unwrap();
                let seen = AtomicUsize::new(0);
                pipeline
                    .by_name("last")
                    .unwrap()
                    .static_pad("sink")
                    .unwrap()
                    .add_probe(gstreamer::PadProbeType::BUFFER, move |_, _| {
                        if seen.fetch_add(1, Ordering::SeqCst) < frame {
                            gstreamer::PadProbeReturn::Drop
                        } else {
                            gstreamer::PadProbeReturn::Ok
                        }
                    });
                take_frame(&pipeline).unwrap()
            };
            let off = |other: &image::RgbImage| -> f64 {
                let sum: u64 = picture
                    .as_raw()
                    .iter()
                    .zip(other.as_raw())
                    .map(|(a, b)| u64::from(a.abs_diff(*b)))
                    .sum();
                sum as f64 / picture.as_raw().len() as f64
            };
            let (own, keyframe) = (off(&raw(at)), off(&raw(0)));
            assert!(
                own * 3.0 < keyframe,
                "off by {own}, the keyframe {keyframe}"
            );
        }
        streams.shutdown();
    }

    /// The event's own box is of its first moment: never on a picture of
    /// another one, or of one not known.
    #[test]
    fn an_events_box_belongs_to_pictures_of_its_moment() {
        let event: nw_core::event::EventRecord = serde_json::from_value(serde_json::json!({
            "id": 1, "camera_id": "c", "kind": "object", "source": "plugin",
            "start_ms": 10_000, "end_ms": null
        }))
        .unwrap();
        assert!(!Makers::box_elsewhere(&event, Some(10_000_400)));
        assert!(Makers::box_elsewhere(&event, Some(12_000_000)));
        assert!(Makers::box_elsewhere(&event, Some(4_000_000)));
        assert!(Makers::box_elsewhere(&event, None));
    }

    #[test]
    fn a_masked_camera_is_only_captured_from_its_shared_connection() {
        let streams = crate::streams::StreamHubs::default();
        let mut file = nw_core::camera::CameraConfig::new("Cam", "http://cam.invalid/video.mjpg");
        assert_eq!(
            shared_capture(&streams, &file),
            Ok(false),
            "HTTP: its own connection"
        );
        file.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        assert_eq!(
            shared_capture(&streams, &file),
            Ok(true),
            "masked: the shared one"
        );
        let mut device = nw_core::camera::CameraConfig::new("Cam", "/dev/video0");
        device.privacy_masks = file.privacy_masks.clone();
        assert_eq!(
            shared_capture(&streams, &device),
            Err(crate::pipeline::UNMASKABLE_SOURCE.to_owned())
        );
    }

    /// A recorded USB camera its shared connection encodes is captured
    /// there (its device takes one reader at a time); otherwise from the
    /// device, as before.
    #[test]
    fn a_usb_camera_is_captured_where_it_is_encoded() {
        let streams = crate::streams::StreamHubs::default();
        let camera = crate::streams::local::testing::camera();
        assert_eq!(
            shared_capture(&streams, &camera),
            Ok(false),
            "not recorded: the device"
        );
        streams.set_capture_recorded(&camera.id, true);
        assert_eq!(
            shared_capture(&streams, &camera),
            Ok(crate::streams::local::hardware_encoder_installed())
        );
        crate::streams::local::give_up(&camera.url);
        assert_eq!(
            shared_capture(&streams, &camera),
            Ok(false),
            "given up: the device"
        );
    }

    #[test]
    fn forgetting_a_camera_forgets_its_pictures_under_every_mask() {
        gstreamer::init().unwrap();
        let service = SnapshotService::default();
        let caps = gstreamer::Caps::new_empty_simple("video/x-h264");
        for id in ["cam", "cam#0011", "cam#0022", "cam2"] {
            service.record(id, caps.clone(), gstreamer::Buffer::with_size(10).unwrap());
        }
        service.forget("cam");
        assert!(service.latest("cam").is_none());
        assert!(service.latest("cam#0011").is_none() && service.latest("cam#0022").is_none());
        assert!(
            service.latest("cam2").is_some(),
            "another camera keeps its picture"
        );
    }

    /// A snapshot of a camera with a privacy mask (here an MJPEG camera,
    /// which without masks would be captured on a connection of its own) is
    /// taken from its masked shared connection: black where the mask is.
    #[tokio::test]
    async fn a_snapshot_of_a_masked_camera_is_masked() {
        use crate::streams::{StreamHubs, SubscriberPolicy};
        gstreamer::init().unwrap();
        let chain = if gstreamer::ElementFactory::find("x264enc").is_some() {
            "x264enc speed-preset=ultrafast tune=zerolatency name=hub_mask_enc ! h264parse config-interval=-1"
        } else if gstreamer::ElementFactory::find("vp8enc").is_some() {
            "vp8enc deadline=1 name=hub_mask_enc"
        } else {
            eprintln!("skipping: neither x264enc nor vp8enc is installed");
            return;
        };
        let fixture = crate::streams::testing::CameraFile::white_mjpeg(500);
        let mut camera = fixture.camera.clone();
        camera.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 1.0)];
        let streams = Arc::new(StreamHubs::default().with_mask_encoder(chain));
        // Something records it, so its connection is open.
        let _open = streams
            .subscribe(&camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let service = SnapshotService::new(Arc::clone(&streams));
        let jpeg = service.capture(camera).await.expect("a picture");
        let pipeline = crate::pipeline::builder::build(
            "appsrc name=jpeg ! jpegdec ! videoconvert ! video/x-raw,format=GRAY8 ! \
             appsink name=out sync=false",
        )
        .unwrap();
        let source = pipeline
            .by_name("jpeg")
            .unwrap()
            .downcast::<gstreamer_app::AppSrc>()
            .unwrap();
        source.set_caps(Some(&gstreamer::Caps::new_empty_simple("image/jpeg")));
        let sink = pipeline
            .by_name("out")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        source
            .push_buffer(gstreamer::Buffer::from_slice(jpeg))
            .unwrap();
        source.end_of_stream().unwrap();
        let sample = sink
            .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
            .expect("the picture decodes");
        pipeline.set_state(gstreamer::State::Null).unwrap();
        streams.shutdown();
        let info = gstreamer_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
        let frame = gstreamer_video::VideoFrame::from_buffer_readable(
            sample.buffer_owned().unwrap(),
            &info,
        )
        .unwrap();
        use gstreamer_video::prelude::VideoFrameExt;
        let (width, height) = (info.width() as usize, info.height() as usize);
        let stride = frame.plane_stride()[0] as usize;
        let luma = frame.plane_data(0).unwrap();
        let at = |x: usize, y: usize| luma[y * stride + x];
        // The 4:3 picture sits between black bars in the 16:9 snapshot: the
        // middle `height * 4 / 3` columns.
        let left = (width - height * 4 / 3) / 2;
        let picture = height * 4 / 3;
        let masked = [
            at(left + picture / 8, height / 2),
            at(left + picture / 2 - 4, height - 1),
        ];
        let open = [
            at(left + picture * 3 / 4, height / 2),
            at(left + picture - 5, 5),
        ];
        eprintln!("snapshot {width}x{height}: masked luma {masked:?}, unmasked luma {open:?}");
        assert!(masked.iter().all(|&y| y <= 24), "{masked:?}");
        assert!(open.iter().all(|&y| y >= 200), "{open:?}");
    }

    /// A snapshot of a camera with a privacy mask has the camera's own
    /// colours outside the mask and black inside it (not a green picture).
    #[tokio::test]
    async fn a_snapshot_of_a_masked_camera_keeps_its_colours_outside_the_mask() {
        use crate::streams::testing::{mask_test_encoder, CameraFile, Rgb};
        use crate::streams::{StreamHubs, SubscriberPolicy};
        let Some(encoder) = mask_test_encoder() else {
            eprintln!("skipping: neither x264enc nor vp8enc is installed");
            return;
        };
        let fixture = CameraFile::orange_mjpeg(500);
        let mut camera = fixture.camera.clone();
        camera.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 1.0)];
        let streams = Arc::new(StreamHubs::default().with_mask_encoder(encoder));
        // Something records it, so its connection is open.
        let _open = streams
            .subscribe(&camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let service = SnapshotService::new(Arc::clone(&streams));
        let jpeg = service.capture(camera).await.expect("a picture");
        streams.shutdown();
        let pipeline = crate::pipeline::builder::build(
            "appsrc name=jpeg ! jpegdec ! appsink name=out sync=false",
        )
        .unwrap();
        let source = pipeline
            .by_name("jpeg")
            .unwrap()
            .downcast::<gstreamer_app::AppSrc>()
            .unwrap();
        source.set_caps(Some(&gstreamer::Caps::new_empty_simple("image/jpeg")));
        let sink = pipeline
            .by_name("out")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        source
            .push_buffer(gstreamer::Buffer::from_slice(jpeg))
            .unwrap();
        source.end_of_stream().unwrap();
        let sample = sink
            .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
            .expect("the picture decodes");
        pipeline.set_state(gstreamer::State::Null).unwrap();
        // The 16:9 camera fills the 16:9 snapshot: no bars.
        Rgb::of(&sample).assert_orange_masked_on_the_left("the snapshot");
    }

    /// A camera whose sub stream is open (a plugin watches it) gives its
    /// snapshot from there: its main stream is never connected for a picture.
    #[tokio::test]
    async fn a_snapshot_uses_the_open_sub_stream_instead_of_connecting_main() {
        use crate::streams::{Delivery, StreamHubs, SubscriberPolicy};
        // 30 s of video: a shorter one could end before the picture is asked for
        // on a loaded machine (coverage builds), leaving no open stream.
        let fixture = crate::streams::testing::CameraFile::new(750);
        let streams = Arc::new(StreamHubs::default());
        let service = SnapshotService::new(Arc::clone(&streams));
        let mut camera = fixture.camera.clone();
        let sub = camera.url.clone();
        // Main: nothing answers there; connecting would only fail.
        camera.url = "rtsp://127.0.0.1:9/main".into();
        camera.sub_url = Some(sub.clone());
        let mut sub_source = camera.clone();
        sub_source.url = sub;
        let watcher = streams
            .subscribe(&sub_source, SubscriberPolicy::plugin(), None)
            .unwrap();
        let watcher = tokio::task::spawn_blocking(move || {
            assert!(matches!(
                watcher.recv(Duration::from_secs(3)),
                Some(Delivery::Unit { .. })
            ));
            watcher
        })
        .await
        .unwrap();
        // The stream is marked streaming by its poll after its first unit:
        // wait for that, not only for a unit, or this races it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while streams.streaming_source(&camera).is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let started = Instant::now();
        let jpeg = service.capture_from(camera, true).await.unwrap().jpeg;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the cached keyframe, at once"
        );
        assert!(jpeg.starts_with(&[255, 216]));
        assert_eq!(streams.open_count(), 1, "main was never connected");
        drop(watcher);
    }

    #[tokio::test]
    async fn snapshot_fallback_reuses_an_open_hub_and_closes_an_unwatched_one() {
        use crate::streams::{Delivery, StreamHubs, SubscriberPolicy};
        // 30 s of video: a shorter one could end before the picture is asked for
        // on a loaded machine (coverage builds), leaving no open stream.
        let fixture = crate::streams::testing::CameraFile::new(750);
        let streams = Arc::new(StreamHubs::default());
        let service = SnapshotService::new(Arc::clone(&streams));
        let subscriber = streams
            .subscribe(&fixture.camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        let first = tokio::task::spawn_blocking(move || {
            assert!(matches!(
                subscriber.recv(Duration::from_secs(3)),
                Some(Delivery::Unit { .. })
            ));
            subscriber
        })
        .await
        .unwrap();
        let started = Instant::now();
        let jpeg = service
            .capture_from(fixture.camera.clone(), true)
            .await
            .unwrap()
            .jpeg;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(jpeg.starts_with(&[255, 216]) && jpeg.len() <= MAX_JPEG_BYTES);
        assert_eq!(streams.open_count(), 1);
        assert_eq!(streams.summary()[0].1, 1, "snapshot already unsubscribed");
        drop(first);
        let deadline = Instant::now() + Duration::from_secs(2);
        while streams.open_count() != 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(streams.open_count(), 0);
        let started = Instant::now();
        let jpeg = service
            .capture_from(fixture.camera.clone(), true)
            .await
            .unwrap()
            .jpeg;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(jpeg.starts_with(&[255, 216]) && jpeg.len() <= MAX_JPEG_BYTES);
        let deadline = Instant::now() + Duration::from_secs(2);
        while streams.open_count() != 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            streams.open_count(),
            0,
            "an unwatched snapshot leaves no connection"
        );
        streams.shutdown();
    }

    #[test]
    fn cached_keyframe_is_a_one_shot_jpeg_and_forget_releases_it() {
        gstreamer::init().unwrap();
        let pipeline = crate::pipeline::builder::build("videotestsrc num-buffers=1 ! video/x-raw,width=320,height=180 ! jpegenc ! appsink name=test_sink sync=false").unwrap();
        let sink = pipeline
            .by_name("test_sink")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let sample = sink
            .try_pull_sample(gstreamer::ClockTime::from_seconds(2))
            .unwrap();
        pipeline.set_state(gstreamer::State::Null).unwrap();
        let service = SnapshotService::default();
        service.record(
            "test",
            sample.caps().unwrap().to_owned(),
            sample.buffer().unwrap().to_owned(),
        );
        let cached = service.latest("test").unwrap();
        let Decoded::Jpeg(picture) = decode_keyframe(&cached, Output::Jpeg).unwrap() else {
            panic!("a JPEG was asked for");
        };
        let jpeg = picture.jpeg;
        assert_eq!(&jpeg[..2], &[255, 216]);
        assert!(jpeg.len() < MAX_JPEG_BYTES);
        // The same keyframe as a picture to draw on: its own size and shape.
        let Decoded::Frame(frame) = decode_keyframe(&cached, Output::Frame).unwrap() else {
            panic!("a frame was asked for");
        };
        assert_eq!(frame.dimensions(), (320, 180));
        service.forget("test");
        assert!(service.latest("test").is_none());
    }
    #[test]
    fn stream_snapshots_decode_only_keyframes() {
        gstreamer::init().expect("gstreamer");
        let camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://127.0.0.1:1/live");
        for output in [Output::Jpeg, Output::Frame] {
            let pipeline = stream_snapshot_pipeline(&camera, output);
            assert!(
                pipeline.contains("parsebin ! identity drop-buffer-flags=delta-unit"),
                "{pipeline}"
            );
            assert!(pipeline.ends_with(output.tail()));
            crate::pipeline::builder::build(&pipeline).expect("the snapshot pipeline parses");
        }
    }

    #[test]
    fn thumbnail_paths_reject_traversal_and_use_only_event_ids() {
        assert!(thumbnail_path("../outside.jpg").is_err());
        assert!(thumbnail_path("/outside.jpg").is_err());
        assert!(thumbnail_path("1.jpg").is_ok());
        assert!(thumbnail_path("2026-12-15/1.jpg")
            .unwrap()
            .ends_with("events/2026-12-15/1.jpg"));
        for bad in [
            "../1.jpg",
            "2026-12-15/../1.jpg",
            "/1.jpg",
            "2026-12-15/",
            "a/1.jpg",
        ] {
            assert!(thumbnail_path(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn encoded_snapshot_cache_has_a_global_memory_budget() {
        gstreamer::init().unwrap();
        let service = SnapshotService::default();
        for i in 0..5 {
            service.record(
                &format!("camera-{i}"),
                gstreamer::Caps::builder("image/jpeg").build(),
                gstreamer::Buffer::with_size(MAX_KEYFRAME_BYTES).unwrap(),
            );
        }
        let bytes: usize = service
            .cache
            .lock()
            .unwrap()
            .values()
            .map(|frame| frame.buffer.size())
            .sum();
        assert!(
            bytes <= 32 * 1024 * 1024,
            "dense walls must not retain unlimited main-stream keyframes"
        );
    }

    fn jpeg_sample() -> (gstreamer::Caps, gstreamer::Buffer) {
        gstreamer::init().unwrap();
        let pipeline = crate::pipeline::builder::build("videotestsrc num-buffers=1 ! video/x-raw,width=320,height=180 ! jpegenc ! appsink name=test_sink sync=false").unwrap();
        let sink = pipeline
            .by_name("test_sink")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let sample = sink
            .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
            .unwrap();
        pipeline.set_state(gstreamer::State::Null).unwrap();
        (
            sample.caps().unwrap().to_owned(),
            sample.buffer().unwrap().to_owned(),
        )
    }

    #[test]
    fn empty_and_oversized_keyframes_are_not_cached_and_replacements_keep_the_budget() {
        gstreamer::init().unwrap();
        let service = SnapshotService::default();
        let caps = gstreamer::Caps::builder("image/jpeg").build();
        service.record("empty", caps.clone(), gstreamer::Buffer::new());
        service.record(
            "huge",
            caps.clone(),
            gstreamer::Buffer::with_size(MAX_KEYFRAME_BYTES + 1).unwrap(),
        );
        assert!(service.latest("empty").is_none() && service.latest("huge").is_none());
        assert_eq!(service.used.load(Ordering::Relaxed), 0);
        service.record(
            "cam",
            caps.clone(),
            gstreamer::Buffer::with_size(100).unwrap(),
        );
        service.record(
            "cam",
            caps.clone(),
            gstreamer::Buffer::with_size(40).unwrap(),
        );
        assert_eq!(
            service.used.load(Ordering::Relaxed),
            40,
            "the old frame is released"
        );
        service.forget("unknown");
        assert_eq!(service.used.load(Ordering::Relaxed), 40);
        service.forget("cam");
        assert_eq!(service.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_cache_never_holds_more_than_a_thousand_cameras() {
        gstreamer::init().unwrap();
        let service = SnapshotService::default();
        let caps = gstreamer::Caps::builder("image/jpeg").build();
        for i in 0..1030 {
            service.record(
                &format!("c{i}"),
                caps.clone(),
                gstreamer::Buffer::with_size(8).unwrap(),
            );
        }
        assert_eq!(service.cache.lock().unwrap().len(), 1024);
    }

    #[tokio::test]
    async fn requests_beyond_the_two_workers_are_refused_while_they_are_busy() {
        let service = SnapshotService::default();
        let first = service.slots.clone().try_acquire_owned().unwrap();
        let second = service.slots.clone().try_acquire_owned().unwrap();
        let camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://127.0.0.1:9/live");
        let error = service
            .capture_from(camera.clone(), false)
            .await
            .unwrap_err();
        assert!(error.contains("busy"), "{error}");
        drop((first, second));
        // A cached picture is served from the decoder, never from the camera.
        let (caps, buffer) = jpeg_sample();
        service.record(&camera.id, caps, buffer);
        let jpeg = service.capture_from(camera, false).await.unwrap().jpeg;
        assert!(jpeg.starts_with(&[255, 216]));
    }

    #[test]
    fn the_cloud_and_local_caches_both_receive_keyframes_and_forgetting() {
        #[derive(Default)]
        struct Counting(
            std::sync::atomic::AtomicUsize,
            std::sync::atomic::AtomicUsize,
        );
        impl KeyframeSink for Counting {
            fn record(&self, _: &str, _: gstreamer::Caps, _: gstreamer::Buffer) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn forget(&self, _: &str) {
                self.1.fetch_add(1, Ordering::SeqCst);
            }
        }
        gstreamer::init().unwrap();
        let cloud = Arc::new(Counting::default());
        let local = Arc::new(SnapshotService::default());
        let fanout = KeyframeFanout {
            local: Arc::clone(&local),
            cloud: Some(Arc::clone(&cloud) as Arc<dyn KeyframeSink>),
        };
        let caps = gstreamer::Caps::builder("image/jpeg").build();
        fanout.record(
            "cam",
            caps.clone(),
            gstreamer::Buffer::with_size(10).unwrap(),
        );
        assert!(local.latest("cam").is_some());
        assert_eq!(cloud.0.load(Ordering::SeqCst), 1);
        fanout.forget("cam");
        assert!(local.latest("cam").is_none());
        assert_eq!(cloud.1.load(Ordering::SeqCst), 1);
        // Without a cloud only the local cache is kept.
        let local_only = KeyframeFanout {
            local: Arc::clone(&local),
            cloud: None,
        };
        local_only.record("cam", caps, gstreamer::Buffer::with_size(10).unwrap());
        assert!(local.latest("cam").is_some());
        local_only.forget("cam");
        assert!(local.latest("cam").is_none());
    }

    /// A picture of another shape than the snapshot's is centred between
    /// black bars; the snapshot says the picture's shape, as shown (here
    /// 4:3, once from square pixels and once from wide ones), so a mask
    /// editor can leave the bars out.
    #[test]
    fn a_snapshot_says_the_shape_of_the_camera_picture_in_it() {
        gstreamer::init().unwrap();
        for (caps, expected) in [
            ("width=320,height=240", 4.0 / 3.0),
            ("width=240,height=240,pixel-aspect-ratio=4/3", 4.0 / 3.0),
            ("width=640,height=360", 16.0 / 9.0),
        ] {
            let pipeline = crate::pipeline::builder::build(&format!(
                "videotestsrc num-buffers=1 ! video/x-raw,{caps} ! {TAIL}"
            ))
            .unwrap();
            let picture = take_picture(&pipeline).unwrap();
            let aspect = picture.aspect.expect("the shape is known");
            assert!((aspect - expected).abs() < 1e-6, "{caps}: {aspect}");
        }
    }

    #[test]
    fn a_picture_that_is_missing_wrong_or_not_a_jpeg_is_an_error() {
        gstreamer::init().unwrap();
        let build = |description: &str| crate::pipeline::builder::build(description).unwrap();
        // No output element at all, or one that is not an appsink.
        let error = take_picture(&build("videotestsrc num-buffers=1 ! fakesink")).unwrap_err();
        assert_eq!(error, "Snapshot output missing");
        let error = take_picture(&build(
            "videotestsrc num-buffers=1 ! fakesink name=snapshot_sink",
        ))
        .unwrap_err();
        assert_eq!(error, "Invalid snapshot output");
        // A stream that ends before a picture arrives.
        let error = take_picture(&build(
            "videotestsrc num-buffers=0 ! appsink name=snapshot_sink sync=false",
        ))
        .unwrap_err();
        assert!(error.contains("No snapshot picture"), "{error}");
        // A raw picture is not a JPEG.
        let error = take_picture(&build(
            "videotestsrc num-buffers=1 ! video/x-raw,width=16,height=16 ! appsink name=snapshot_sink sync=false",
        ))
        .unwrap_err();
        assert!(error.contains("too large or invalid"), "{error}");
        // A JPEG over the size limit is refused as well.
        let error = take_picture(&build(
            "videotestsrc num-buffers=1 pattern=snow ! video/x-raw,width=1280,height=720 ! jpegenc quality=100 ! appsink name=snapshot_sink sync=false",
        ))
        .unwrap_err();
        assert!(error.contains("too large or invalid"), "{error}");
    }

    #[test]
    fn event_picture_names_are_the_event_id_and_nothing_else() {
        for bad in [
            "0.jpg", "-3.jpg", "01.jpg", "+1.jpg", "1.png", "1", "a.jpg", "1/2.jpg", "",
        ] {
            assert!(thumbnail_path(bad).is_err(), "{bad}");
        }
        let path = thumbnail_path("42.jpg").unwrap();
        assert!(path.ends_with("events/42.jpg") || path.ends_with("events\\42.jpg"));
    }

    fn waiting_event(hub: &crate::events::EventHub) -> nw_core::event::EventRecord {
        hub.start(crate::events::NewEvent::new(
            Some("gate".into()),
            nw_core::event::EventKind::Motion,
            nw_core::event::EventSource::Onvif,
        ))
    }

    #[test]
    fn the_waiting_line_is_in_order_bounded_and_tries_again_a_few_times() {
        let db = crate::db::connection::open_in_memory().unwrap();
        let hub = crate::events::EventHub::new(Arc::new(Mutex::new(db)));
        let events: Vec<_> = (0..MAX_WAITING + 3).map(|_| waiting_event(&hub)).collect();
        let now = Instant::now();
        let mut line = WaitingLine::default();
        for event in &events {
            line.add(event.clone(), now);
        }
        assert_eq!(line.0.len(), MAX_WAITING);
        let mut first = line.next(now).unwrap();
        assert_eq!(first.event.id, events[3].id, "the oldest went without");
        // A failed one waits a little, and does not hold up the others.
        for _ in 0..MAX_TRIES_AGAIN {
            let id = first.event.id;
            assert!(line.again(first, now));
            assert_ne!(line.next(now).unwrap().event.id, id);
            line.0.retain(|waiting| waiting.event.id == id);
            first = line.next(now + TRY_AGAIN_AFTER).unwrap();
            assert_eq!(first.event.id, id);
            line.add(events[5].clone(), now);
        }
        assert!(!line.again(first, now), "it had its tries");
        // Too late: the picture would show another moment.
        assert!(line.next(now + MAX_WAIT).is_none());
        assert!(line.is_empty());
    }

    /// Several objects appear at once, more than are made at once, and the
    /// snapshot workers are busy at first: every event gets its picture.
    #[tokio::test]
    async fn every_event_of_a_burst_gets_its_picture_even_after_a_failed_try() {
        use nw_core::event::{EventKind, EventSource};
        let _env = DATA_HOME.lock().await;
        let data = std::env::temp_dir().join(format!("nw-snapshot-burst-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        std::env::set_var("XDG_DATA_HOME", &data);
        let mut config = crate::config::AppConfig::default();
        let camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://127.0.0.1:9/live");
        config.cameras.push(camera.clone());
        let state = Arc::new(tokio::sync::RwLock::new(
            crate::app_state::AppState::with_database(
                config,
                data.join("config.json"),
                crate::pipeline::hwaccel::HwAccelKind::Software,
                crate::db::connection::open_in_memory().unwrap(),
            ),
        ));
        let (hub, pictures) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.snapshots))
        };
        let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
        let busy = Arc::clone(&pictures.slots)
            .acquire_many_owned(2)
            .await
            .unwrap();
        let task = tokio::spawn(run(Arc::clone(&state), shutdown_rx));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let ids: Vec<i64> = (0..8)
            .map(|_| {
                hub.start(crate::events::NewEvent::new(
                    Some(camera.id.clone()),
                    EventKind::Object,
                    EventSource::Onvif,
                ))
                .id
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(hub.open_events().iter().all(|e| e.thumbnail.is_none()));
        let (caps, buffer) = jpeg_sample();
        pictures.record(&camera.id, caps, buffer);
        drop(busy);
        let started = Instant::now();
        loop {
            let open = hub.open_events();
            let missing = ids
                .iter()
                .filter(|id| !open.iter().any(|e| e.id == **id && e.thumbnail.is_some()))
                .count();
            if missing == 0 {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(9),
                "{missing} of {} events have no picture",
                ids.len()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        shutdown.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_dir_all(data);
    }

    #[tokio::test]
    async fn a_new_activity_event_gets_its_picture_saved_and_attached() {
        use nw_core::event::{EventKind, EventSource};
        let _env = DATA_HOME.lock().await;
        let data = std::env::temp_dir().join(format!("nw-snapshot-run-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        // Event pictures live under the user's data directory: use a private one.
        std::env::set_var("XDG_DATA_HOME", &data);
        let mut config = crate::config::AppConfig::default();
        let camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://127.0.0.1:9/live");
        config.cameras.push(camera.clone());
        let state = Arc::new(tokio::sync::RwLock::new(
            crate::app_state::AppState::with_database(
                config,
                data.join("config.json"),
                crate::pipeline::hwaccel::HwAccelKind::Software,
                crate::db::connection::open_in_memory().unwrap(),
            ),
        ));
        let (hub, pictures) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.snapshots))
        };
        let (caps, buffer) = jpeg_sample();
        pictures.record(&camera.id, caps, buffer);
        let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
        let task = tokio::spawn(run(Arc::clone(&state), shutdown_rx));
        // Ignored: not an activity, no camera, and an unknown camera.
        let started = Instant::now();
        let attached = loop {
            hub.start(crate::events::NewEvent::new(
                None,
                EventKind::Motion,
                EventSource::Onvif,
            ));
            hub.start(crate::events::NewEvent::new(
                Some("unknown".into()),
                EventKind::Motion,
                EventSource::Onvif,
            ));
            hub.start(crate::events::NewEvent::new(
                Some(camera.id.clone()),
                EventKind::CameraOffline,
                EventSource::System,
            ));
            hub.start(crate::events::NewEvent::new(
                Some(camera.id.clone()),
                EventKind::Motion,
                EventSource::Onvif,
            ));
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Some(event) = hub
                .open_events()
                .into_iter()
                .find(|e| e.thumbnail.is_some())
            {
                break event;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "no picture was attached"
            );
        };
        let relative = attached.thumbnail.unwrap();
        assert_eq!(
            relative,
            crate::events::picture_name(attached.id, attached.start_ms)
        );
        let saved = std::fs::read(data.join("neurowatch/events").join(&relative)).unwrap();
        assert!(saved.starts_with(&[255, 216]));
        shutdown.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_dir_all(&data);
    }

    fn unit(delta: bool, arrived_us: i64, picture_us: Option<i64>) -> crate::streams::SharedUnit {
        let (caps, mut buffer) = jpeg_sample();
        if delta {
            buffer
                .make_mut()
                .set_flags(gstreamer::BufferFlags::DELTA_UNIT);
        }
        crate::streams::SharedUnit {
            media: crate::streams::Media::Video,
            buffer,
            caps,
            arrived_us,
            frame: picture_us.map(|time_us| crate::streams::frames::Identity {
                seq: 1,
                time_us,
                observed_us: arrived_us,
            }),
        }
    }

    #[test]
    fn the_keyframe_for_an_event_is_the_first_at_or_after_its_start() {
        gstreamer::init().unwrap();
        let start = 10_000_000;
        let cached_older = unit(false, 8_000_000, Some(8_000_000));
        let delta_after = unit(true, 10_500_000, Some(10_500_000));
        let at_start = unit(false, 10_000_100, Some(10_000_000));
        let later = unit(false, 12_000_000, Some(12_000_000));
        let order = [&cached_older, &delta_after, &later, &at_start];
        let picked = order
            .iter()
            .find(|u| crate::streams::keyframe_since(u, start))
            .map(|u| crate::streams::unit_time_us(u));
        assert_eq!(
            picked,
            Some(12_000_000),
            "older and delta units are skipped"
        );
        assert!(crate::streams::keyframe_since(&at_start, start));
        assert!(!crate::streams::keyframe_since(&cached_older, start));
        // Without a picture identity the arrival time is the unit's time.
        let bare = unit(false, 11_000_000, None);
        assert_eq!(crate::streams::unit_time_us(&bare), 11_000_000);
        assert!(crate::streams::keyframe_since(&bare, start));
    }

    /// A plugin event with no stream open falls back to the cached picture and
    /// keeps the plugin's box; an event of another source is left as it was.
    #[tokio::test]
    async fn plugin_events_fall_back_and_keep_their_box_and_others_are_unchanged() {
        use nw_core::event::{EventKind, EventSource};
        let _env = DATA_HOME.lock().await;
        let data = std::env::temp_dir().join(format!("nw-snapshot-box-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        std::env::set_var("XDG_DATA_HOME", &data);
        let mut config = crate::config::AppConfig::default();
        let camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://127.0.0.1:9/live");
        config.cameras.push(camera.clone());
        let state = Arc::new(tokio::sync::RwLock::new(
            crate::app_state::AppState::with_database(
                config,
                data.join("config.json"),
                crate::pipeline::hwaccel::HwAccelKind::Software,
                crate::db::connection::open_in_memory().unwrap(),
            ),
        ));
        let (hub, pictures) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.snapshots))
        };
        let (caps, buffer) = jpeg_sample();
        pictures.record(&camera.id, caps, buffer);
        let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
        let task = tokio::spawn(run(Arc::clone(&state), shutdown_rx));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let rect = [0.1, 0.2, 0.3, 0.4];
        let mut ids = Vec::new();
        for source in [EventSource::Plugin, EventSource::Onvif] {
            let started = hub.start(crate::events::NewEvent::new(
                Some(camera.id.clone()),
                EventKind::Motion,
                source,
            ));
            hub.update(started.id, |event| event.bbox = Some(rect));
            ids.push(started.id);
            // The two picture workers are never both needed at once here.
            let deadline = Instant::now() + Duration::from_secs(20);
            while hub
                .open_event(started.id)
                .is_some_and(|event| event.thumbnail.is_none())
            {
                assert!(Instant::now() < deadline, "no picture was attached");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        for id in ids {
            let event = hub.open_event(id).unwrap();
            assert_eq!(event.bbox, Some(rect));
            assert_eq!(
                event.thumbnail,
                Some(crate::events::picture_name(id, event.start_ms))
            );
            // A cached picture is of another moment than the box.
            let path = data
                .join("neurowatch/events")
                .join(event.thumbnail.unwrap());
            let note = crate::events::picture::note_of(&std::fs::read(path).unwrap()).unwrap();
            assert!(note.box_elsewhere && !note.boxed);
        }
        shutdown.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_dir_all(&data);
    }

    /// Picture health's capture never connects: with no stream flowing and
    /// nothing cached it gives nothing, at once, and never takes the shared
    /// snapshot slots.
    #[tokio::test]
    async fn a_passive_capture_without_a_flowing_stream_gives_nothing() {
        let service = SnapshotService::default();
        let camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://127.0.0.1:9/live");
        let started = Instant::now();
        let frame = service.capture_passive(camera, 320, 180).await.unwrap();
        assert!(frame.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(service.slots.available_permits(), 2);
        assert_eq!(service.passive.available_permits(), 1);
        // No connection was opened for it.
        assert!(service
            .streams
            .streaming_source(&nw_core::camera::CameraConfig::new(
                "Gate",
                "rtsp://127.0.0.1:9/live"
            ))
            .is_none());
    }

    #[tokio::test]
    async fn a_passive_capture_of_an_unmaskable_masked_camera_is_refused() {
        let service = SnapshotService::default();
        let mut device = nw_core::camera::CameraConfig::new("Cam", "/dev/video0");
        device.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        assert_eq!(
            service.capture_passive(device, 320, 180).await.unwrap_err(),
            crate::pipeline::UNMASKABLE_SOURCE
        );
        assert_eq!(service.passive.available_permits(), 1);
    }

    /// One passive picture at a time, and none while a snapshot is made.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_passive_capture_gives_way_to_snapshots() {
        let service = SnapshotService::default();
        let camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://127.0.0.1:9/live");
        let (caps, buffer) = jpeg_sample();
        service.record(&camera.id, caps, buffer);
        let held = service.passive.clone().try_acquire_owned().unwrap();
        assert!(service
            .capture_passive(camera.clone(), 320, 180)
            .await
            .unwrap()
            .is_none());
        drop(held);
        // It waits for the snapshot being made.
        let busy = service.slots.clone().try_acquire_owned().unwrap();
        assert!(spare_slot(&service.slots).is_none());
        let (frame, ()) = tokio::join!(service.capture_passive(camera, 160, 90), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(service.slots.available_permits(), 1);
            drop(busy);
        });
        let frame = frame.unwrap().unwrap();
        assert!(
            frame.width() <= 160 && frame.height() <= 90,
            "{:?}",
            frame.dimensions()
        );
        assert!(frame.width() >= 150, "shape kept: {:?}", frame.dimensions());
        assert_eq!(service.slots.available_permits(), 2);
        assert_eq!(service.passive.available_permits(), 1);
    }
}
