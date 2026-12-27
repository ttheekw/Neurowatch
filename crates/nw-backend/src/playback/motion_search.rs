//! Bounded, on-demand comparison of saved video, independent of live analytics.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_video::VideoFrameExt;
use nw_core::ipc::RpcError;
use nw_core::privacy::{MaskRaster, PrivacyMask};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::handler::segments_in_range;
use super::session::{run_of, PlaybackSegment};

const WIDTH: usize = 320;
const HEIGHT: usize = 240;
/// The one picture the area is drawn on; the search compares `SEARCH` ones.
const PICTURE: Format = Format {
    name: "RGB",
    bytes: 3,
    width: 960,
    height: 540,
    scaling: "bilinear",
};
const SEARCH: Format = Format {
    name: "GRAY8",
    bytes: 1,
    width: WIDTH,
    height: HEIGHT,
    scaling: "nearest-neighbour",
};
const PICTURE_QUALITY: u8 = 85;
const SAMPLE_MS: i64 = 200;
const REFERENCE_MS: i64 = 500;
const TILE: usize = 8;
const TILE_CHANGE_PIXELS: u8 = 16;
const GRAY_CHANGE: i16 = 20;
const MAX_SAMPLE_GAP_MS: i64 = 1250;
const MAX_RANGE_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_HITS: usize = 5000;
const MAX_FILES: usize = 20_000;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How recorded pictures are handed over: packed, one plane.
#[derive(Clone, Copy)]
struct Format {
    name: &'static str,
    bytes: usize,
    width: usize,
    height: usize,
    scaling: &'static str,
}

#[derive(Clone, Copy, Deserialize)]
struct Area {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Area {
    fn valid(self) -> bool {
        [self.left, self.top, self.right, self.bottom]
            .iter()
            .all(|v| (0.0..=1.0).contains(v))
            && self.right > self.left
            && self.bottom > self.top
    }

    fn pixels(self, masks: &MaskRaster) -> Vec<usize> {
        (0..HEIGHT)
            .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let nx = (x as f64 + 0.5) / WIDTH as f64;
                let ny = (y as f64 + 0.5) / HEIGHT as f64;
                nx >= self.left
                    && nx < self.right
                    && ny >= self.top
                    && ny < self.bottom
                    && !masks.covers(x as u32, y as u32)
            })
            .map(|(x, y)| y * WIDTH + x)
            .collect()
    }
}

#[derive(Deserialize)]
struct Request {
    camera_id: String,
    start_ms: i64,
    end_ms: i64,
    /// Omitted for taking a still from the first available recording.
    area: Option<Area>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Hit {
    start_ms: i64,
    end_ms: i64,
}

#[derive(Default)]
struct Comparison {
    history: VecDeque<(i64, Vec<u8>)>,
    hits: Vec<Hit>,
}

impl Comparison {
    fn reset(&mut self) {
        self.history.clear();
    }

    fn sample(&mut self, at: i64, pixels: Vec<u8>, area: &[usize]) {
        if let Some((prev_at, _)) = self.history.back() {
            let elapsed = at - prev_at;
            if elapsed < SAMPLE_MS {
                return;
            }
            // A discontinuity cannot tell us when any change occurred.
            if elapsed > MAX_SAMPLE_GAP_MS {
                self.reset();
            }
        }
        // Keep the most recent sample at least half a second old, if
        // available, to catch gradual changes that a closer pair misses.
        // With a 200 ms minimum spacing this retains at most four pictures.
        while self
            .history
            .get(1)
            .is_some_and(|(time, _)| at - time >= REFERENCE_MS)
        {
            self.history.pop_front();
        }
        let detected = self
            .history
            .back()
            .filter(|(_, prev)| changed(prev, &pixels, area))
            .or_else(|| {
                self.history.front().filter(|(time, prev)| {
                    at - time <= MAX_SAMPLE_GAP_MS
                        && self.history.len() > 1
                        && changed(prev, &pixels, area)
                })
            });
        if let Some((start, _)) = detected {
            // The older reference can overlap a previously reported moment.
            if let Some(hit) = self.hits.last_mut().filter(|h| h.end_ms >= *start) {
                hit.end_ms = at;
            } else {
                self.hits.push(Hit {
                    start_ms: *start,
                    end_ms: at,
                });
            }
        }
        self.history.push_back((at, pixels));
    }
}

// A median signed difference is robust to small moving objects. Subsample
// the selected, unmasked pixels to keep the estimate inexpensive. Only
// compensate when most sampled pixels agree, so a large local change does
// not become the estimated lighting shift.
fn brightness_shift(before: &[u8], after: &[u8], area: &[usize]) -> i16 {
    if area.len() < 80 {
        return 0;
    }
    let mut histogram = [0u32; 511];
    let mut count = 0;
    for &i in area.iter().step_by(5) {
        if let Some((&a, &b)) = before.get(i).zip(after.get(i)) {
            if let Some(bin) = histogram.get_mut((i16::from(b) - i16::from(a) + 255) as usize) {
                *bin += 1;
                count += 1;
            }
        }
    }
    let mut cumulative = 0;
    for (i, frequency) in histogram.iter().enumerate() {
        cumulative += frequency;
        if cumulative > count / 2 {
            // Require at least three quarters within eight gray levels of
            // the median before treating the difference as common lighting.
            let similar: u32 = histogram
                .get(i.saturating_sub(8)..(i + 9).min(histogram.len()))
                .unwrap_or_default()
                .iter()
                .sum();
            return if similar >= count - count / 4 {
                i as i16 - 255
            } else {
                0
            };
        }
    }
    0
}

fn changed(before: &[u8], after: &[u8], area: &[usize]) -> bool {
    if area.is_empty() {
        return false;
    }
    let shift = brightness_shift(before, after, area);
    let required = area.len().div_ceil(20);
    // The direction of each changed pixel (darker or brighter, beyond the
    // common shift). Zero for unchanged pixels and pixels outside the area,
    // so masked or unselected pixels never support a change.
    let mut signs = vec![0_i8; WIDTH * HEIGHT];
    let mut found = Vec::new();
    for &i in area {
        let Some((&a, &b)) = before.get(i).zip(after.get(i)) else {
            continue;
        };
        let delta = i16::from(b) - i16::from(a);
        // Preserve unchanged pixels, especially the black in historical
        // masks, even when the rest of the selected area changes brightness.
        if delta.abs() < GRAY_CHANGE || (delta - shift).abs() < GRAY_CHANGE {
            continue;
        }
        found.push(i);
        if found.len() >= required {
            return true;
        }
        if let Some(sign) = signs.get_mut(i) {
            *sign = if delta > shift { 1 } else { -1 };
        }
    }
    // A small object in a large rectangle can be significant even if it
    // covers far less than 5%: look for a compact patch in one 8x8 tile.
    // Compression noise (mostly at keyframes) changes scattered pixels in
    // both directions, so a pixel only counts here when at least two of its
    // four neighbours changed in the same direction.
    let mut tiles = [0_u8; (WIDTH / TILE) * (HEIGHT / TILE)];
    for i in found {
        let Some(&sign) = signs.get(i).filter(|&&sign| sign != 0) else {
            continue;
        };
        let x = i % WIDTH;
        let alike = [
            i.checked_sub(1).filter(|_| x > 0),
            (x + 1 < WIDTH).then_some(i + 1),
            i.checked_sub(WIDTH),
            Some(i + WIDTH),
        ]
        .into_iter()
        .flatten()
        .filter(|&n| signs.get(n) == Some(&sign))
        .count();
        if alike < 2 {
            continue;
        }
        let tile = (i / WIDTH / TILE) * (WIDTH / TILE) + (x / TILE);
        if let Some(count) = tiles.get_mut(tile) {
            *count += 1;
            if *count >= TILE_CHANGE_PIXELS {
                return true;
            }
        }
    }
    false
}

#[derive(Serialize)]
struct Status {
    state: &'static str,
    progress: u8,
    skipped_files: usize,
    sampled_frames: usize,
    hits: Vec<Hit>,
    picture_b64: Option<String>,
    picture_at_ms: Option<i64>,
    aspect: f64,
    message: String,
}

struct Job {
    id: String,
    camera_id: String,
    masks: Vec<PrivacyMask>,
    status: Mutex<Status>,
    last_poll: Mutex<Instant>,
    cancelled: std::sync::atomic::AtomicBool,
}

impl Job {
    fn status(&self) -> std::sync::MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn stopped(&self) -> bool {
        if self
            .last_poll
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
            > IDLE_TIMEOUT
        {
            self.cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn progress(&self, request: &Request, at: i64) {
        let percent = ((at.clamp(request.start_ms, request.end_ms) - request.start_ms) * 100
            / (request.end_ms - request.start_ms)) as u8;
        let mut status = self.status();
        status.progress = status.progress.max(percent);
    }
}

/// One decoder job per recorder, including preview jobs. All file reads,
/// decoding and comparison run on a blocking worker. An abandoned client
/// releases the slot automatically.
#[derive(Default)]
pub(super) struct MotionSearch {
    job: Mutex<Option<Arc<Job>>>,
}

impl MotionSearch {
    pub(super) fn start(
        &self,
        params: &Value,
        masks: Vec<PrivacyMask>,
        db: Arc<Mutex<rusqlite::Connection>>,
        segment_ms: i64,
    ) -> Result<Value, RpcError> {
        let request: Request = serde_json::from_value(params.clone())
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        if request.start_ms < 0
            || request.end_ms <= request.start_ms
            || request.end_ms - request.start_ms > MAX_RANGE_MS
            || request.area.is_some_and(|area| !area.valid())
        {
            return Err(RpcError::invalid_params(
                "Choose a valid area and a range of up to 24 hours",
            ));
        }
        let raster = MaskRaster::new(&masks, WIDTH as u32, HEIGHT as u32);
        let area = request.area.map(|area| area.pixels(&raster));
        if area.as_ref().is_some_and(Vec::is_empty) {
            return Err(RpcError::invalid_params(
                "The area has no unmasked search pixels",
            ));
        }

        let mut slot = self
            .job
            .lock()
            .map_err(|_| RpcError::internal("Search lock poisoned"))?;
        if slot
            .as_ref()
            .is_some_and(|job| job.status().state == "running")
        {
            return Err(RpcError::internal(
                "A recording area search is already running",
            ));
        }
        let job = Arc::new(Job {
            id: Uuid::new_v4().to_string(),
            camera_id: request.camera_id.clone(),
            masks,
            status: Mutex::new(Status {
                state: "running",
                progress: 0,
                skipped_files: 0,
                sampled_frames: 0,
                hits: Vec::new(),
                picture_b64: None,
                picture_at_ms: None,
                aspect: 4.0 / 3.0,
                message: String::new(),
            }),
            last_poll: Mutex::new(Instant::now()),
            cancelled: std::sync::atomic::AtomicBool::new(false),
        });
        *slot = Some(Arc::clone(&job));
        let id = job.id.clone();
        tokio::task::spawn_blocking(move || {
            let result = (|| {
                let segments = {
                    let conn = db
                        .lock()
                        .map_err(|_| "Recording index unavailable".to_owned())?;
                    segments_in_range(
                        &conn,
                        &request.camera_id,
                        request.start_ms,
                        request.end_ms,
                        segment_ms,
                        MAX_FILES + 1,
                    )
                };
                if segments.len() > MAX_FILES {
                    return Err("Too many recording files. Narrow the time range.".into());
                }
                match area.as_deref() {
                    Some(area) => search(&job, &request, &segments, area),
                    None => load_picture(&job, &request, &segments),
                }
            })();
            let mut status = job.status();
            if job.stopped() {
                status.state = "cancelled";
                status.picture_b64 = None;
            } else if let Err(error) = result {
                status.state = "failed";
                status.message = error;
            } else {
                status.state = "complete";
                if status.message.is_empty() {
                    status.progress = 100;
                }
            }
        });
        Ok(json!({"job_id": id}))
    }

    pub(super) fn poll(
        &self,
        params: &Value,
        masks: &[PrivacyMask],
        cancel: bool,
    ) -> Result<Value, RpcError> {
        let slot = self
            .job
            .lock()
            .map_err(|_| RpcError::internal("Search lock poisoned"))?;
        let job = slot
            .as_ref()
            .filter(|job| {
                params["job_id"].as_str() == Some(&job.id)
                    && params["camera_id"].as_str() == Some(&job.camera_id)
            })
            .ok_or_else(|| RpcError::invalid_params("Search no longer available"))?;
        if job.masks != masks {
            job.cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(RpcError::internal(
                "Camera privacy masks changed. Load a new picture.",
            ));
        }
        if cancel {
            job.cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        *job.last_poll.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
        let status = job.status();
        serde_json::to_value(&*status).map_err(|e| RpcError::internal(e.to_string()))
    }
}

/// Find the moments something changed inside `area` (pixels of the small picture).
fn search(
    job: &Job,
    request: &Request,
    segments: &[PlaybackSegment],
    area: &[usize],
) -> Result<(), String> {
    let mut comparison = Comparison::default();
    let mut previous: Option<&PlaybackSegment> = None;
    let mut last_at = request.start_ms - 1;
    for segment in segments {
        if job.stopped() {
            break;
        }
        if previous.is_none_or(|prev| {
            prev.end_ts != segment.start_ts
                || run_of(&prev.path) != run_of(&segment.path)
                || run_of(&segment.path).is_none()
        }) {
            comparison.reset();
        }
        previous = Some(segment);
        job.progress(request, segment.start_ts);
        let from = request.start_ms.max(segment.start_ts).max(last_at + 1);
        let to = request.end_ms.min(segment.end_ts);
        if from >= to {
            continue;
        }
        let result = read_frames(segment, from, to, job, SAMPLE_MS, |at, pixels, _| {
            last_at = at;
            job.status().sampled_frames += 1;
            comparison.sample(at, pixels, area);
            if comparison.hits.len() >= MAX_HITS {
                job.status().message =
                    format!("Stopped at {MAX_HITS} changes. Narrow the time range.");
                return false;
            }
            job.progress(request, at);
            true
        });
        if let Err(error) = result {
            tracing::warn!(%error, "Recording area search could not read a segment");
            job.status().skipped_files += 1;
            comparison.reset();
        }
        if comparison.hits.len() >= MAX_HITS {
            break;
        }
    }
    let mut status = job.status();
    status.hits = comparison.hits;
    if status.sampled_frames == 0 && !job.stopped() {
        return Err("No readable recording pictures in this time range".into());
    }
    Ok(())
}

/// The first recorded picture of the range, in colour, for drawing the area on.
fn load_picture(job: &Job, request: &Request, segments: &[PlaybackSegment]) -> Result<(), String> {
    let masks = MaskRaster::new(&job.masks, PICTURE.width as u32, PICTURE.height as u32);
    for segment in segments {
        if job.stopped() {
            return Ok(());
        }
        let from = request.start_ms.max(segment.start_ts);
        let to = request.end_ms.min(segment.end_ts);
        if from >= to {
            continue;
        }
        let mut taken = None;
        let read = read_pictures(
            segment,
            from,
            to,
            job,
            SAMPLE_MS,
            PICTURE,
            |at, pixels, aspect| {
                taken = Some((at, pixels, aspect));
                false
            },
        );
        let picture = read.and_then(|()| {
            taken
                .map(|(at, pixels, aspect)| Ok((at, masked_jpeg(pixels, &masks)?, aspect)))
                .transpose()
        });
        match picture {
            Ok(Some((at, jpeg, aspect))) => {
                let mut status = job.status();
                status.sampled_frames = 1;
                status.picture_b64 = Some(base64::engine::general_purpose::STANDARD.encode(jpeg));
                status.aspect = aspect;
                status.picture_at_ms = Some(at);
                return Ok(());
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "Recording area search could not load a picture");
                job.status().skipped_files += 1;
            }
        }
    }
    if job.stopped() {
        return Ok(());
    }
    Err("No readable recording pictures in this time range".into())
}

/// Historical masks are already baked into the video. The current masks are
/// drawn as well, before the picture is encoded and leaves the recorder.
fn masked_jpeg(mut pixels: Vec<u8>, masks: &MaskRaster) -> Result<Vec<u8>, String> {
    const ROW: usize = PICTURE.width * PICTURE.bytes;
    for (y, row) in pixels.as_chunks_mut::<ROW>().0.iter_mut().enumerate() {
        for &(start, end) in masks.row(y as u32) {
            // A mask that could not be drawn must not let the picture out.
            row.get_mut(start as usize * PICTURE.bytes..end as usize * PICTURE.bytes)
                .ok_or("Privacy mask outside the picture")?
                .fill(0);
        }
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, PICTURE_QUALITY)
        .encode(
            &pixels,
            PICTURE.width as u32,
            PICTURE.height as u32,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| e.to_string())?;
    Ok(jpeg)
}

struct Pipeline(gst::Pipeline);

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

/// The small grey pictures the search compares; see `read_pictures`.
fn read_frames(
    segment: &PlaybackSegment,
    from: i64,
    to: i64,
    job: &Job,
    sample_ms: i64,
    consume: impl FnMut(i64, Vec<u8>, f64) -> bool,
) -> Result<(), String> {
    read_pictures(segment, from, to, job, sample_ms, SEARCH, consume)
}

/// Decode one file at a time. Use stream time (rather than raw PTS) for
/// later Matroska fragments whose timestamps continue the recording run.
fn read_pictures(
    segment: &PlaybackSegment,
    from: i64,
    to: i64,
    job: &Job,
    sample_ms: i64,
    format: Format,
    mut consume: impl FnMut(i64, Vec<u8>, f64) -> bool,
) -> Result<(), String> {
    let path = crate::pipeline::builder::gst_quote(&segment.path);
    let Format {
        name,
        bytes,
        width,
        height,
        scaling,
    } = format;
    let description = format!(
        "filesrc location=\"{path}\" ! matroskademux name=demux demux.video_0 ! decodebin name=decode ! \
         videoscale name=scale method={scaling} add-borders=false ! videoconvert ! \
         video/x-raw,format={name},width={width},height={height} ! \
         appsink name=frames sync=false max-buffers=2 drop=false"
    );
    let pipeline = Pipeline(
        gst::parse::launch(&description)
            .map_err(|e| e.to_string())?
            .downcast::<gst::Pipeline>()
            .map_err(|_| "Invalid search pipeline")?,
    );
    // Most software video decoders expose this property. Keep the search
    // from using all cores while camera recording and live view continue.
    let decode = pipeline
        .0
        .by_name("decode")
        .and_then(|element| element.downcast::<gst::Bin>().ok())
        .ok_or("Missing search decoder")?;
    decode.connect_deep_element_added(|_, _, element| {
        if element
            .find_property("max-threads")
            .is_some_and(|property| {
                property.value_type() == i32::static_type()
                    && property.flags().contains(gst::glib::ParamFlags::WRITABLE)
            })
        {
            element.set_property("max-threads", 2_i32);
        }
    });
    let sink = pipeline
        .0
        .by_name("frames")
        .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
        .ok_or("Missing search appsink")?;
    let scale_input = pipeline
        .0
        .by_name("scale")
        .and_then(|scale| scale.static_pad("sink"))
        .ok_or("Missing search scaler")?;
    // The decoder still needs inter-frame references. Drop extra decoded
    // pictures before scaling/conversion, retaining real timestamps and gaps.
    let last = Mutex::new(None::<gst::ClockTime>);
    scale_input
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                let mut last = last.lock().unwrap_or_else(|p| p.into_inner());
                if info
                    .event()
                    .is_some_and(|event| event.type_() == gst::EventType::Segment)
                {
                    *last = None;
                }
                if let Some(pts) = info.buffer().and_then(|buffer| buffer.pts()) {
                    if last.is_some_and(|before| {
                        pts >= before
                            && pts - before < gst::ClockTime::from_mseconds(sample_ms as u64)
                    }) {
                        return gst::PadProbeReturn::Drop;
                    }
                    *last = Some(pts);
                }
                gst::PadProbeReturn::Ok
            },
        )
        .ok_or("Could not limit search frame rate")?;
    let bus = pipeline.0.bus().ok_or("Missing search bus")?;
    pipeline
        .0
        .set_state(gst::State::Paused)
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if job.stopped() {
            return Ok(());
        }
        let (result, state, _) = pipeline.0.state(gst::ClockTime::from_mseconds(100));
        result.map_err(|e| e.to_string())?;
        if state == gst::State::Paused {
            break;
        }
        if Instant::now() > deadline {
            return Err("Recording preroll timed out".into());
        }
    }
    if from > segment.start_ts
        && pipeline
            .0
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_mseconds((from - segment.start_ts) as u64),
            )
            .is_err()
    {
        // A growing segment may be readable before it is seekable. Its
        // pictures are still clipped to the requested range below.
        tracing::debug!("Search seek unavailable, reading from the file's start");
    }
    pipeline
        .0
        .set_state(gst::State::Playing)
        .map_err(|e| e.to_string())?;
    let mut last_frame = Instant::now();
    let mut next_sample = from;
    while !job.stopped() {
        if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error]) {
            return Err(format!("{:?}", message.view()));
        }
        let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) else {
            if sink.is_eos() {
                break;
            }
            if last_frame.elapsed() > Duration::from_secs(10) {
                return Err("Recording decode timed out".into());
            }
            continue;
        };
        last_frame = Instant::now();
        let buffer = sample.buffer().ok_or("Missing decoded buffer")?;
        let pts = buffer.pts().ok_or("Missing decoded timestamp")?;
        let stream = sample
            .segment()
            .and_then(|seg| seg.downcast_ref::<gst::ClockTime>()?.to_stream_time(pts))
            .unwrap_or(pts);
        let at = segment.start_ts.saturating_add(stream.mseconds() as i64);
        if at >= to {
            break;
        }
        if at < next_sample {
            continue;
        }
        let info =
            gstreamer_video::VideoInfo::from_caps(sample.caps().ok_or("Missing decoded caps")?)
                .map_err(|e| e.to_string())?;
        let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
            .map_err(|e| e.to_string())?;
        let stride = usize::try_from(
            *frame
                .plane_stride()
                .first()
                .ok_or("Missing search stride")?,
        )
        .map_err(|_| "Invalid search stride")?;
        let plane = frame.plane_data(0).map_err(|e| e.to_string())?;
        let row_bytes = width * bytes;
        if stride < row_bytes || plane.len() < stride * (height - 1) + row_bytes {
            return Err("Incomplete search picture".into());
        }
        let pixels = plane
            .chunks(stride)
            .take(height)
            .flat_map(|row| row.iter().take(row_bytes).copied())
            .collect();
        let par = info.par();
        let aspect = width as f64 / height as f64 * f64::from(par.numer()) / f64::from(par.denom());
        if !consume(at, pixels, aspect) {
            break;
        }
        next_sample = at.saturating_add(sample_ms);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn original_changed(before: &[u8], after: &[u8], area: &[usize]) -> bool {
        !area.is_empty()
            && area
                .iter()
                .filter(|&&i| {
                    before
                        .get(i)
                        .zip(after.get(i))
                        .is_some_and(|(a, b)| a.abs_diff(*b) >= 20)
                })
                .count()
                >= area.len().div_ceil(20)
    }

    fn paint(frame: &mut [u8], x: usize, y: usize, width: usize, height: usize, value: u8) {
        for row in frame.chunks_mut(WIDTH).skip(y).take(height) {
            row[x..x + width].fill(value);
        }
    }

    #[test]
    fn brief_movement_between_original_samples_is_found() {
        let indices: Vec<_> = (0..WIDTH * HEIGHT).collect();
        let background = vec![64; WIDTH * HEIGHT];
        let mut moving = background.clone();
        paint(&mut moving, 40, 40, 80, 64, 180);
        assert!(original_changed(&background, &moving, &indices));
        let mut comparison = Comparison::default();
        let mut original_previous = None;
        let mut original_hits = 0;
        for at in (0..=1000).step_by(100) {
            let frame = if (200..400).contains(&at) {
                &moving
            } else {
                &background
            };
            if at % 500 == 0 {
                if original_previous
                    .is_some_and(|prev: &Vec<u8>| original_changed(prev, frame, &indices))
                {
                    original_hits += 1;
                }
                original_previous = Some(frame);
            }
            comparison.sample(at, frame.clone(), &indices);
        }
        assert_eq!(original_hits, 0);
        assert_eq!(
            comparison.hits,
            [Hit {
                start_ms: 0,
                end_ms: 800
            }]
        );
    }

    #[test]
    fn small_objects_count_without_finding_sparse_noise() {
        let indices: Vec<_> = (0..WIDTH * HEIGHT).collect();
        let background = vec![64; WIDTH * HEIGHT];
        let mut moving = background.clone();
        // Straddle both tile boundaries, with only 64 changed pixels.
        paint(&mut moving, 100, 100, 8, 8, 150);
        assert!(!original_changed(&background, &moving, &indices));
        assert!(changed(&background, &moving, &indices));
        // A 4x4 patch inside one tile is the smallest compact change found.
        let mut patch = background.clone();
        paint(&mut patch, 202, 98, 4, 4, 20);
        assert!(changed(&background, &patch, &indices));
        let mut noise = background.clone();
        for y in (0..HEIGHT).step_by(TILE) {
            for x in (0..WIDTH).step_by(TILE) {
                noise[y * WIDTH + x] = 100;
            }
        }
        assert!(!changed(&background, &noise, &indices));
        // Compression noise at a keyframe: many changed pixels in one tile,
        // but scattered and in both directions. Each pixel's neighbours
        // changed the other way or not at all.
        let mut keyframe = background.clone();
        for (y, row) in keyframe.chunks_mut(WIDTH).enumerate().skip(96).take(16) {
            for (x, pixel) in row.iter_mut().enumerate().skip(96).take(16) {
                *pixel = if (x + y) % 2 == 0 { 100 } else { 30 };
            }
        }
        for (y, row) in keyframe.chunks_mut(WIDTH).enumerate().skip(160).take(8) {
            for (x, pixel) in row.iter_mut().enumerate().skip(160).take(8) {
                if (x + y) % 2 == 0 {
                    *pixel = 100;
                }
            }
        }
        assert!(!changed(&background, &keyframe, &indices));
    }

    #[test]
    fn rolling_reference_retains_sensitivity_to_gradual_change() {
        let indices: Vec<_> = (0..WIDTH * HEIGHT).collect();
        let mut comparison = Comparison::default();
        let mut previous = vec![64; WIDTH * HEIGHT];
        comparison.sample(0, previous.clone(), &indices);
        for (at, value) in [(200, 72), (400, 80), (600, 88)] {
            let mut frame = vec![64; WIDTH * HEIGHT];
            paint(&mut frame, 40, 40, 80, 64, value);
            assert!(!changed(&previous, &frame, &indices));
            comparison.sample(at, frame.clone(), &indices);
            previous = frame;
        }
        assert_eq!(
            comparison.hits,
            [Hit {
                start_ms: 0,
                end_ms: 600
            }]
        );
        comparison.reset();
        comparison.sample(800, vec![64; WIDTH * HEIGHT], &indices);
        assert_eq!(comparison.hits.len(), 1);
        assert_eq!(comparison.hits[0].end_ms, 600);
    }

    #[test]
    fn common_lighting_shifts_are_reduced_but_local_shadows_can_count() {
        let indices: Vec<_> = (0..WIDTH * HEIGHT).collect();
        let background: Vec<u8> = (0..WIDTH * HEIGHT).map(|i| 70 + (i % 90) as u8).collect();
        let brighter: Vec<_> = background.iter().map(|&v| v + 35).collect();
        let darker: Vec<_> = background.iter().map(|&v| v - 35).collect();
        assert!(original_changed(&background, &brighter, &indices));
        assert!(original_changed(&background, &darker, &indices));
        assert!(!changed(&background, &brighter, &indices));
        assert!(!changed(&background, &darker, &indices));
        // Black pixels already baked into the recording must not turn into
        // changed pixels when the estimated shift is subtracted.
        let mut masked_before = background.clone();
        let mut masked_after = brighter.clone();
        paint(&mut masked_before, 0, 0, WIDTH / 4, HEIGHT, 0);
        paint(&mut masked_after, 0, 0, WIDTH / 4, HEIGHT, 0);
        assert!(!changed(&masked_before, &masked_after, &indices));
        let mut moving = brighter.clone();
        paint(&mut moving, 100, 100, 8, 8, 250);
        assert!(changed(&background, &moving, &indices));
        let mut shadow = background.clone();
        for row in shadow.chunks_mut(WIDTH).take(64) {
            for pixel in &mut row[..64] {
                *pixel -= 35;
            }
        }
        assert!(original_changed(&background, &shadow, &indices));
        assert!(changed(&background, &shadow, &indices));

        // A large object/occlusion filling more than half of the rectangle
        // should still be found when the rest of the picture is unchanged.
        let occluded: Vec<_> = background
            .iter()
            .enumerate()
            .map(|(i, &v)| if i % WIDTH < 200 { v + 60 } else { v })
            .collect();
        assert!(original_changed(&background, &occluded, &indices));
        assert!(changed(&background, &occluded, &indices));
    }

    #[test]
    #[ignore = "manual timing comparison using generated H.264 video"]
    fn compare_search_timings() {
        gst::init().unwrap();
        let path =
            std::env::temp_dir().join(format!("motion-search-timing-{}.mkv", Uuid::new_v4()));
        let quoted = crate::pipeline::builder::gst_quote(path.to_str().unwrap());
        let pipeline = Pipeline(
            gst::parse::launch(&format!(
                "videotestsrc num-buffers=250 pattern=ball ! \
             video/x-raw,format=I420,width=1280,height=720,framerate=25/1 ! \
             x264enc speed-preset=ultrafast tune=zerolatency key-int-max=25 ! \
             h264parse ! matroskamux ! filesink location=\"{quoted}\""
            ))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap(),
        );
        pipeline.0.set_state(gst::State::Playing).unwrap();
        let message = pipeline
            .0
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(30),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        assert_eq!(message.type_(), gst::MessageType::Eos);
        drop(pipeline);
        let segment = PlaybackSegment {
            path: path.to_str().unwrap().into(),
            start_ts: 0,
            end_ts: 10_000,
        };
        let indices: Vec<_> = (0..WIDTH * HEIGHT).collect();
        for _ in 0..3 {
            for (interval, compare) in [
                (500, false),
                (SAMPLE_MS, false),
                (500, true),
                (SAMPLE_MS, true),
            ] {
                let mut original_previous: Option<Vec<u8>> = None;
                let mut original_hits = 0;
                let mut comparison = Comparison::default();
                let mut samples = 0;
                let start = Instant::now();
                read_frames(&segment, 0, 10_000, &job(), interval, |at, frame, _| {
                    samples += 1;
                    if compare && interval == 500 {
                        if original_previous
                            .as_ref()
                            .is_some_and(|prev| original_changed(prev, &frame, &indices))
                        {
                            original_hits += 1;
                        }
                        original_previous = Some(frame);
                    } else if compare {
                        comparison.sample(at, frame, &indices);
                    }
                    true
                })
                .unwrap();
                println!("interval={interval}ms compare={compare} samples={samples} elapsed={:?} original_changed_pairs={original_hits} moments={}", start.elapsed(), comparison.hits.len());
            }
        }
        // Compare the worst case for early exit: a static full-frame selection.
        let frame: Vec<u8> = (0..WIDTH * HEIGHT).map(|i| (i % 256) as u8).collect();
        for (name, detector) in [
            (
                "original",
                original_changed as fn(&[u8], &[u8], &[usize]) -> bool,
            ),
            ("new", changed),
        ] {
            let start = Instant::now();
            for _ in 0..1000 {
                assert!(!std::hint::black_box(detector(
                    std::hint::black_box(&frame),
                    std::hint::black_box(&frame),
                    std::hint::black_box(&indices)
                )));
            }
            println!(
                "{name}: 1000 static full-frame comparisons {:?}",
                start.elapsed()
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    fn area() -> Area {
        Area {
            left: 0.0,
            top: 0.0,
            right: 0.5,
            bottom: 1.0,
        }
    }

    fn request(start_ms: i64, end_ms: i64) -> Request {
        Request {
            camera_id: "cam".into(),
            start_ms,
            end_ms,
            area: Some(area()),
        }
    }

    /// What a job runs, with an area or without one.
    fn scan(
        job: &Job,
        request: &Request,
        segments: &[PlaybackSegment],
        area: Option<&[usize]>,
        _masks: &MaskRaster,
    ) -> Result<(), String> {
        match area {
            Some(area) => search(job, request, segments, area),
            None => load_picture(job, request, segments),
        }
    }

    fn picture(job: &Job) -> image::RgbImage {
        let encoded = job.status().picture_b64.clone().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        image::load_from_memory(&bytes).unwrap().to_rgb8()
    }

    fn job() -> Job {
        Job {
            id: "test".into(),
            camera_id: "cam".into(),
            masks: vec![],
            status: Mutex::new(Status {
                state: "running",
                progress: 0,
                skipped_files: 0,
                sampled_frames: 0,
                hits: vec![],
                picture_b64: None,
                picture_at_ms: None,
                aspect: 1.0,
                message: String::new(),
            }),
            last_poll: Mutex::new(Instant::now()),
            cancelled: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[test]
    fn only_changes_inside_the_unmasked_rectangle_count() {
        let mask = PrivacyMask::rect(0.0, 0.0, 0.25, 1.0);
        let indices = area().pixels(&MaskRaster::new(&[mask], WIDTH as u32, HEIGHT as u32));
        let before = vec![0; WIDTH * HEIGHT];
        let mut after = before.clone();
        for row in after.chunks_mut(WIDTH) {
            row[..WIDTH / 4].fill(255); // current privacy mask
            row[WIDTH / 2..].fill(255); // outside the search rectangle
        }
        assert!(!changed(&before, &after, &indices));
        for row in after.chunks_mut(WIDTH) {
            row[WIDTH / 4..WIDTH / 2].fill(15); // small compression changes
        }
        assert!(!changed(&before, &after, &indices));
        for row in after.chunks_mut(WIDTH) {
            row[WIDTH / 4..WIDTH / 4 + 24].fill(120);
        }
        assert!(changed(&before, &after, &indices));
    }

    #[test]
    fn adjacent_changes_merge_and_gaps_break_the_comparison() {
        let mut comparison = Comparison::default();
        let indices = [0];
        for (at, value) in [(1000, 0), (1500, 100), (2000, 200), (5000, 0), (5500, 100)] {
            comparison.sample(at, vec![value], &indices);
        }
        comparison.reset(); // an indexed gap, even if shorter than the sample interval
        comparison.sample(6000, vec![0], &indices);
        assert_eq!(
            comparison.hits,
            [
                Hit {
                    start_ms: 1000,
                    end_ms: 2000
                },
                Hit {
                    start_ms: 5000,
                    end_ms: 5500
                },
            ]
        );
    }

    #[test]
    fn a_cancelled_or_abandoned_job_does_not_decode() {
        let cancelled = job();
        cancelled
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let segments = [PlaybackSegment {
            path: "not-a-file".into(),
            start_ts: 0,
            end_ts: 1000,
        }];
        let raster = MaskRaster::new(&[], WIDTH as u32, HEIGHT as u32);
        scan(
            &cancelled,
            &request(0, 1000),
            &segments,
            Some(&[0]),
            &raster,
        )
        .unwrap();
        assert_eq!(cancelled.status().skipped_files, 0);
        assert_eq!(cancelled.status().sampled_frames, 0);
        let abandoned = job();
        *abandoned.last_poll.lock().unwrap() =
            Instant::now() - IDLE_TIMEOUT - Duration::from_secs(1);
        assert!(abandoned.stopped());
    }

    #[tokio::test]
    async fn jobs_validate_range_and_camera_and_can_cancel_while_queued() {
        let search = MotionSearch::default();
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        let invalid = json!({"camera_id": "cam", "start_ms": 0, "end_ms": MAX_RANGE_MS + 1});
        assert!(search.start(&invalid, vec![], db.clone(), 60_000).is_err());
        let params = json!({"camera_id": "cam", "start_ms": 0, "end_ms": 1000});
        let job_params = {
            // Hold the index briefly to make cancellation before decoding deterministic.
            let _conn = db.lock().unwrap();
            let started = search.start(&params, vec![], db.clone(), 60_000).unwrap();
            let id = &started["job_id"];
            assert!(search.start(&params, vec![], db.clone(), 60_000).is_err());
            assert!(search
                .poll(&json!({"camera_id": "other", "job_id": id}), &[], false)
                .is_err());
            let job_params = json!({"camera_id": "cam", "job_id": id});
            search.poll(&job_params, &[], true).unwrap();
            job_params
        };
        for _ in 0..100 {
            if search.poll(&job_params, &[], false).unwrap()["state"] == "cancelled" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("The cancelled search must release the decoder slot");
    }

    // Real H.264 Matroska, using the same format as USB recordings. The
    // software encoder is used solely to generate this test fixture.
    fn fixture(path: &str, offset_ms: u64, masked: bool) {
        let path = crate::pipeline::builder::gst_quote(path);
        let pipeline = Pipeline(gst::parse::launch(&format!(
            "appsrc name=src format=time caps=video/x-raw,format=GRAY8,width=64,height=48,framerate=10/1 ! \
             videoconvert ! x264enc speed-preset=ultrafast tune=zerolatency key-int-max=10 ! \
             h264parse ! matroskamux ! filesink location=\"{path}\""
        )).unwrap().downcast::<gst::Pipeline>().unwrap());
        let src = pipeline
            .0
            .by_name("src")
            .unwrap()
            .downcast::<gstreamer_app::AppSrc>()
            .unwrap();
        pipeline.0.set_state(gst::State::Playing).unwrap();
        for frame in 0..40 {
            let mut data = vec![32; 64 * 48];
            for row in data.chunks_mut(64) {
                if frame >= 10 {
                    row[40..52].fill(200);
                }
                if masked {
                    row[..32].fill(0);
                } else if frame >= 20 {
                    row[..12].fill(200);
                }
            }
            let mut buffer = gst::Buffer::from_mut_slice(data);
            let writable = buffer.get_mut().unwrap();
            writable.set_pts(gst::ClockTime::from_mseconds(offset_ms + frame * 100));
            writable.set_duration(gst::ClockTime::from_mseconds(100));
            src.push_buffer(buffer).unwrap();
        }
        src.end_of_stream().unwrap();
        let message = pipeline
            .0
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(10),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        assert_eq!(message.type_(), gst::MessageType::Eos);
    }

    #[test]
    fn a_mask_baked_into_a_later_recording_fragment_stays_quiet() {
        gst::init().unwrap();
        let path =
            std::env::temp_dir().join(format!("motion-search-masked-{}.mkv", Uuid::new_v4()));
        fixture(path.to_str().unwrap(), 6000, true);
        let segment = PlaybackSegment {
            path: path.to_str().unwrap().into(),
            start_ts: 16_000,
            end_ts: 20_000,
        };
        let raster = MaskRaster::new(&[], WIDTH as u32, HEIGHT as u32);
        let masked = job();
        let indices = area().pixels(&raster);
        scan(
            &masked,
            &request(16_000, 20_000),
            std::slice::from_ref(&segment),
            Some(&indices),
            &raster,
        )
        .unwrap();
        assert_eq!(masked.status().sampled_frames, 20);
        assert!(masked.status().hits.is_empty());
        let visible = job();
        let indices = Area {
            left: 0.5,
            right: 1.0,
            ..area()
        }
        .pixels(&raster);
        scan(
            &visible,
            &request(16_000, 20_000),
            &[segment],
            Some(&indices),
            &raster,
        )
        .unwrap();
        assert_eq!(
            visible.status().hits,
            [Hit {
                start_ms: 16_800,
                end_ms: 17_400
            }]
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn saved_h264_frames_respect_range_area_and_preview_masks() {
        gst::init().unwrap();
        let path = std::env::temp_dir().join(format!("motion-search-{}.mkv", Uuid::new_v4()));
        let path_str = path.to_str().unwrap();
        fixture(path_str, 0, false);
        let segments = [
            PlaybackSegment {
                path: path_str.into(),
                start_ts: 10_000,
                end_ts: 14_000,
            },
            PlaybackSegment {
                path: path_str.into(),
                start_ts: 20_000,
                end_ts: 24_000,
            },
        ];
        let raster = MaskRaster::new(&[], WIDTH as u32, HEIGHT as u32);
        let indices = area().pixels(&raster);
        let interrupted = job();
        let mut received = 0;
        read_frames(
            &segments[0],
            10_000,
            14_000,
            &interrupted,
            SAMPLE_MS,
            |_, _, _| {
                received += 1;
                interrupted
                    .cancelled
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                true
            },
        )
        .unwrap();
        assert_eq!(received, 1);

        let full = job();
        scan(
            &full,
            &request(10_000, 24_000),
            &segments,
            Some(&indices),
            &raster,
        )
        .unwrap();
        assert_eq!(full.status().sampled_frames, 40);
        assert_eq!(
            full.status().hits,
            [
                Hit {
                    start_ms: 11_800,
                    end_ms: 12_400
                },
                Hit {
                    start_ms: 21_800,
                    end_ms: 22_400
                },
            ]
        );
        let limited = job();
        scan(
            &limited,
            &request(11_200, 11_900),
            &segments,
            Some(&indices),
            &raster,
        )
        .unwrap();
        assert!(limited.status().sampled_frames > 0);
        assert!(limited.status().hits.is_empty());
        let masked = MaskRaster::new(
            &[PrivacyMask::rect(0.0, 0.0, 0.5, 1.0)],
            WIDTH as u32,
            HEIGHT as u32,
        );
        let masked_search = job();
        let all_visible = Area {
            right: 1.0,
            ..area()
        }
        .pixels(&masked);
        scan(
            &masked_search,
            &request(10_000, 14_000),
            &segments,
            Some(&all_visible),
            &masked,
        )
        .unwrap();
        assert_eq!(
            masked_search.status().hits,
            [Hit {
                start_ms: 10_800,
                end_ms: 11_400
            }]
        );
        let preview = Job {
            masks: vec![PrivacyMask::rect(0.0, 0.0, 0.5, 1.0)],
            ..job()
        };
        scan(&preview, &request(12_000, 13_000), &segments, None, &masked).unwrap();
        let shown = picture(&preview);
        assert_eq!(shown.dimensions(), (960, 540));
        // A few columns at the edge are left out: JPEG blurs across it.
        assert!(shown
            .enumerate_pixels()
            .filter(|(x, _, _)| *x < 470)
            .all(|(_, _, pixel)| pixel.0.iter().all(|&value| value < 8)));
        assert!(shown
            .rows()
            .all(|row| row.skip(490).any(|pixel| pixel.0.iter().all(|&v| v > 100))));
        std::fs::remove_file(path).unwrap();
    }

    /// A still H.264 recording: left red, right blue, `width`×`height`.
    fn colour_fixture(path: &str, width: u32, height: u32) {
        let path = crate::pipeline::builder::gst_quote(path);
        let half = width / 2;
        let pipeline = Pipeline(
            gst::parse::launch(&format!(
                "videotestsrc num-buffers=10 pattern=solid-color foreground-color=0xffff0000 ! \
                 video/x-raw,format=I420,width={half},height={height},framerate=10/1 ! mix.sink_0 \
                 videotestsrc num-buffers=10 pattern=solid-color foreground-color=0xff0000ff ! \
                 video/x-raw,format=I420,width={half},height={height},framerate=10/1 ! mix.sink_1 \
                 compositor name=mix sink_1::xpos={half} ! \
                 video/x-raw,format=I420,width={width},height={height} ! \
                 x264enc speed-preset=ultrafast tune=zerolatency key-int-max=10 ! \
                 h264parse ! matroskamux ! filesink location=\"{path}\""
            ))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap(),
        );
        pipeline.0.set_state(gst::State::Playing).unwrap();
        let message = pipeline
            .0
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(10),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        assert_eq!(message.type_(), gst::MessageType::Eos, "{message:?}");
    }

    #[test]
    fn the_loaded_picture_has_the_recordings_colours_shape_and_masks() {
        gst::init().unwrap();
        for (width, height) in [(640, 360), (640, 480)] {
            let path =
                std::env::temp_dir().join(format!("motion-search-colour-{}.mkv", Uuid::new_v4()));
            colour_fixture(path.to_str().unwrap(), width, height);
            let segments = [PlaybackSegment {
                path: path.to_str().unwrap().into(),
                start_ts: 0,
                end_ts: 1_000,
            }];
            let preview = Job {
                masks: vec![PrivacyMask::rect(0.0, 0.0, 1.0, 0.25)],
                ..job()
            };
            let started = Instant::now();
            load_picture(&preview, &request(0, 1_000), &segments).unwrap();
            println!(
                "{width}x{height}: {:?}, {} characters",
                started.elapsed(),
                preview.status().picture_b64.as_ref().unwrap().len()
            );
            let shape = preview.status().aspect;
            assert!((shape - f64::from(width) / f64::from(height)).abs() < 0.01);
            let shown = picture(&preview);
            let [red, green, blue] = shown.get_pixel(200, 400).0;
            assert!(red > 180 && green < 60 && blue < 60, "{red} {green} {blue}");
            let [red, green, blue] = shown.get_pixel(760, 400).0;
            assert!(blue > 180 && green < 60 && red < 60, "{red} {green} {blue}");
            for x in [20, 200, 760, 940] {
                assert!(shown.get_pixel(x, 60).0.iter().all(|&value| value < 8));
            }
            std::fs::remove_file(path).unwrap();
        }
    }
}
