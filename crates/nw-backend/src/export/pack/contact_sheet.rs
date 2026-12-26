//! An evidence pack's `contact-sheet.jpg`: a grid of stills from the pack's
//! cameras, each labelled with its camera and the recorded time of that
//! picture, so a reader sees at a glance what the clips hold.
//!
//! Stills are decoded from the camera's recordings (read only, on the CPU,
//! two decoder threads), at the times of the events recorded in the range
//! and else spread over the clip: up to [`PER_CAMERA`] per camera and
//! [`MAX_TILES`] in all, each within [`STILL_TIMEOUT`] and all within
//! [`BUDGET`]. Recordings already carry the privacy masks. A camera whose
//! exports are watermarked gets its watermark drawn on its stills instead
//! of the plain label, and a still that cannot be watermarked is left out.
//! When no still can be made the pack has no contact sheet, and its summary
//! says why: the sheet never fails a pack.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gstreamer::prelude::*;
use image::RgbImage;

use crate::export::watermark::{Made, Position, Stamper, Watermark};
use crate::playback::session::PlaybackSegment;

/// The sheet's file in the pack.
pub const FILE: &str = "contact-sheet.jpg";
/// Stills per camera, and on one sheet.
pub const PER_CAMERA: usize = 3;
pub const MAX_TILES: usize = 24;
/// Each still's size: large enough for a readable label.
pub const TILE_WIDTH: u32 = 640;
pub const TILE_HEIGHT: u32 = 360;
/// Tiles across the sheet, at most.
const COLUMNS: usize = 4;
/// Space between tiles, and around them.
const GAP: u32 = 8;
/// Longest wait for one still, and for all of them.
pub const STILL_TIMEOUT: Duration = Duration::from_secs(10);
pub const BUDGET: Duration = Duration::from_secs(60);
/// Events closer together than this give one still.
const MIN_SPACING_MS: i64 = 2_000;
const JPEG_QUALITY: u8 = 85;

/// One camera of the sheet.
pub struct SheetCamera<'a> {
    pub name: &'a str,
    pub segments: &'a [PlaybackSegment],
    /// Recording time of the clip's first and last picture.
    pub first_ms: i64,
    pub last_ms: i64,
    /// When the camera's events in the range started.
    pub event_ms: Vec<i64>,
    /// The camera's export watermark, drawn on its stills.
    pub watermark: Option<&'a Watermark>,
}

/// When to take a camera's stills: its events within the clip (one per
/// [`MIN_SPACING_MS`]) first, then times spread over the clip, `count` in
/// all, in order.
pub fn still_times(first_ms: i64, last_ms: i64, event_ms: &[i64], count: usize) -> Vec<i64> {
    let last_ms = last_ms.max(first_ms);
    let near = |times: &[i64], at: i64| times.iter().any(|t| (t - at).abs() < MIN_SPACING_MS);
    let mut times: Vec<i64> = Vec::new();
    let mut events: Vec<i64> = event_ms
        .iter()
        .copied()
        .filter(|at| (first_ms..=last_ms).contains(at))
        .collect();
    events.sort_unstable();
    for at in events {
        if times.len() < count && !near(&times, at) {
            times.push(at);
        }
    }
    // Then evenly spread moments, each time the one farthest from the
    // stills already chosen, so the sheet covers the whole clip.
    let span = last_ms - first_ms;
    let wanted = count.max(1) as i64;
    let mut candidates: Vec<i64> = (0..wanted)
        .map(|k| first_ms + span * (2 * k + 1) / (2 * wanted))
        .collect();
    while times.len() < count {
        let distance = |at: i64| {
            times
                .iter()
                .map(|t| (t - at).abs())
                .min()
                .unwrap_or(i64::MAX)
        };
        let mut best: Option<(usize, i64)> = None;
        for (index, at) in candidates.iter().enumerate() {
            let away = distance(*at);
            if !near(&times, *at) && best.is_none_or(|(_, farthest)| away > farthest) {
                best = Some((index, away));
            }
        }
        let Some((index, _)) = best else {
            break;
        };
        times.push(candidates.remove(index));
    }
    times.sort_unstable();
    times
}

/// The overlay that labels a still: the camera and the picture's time.
fn label(camera_name: &str) -> Watermark {
    Watermark {
        camera_name: camera_name.to_owned(),
        site_name: String::new(),
        user: String::new(),
        made_ms: 0,
        made: Made::Timestamp,
        position: Position::BottomLeft,
        opacity: 90,
    }
}

/// Stops a still's pipeline when dropped.
struct Pipeline(gstreamer::Pipeline);

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gstreamer::State::Null);
    }
}

/// The picture of `segments` recorded at (or just after) `at_ms`, scaled to
/// a tile, and its recorded time.
pub fn still_at(
    segments: &[PlaybackSegment],
    at_ms: i64,
    timeout: Duration,
) -> Result<(RgbImage, i64), String> {
    let segment = segments
        .iter()
        .rfind(|segment| segment.start_ts <= at_ms)
        .or_else(|| segments.first())
        .ok_or("no recording at this time")?;
    gstreamer::init().map_err(|e| e.to_string())?;
    let path = crate::pipeline::builder::gst_quote(&segment.path);
    let description = format!(
        "filesrc location=\"{path}\" ! matroskademux name=demux demux.video_0 ! \
         decodebin name=decode ! videoconvert ! videoscale add-borders=true ! \
         video/x-raw,format=RGB,width={TILE_WIDTH},height={TILE_HEIGHT},pixel-aspect-ratio=1/1 ! \
         appsink name=still sync=false max-buffers=1 drop=false"
    );
    let pipeline =
        Pipeline(crate::pipeline::builder::build(&description).map_err(|e| e.to_string())?);
    // On the CPU, and not on every core: recording and live view go on.
    crate::pipeline::hwaccel::software_only_in(pipeline.0.upcast_ref());
    if let Some(decode) = pipeline
        .0
        .by_name("decode")
        .and_then(|element| element.downcast::<gstreamer::Bin>().ok())
    {
        decode.connect_deep_element_added(|_, _, element| {
            if element
                .find_property("max-threads")
                .is_some_and(|property| property.value_type() == i32::static_type())
            {
                element.set_property("max-threads", 2_i32);
            }
        });
    }
    let sink = pipeline
        .0
        .by_name("still")
        .and_then(|element| element.downcast::<gstreamer_app::AppSink>().ok())
        .ok_or("the still's sink is missing")?;
    let wait = gstreamer::ClockTime::from_mseconds(timeout.as_millis() as u64);
    pipeline
        .0
        .set_state(gstreamer::State::Paused)
        .map_err(|_| "the recording could not be opened")?;
    if pipeline.0.state(wait).0.is_err() {
        return Err("the recording could not be read".into());
    }
    let offset_ms = (at_ms - segment.start_ts).max(0) as u64;
    if offset_ms > 0 {
        pipeline
            .0
            .seek_simple(
                gstreamer::SeekFlags::FLUSH | gstreamer::SeekFlags::ACCURATE,
                gstreamer::ClockTime::from_mseconds(offset_ms),
            )
            .map_err(|_| "the recording could not be searched")?;
        if pipeline.0.state(wait).0.is_err() {
            return Err("the recording could not be read there".into());
        }
    }
    let sample = sink
        .try_pull_preroll(wait)
        .ok_or("no picture came in time")?;
    let buffer = sample.buffer().ok_or("no picture")?;
    let pts = buffer.pts().ok_or("a picture without a time")?;
    let stream = sample
        .segment()
        .and_then(|segment| {
            segment
                .downcast_ref::<gstreamer::ClockTime>()?
                .to_stream_time(pts)
        })
        .unwrap_or(pts);
    let picture_ms = segment.start_ts + stream.mseconds() as i64;
    let caps = sample.caps().ok_or("a picture without a format")?;
    let info = gstreamer_video::VideoInfo::from_caps(caps).map_err(|_| "unknown picture format")?;
    let map = buffer
        .map_readable()
        .map_err(|_| "the picture cannot be read")?;
    let stride = info
        .stride()
        .first()
        .and_then(|&stride| usize::try_from(stride).ok())
        .ok_or("the picture has no usable stride")?;
    let (width, height) = (info.width(), info.height());
    let row = width as usize * 3;
    let mut pixels = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        let start = y * stride;
        let line = map
            .as_slice()
            .get(start..start + row)
            .ok_or("the picture is shorter than its format says")?;
        pixels.extend_from_slice(line);
    }
    let image =
        RgbImage::from_raw(width, height, pixels).ok_or("the picture has the wrong size")?;
    Ok((image, picture_ms))
}

/// Draw the label (or the camera's watermark) on a still.
fn stamp(
    image: &mut RgbImage,
    camera_name: &str,
    picture_ms: i64,
    watermark: Option<&Watermark>,
) -> Result<(), String> {
    let overlay = watermark.cloned().unwrap_or_else(|| label(camera_name));
    Stamper::new(overlay).stamp_rgb(image, picture_ms)
}

/// The tiles laid out in a grid, in order, on a dark background.
pub fn grid(tiles: &[RgbImage]) -> Option<RgbImage> {
    if tiles.is_empty() {
        return None;
    }
    let columns = tiles.len().min(COLUMNS);
    let rows = tiles.len().div_ceil(columns);
    let width = columns as u32 * (TILE_WIDTH + GAP) + GAP;
    let height = rows as u32 * (TILE_HEIGHT + GAP) + GAP;
    let mut sheet = RgbImage::from_pixel(width, height, image::Rgb([24, 24, 24]));
    for (index, tile) in tiles.iter().enumerate() {
        let (column, row) = ((index % columns) as u32, (index / columns) as u32);
        let x = GAP + column * (TILE_WIDTH + GAP);
        let y = GAP + row * (TILE_HEIGHT + GAP);
        image::imageops::replace(&mut sheet, tile, i64::from(x), i64::from(y));
    }
    Some(sheet)
}

/// Make the contact sheet of `cameras` at `path`; how many stills it holds,
/// or why there is none. `progress` hears the fraction done.
pub fn make(
    cameras: &[SheetCamera<'_>],
    path: &std::path::Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<usize, String> {
    let deadline = Instant::now() + BUDGET;
    let per_camera = PER_CAMERA.min(MAX_TILES / cameras.len().max(1)).max(1);
    let wanted: Vec<(&SheetCamera<'_>, i64)> = cameras
        .iter()
        .flat_map(|camera| {
            still_times(
                camera.first_ms,
                camera.last_ms,
                &camera.event_ms,
                per_camera,
            )
            .into_iter()
            .map(move |at| (camera, at))
        })
        .take(MAX_TILES)
        .collect();
    if wanted.is_empty() {
        return Err("no clip to take stills from".into());
    }
    let mut tiles = Vec::new();
    let mut failures = 0;
    for (index, (camera, at)) in wanted.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            tracing::info!("Contact sheet: out of time; the sheet holds the stills made so far");
            break;
        }
        match still_at(camera.segments, *at, STILL_TIMEOUT.min(left)).and_then(|(mut image, ms)| {
            stamp(&mut image, camera.name, ms, camera.watermark)?;
            Ok(image)
        }) {
            Ok(image) => tiles.push(image),
            Err(error) => {
                failures += 1;
                tracing::info!(camera = camera.name, at_ms = at, %error, "Contact sheet: still left out");
            }
        }
        progress((index + 1) as f64 / wanted.len() as f64);
    }
    let Some(sheet) = grid(&tiles) else {
        return Err(if failures > 0 {
            "no still could be taken from the recordings".into()
        } else {
            "out of time before any still was taken".into()
        });
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
        .encode_image(&sheet)
        .map_err(|error| format!("the sheet could not be written: {error}"))?;
    std::fs::write(path, out).map_err(|error| format!("the sheet could not be saved: {error}"))?;
    Ok(tiles.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stills_follow_the_events_then_spread_over_the_clip() {
        // No events: spread evenly.
        assert_eq!(still_times(0, 60_000, &[], 3), [10_000, 30_000, 50_000]);
        // Events first (outside the clip and too close ones left out).
        assert_eq!(
            still_times(0, 60_000, &[45_000, 5_000, 5_500, 90_000], 3),
            [5_000, 30_000, 45_000]
        );
        assert_eq!(
            still_times(0, 60_000, &[1_000, 20_000, 40_000, 59_000], 3),
            [1_000, 20_000, 40_000]
        );
        // A clip of one picture.
        assert_eq!(still_times(7_000, 7_000, &[], 3), [7_000]);
    }

    #[test]
    fn tiles_are_laid_out_in_rows_of_four_and_labelled() {
        assert!(grid(&[]).is_none());
        let tile = || RgbImage::from_pixel(TILE_WIDTH, TILE_HEIGHT, image::Rgb([200, 200, 200]));
        let one = grid(&[tile()]).unwrap();
        assert_eq!(
            one.dimensions(),
            (TILE_WIDTH + 2 * GAP, TILE_HEIGHT + 2 * GAP)
        );
        let six = grid(&vec![tile(); 6]).unwrap();
        assert_eq!(
            six.dimensions(),
            (4 * (TILE_WIDTH + GAP) + GAP, 2 * (TILE_HEIGHT + GAP) + GAP)
        );
        assert_eq!(six.get_pixel(GAP, GAP).0, [200, 200, 200]);
        assert_eq!(six.get_pixel(0, 0).0, [24, 24, 24]);
        // The label darkens its box in the bottom left corner.
        let mut labelled = tile();
        stamp(&mut labelled, "Front door", 0, None).unwrap();
        assert_ne!(labelled.get_pixel(12, TILE_HEIGHT - 12).0, [200, 200, 200]);
        assert_eq!(labelled.get_pixel(TILE_WIDTH - 5, 5).0, [200, 200, 200]);
    }

    #[test]
    fn a_still_that_cannot_be_taken_is_an_error_not_a_panic() {
        let missing = PlaybackSegment {
            path: "/nonexistent/recording.mkv".into(),
            start_ts: 0,
            end_ts: 10_000,
        };
        assert!(still_at(&[], 0, Duration::from_secs(1)).is_err());
        assert!(still_at(&[missing.clone()], 5_000, Duration::from_secs(2)).is_err());
        let dir = std::env::temp_dir().join(format!("nw-sheet-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let cameras = [SheetCamera {
            name: "Door",
            segments: std::slice::from_ref(&missing),
            first_ms: 0,
            last_ms: 10_000,
            event_ms: Vec::new(),
            watermark: None,
        }];
        let result = make(
            &cameras,
            &dir.join(FILE),
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert_eq!(
            result,
            Err("no still could be taken from the recordings".into())
        );
        assert!(!dir.join(FILE).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
