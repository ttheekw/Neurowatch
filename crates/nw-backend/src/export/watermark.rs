//! A visible watermark burned into exported clips and snapshots, so a clip
//! that leaves the recorder can be traced back to where and by whom it was
//! taken.
//!
//! Off by default. An administrator turns it on for the recorder
//! ([`WatermarkConfig`], `exports.watermark`) and may set a camera to always
//! or never (`CameraConfig::watermark`). With it off nothing here runs and
//! every export and snapshot is made exactly as before.
//!
//! What it shows, in two lines in a corner of the picture:
//!
//! 1. the camera's name and the recorded time of **that picture** (each
//!    picture its own time, taken from the recording's timeline), so even a
//!    few seconds cut out of a clip still say when they were recorded;
//! 2. the site name, when the clip or snapshot was made, and by whom (the
//!    signed-in account; [`LOCAL_USER`] with accounts off; [`PORTAL_USER`]
//!    for the web portal, which does not say which of its users asked).
//!
//! Where it is applied:
//!
//! - **Exports** (clips, event clips, timelapses, desktop and web portal):
//!   recordings stay as recorded; only the export decodes the video, draws
//!   the watermark into each picture and encodes it again as H.264
//!   ([`Burn`], `remux::Writer`). The encoder is one of the hardware encoders
//!   of [`crate::streams::transcode::ENCODERS`] (never a bundled software
//!   H.264 encoder, for licence reasons) or, when none of them works, one of
//!   Windows' further Media Foundation encoders, which include Microsoft's
//!   own CPU encoder ([`further_media_foundation`]). Without one that works
//!   the export is refused ([`NO_ENCODER`]): never written without the
//!   watermark. A picture that cannot be watermarked is dropped, and the
//!   export then fails instead of finishing.
//! - **Snapshots** (`snapshot.capture`): the JPEG is decoded, watermarked
//!   and encoded again ([`stamp_jpeg`]).
//!
//! The text is drawn with a built-in bitmap font ([`font`]): the packages do
//! not all ship a GStreamer text plugin. Characters outside ASCII are shown
//! as their plain Latin letter where there is one (`é` as `e`), else as `?`.
//!
//! A visible watermark can be cropped or blurred out: it deters and helps
//! tracing, it does not prove anything.

/// The 5 × 7 bitmap font; also draws the camera names on the restreamed
/// composite views (`crate::restream::composite::canvas`).
pub(crate) mod font;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer::prelude::*;
use gstreamer_video::{VideoColorRange, VideoFormat, VideoFrameExt, VideoInfo};
use serde::{Deserialize, Serialize};

/// Private request parameter carrying the signed-in user's name to the
/// export and snapshot handlers. Removed from every request a client sends
/// and set by the IPC server only ([`crate::ipc::handler`]).
pub const USER_PARAM: &str = "_nw_watermark_user";
/// Shown as the user when local accounts are off.
pub const LOCAL_USER: &str = "local user";
/// Shown as the user for web portal exports and snapshots.
pub const PORTAL_USER: &str = "web portal";

/// The capsfilter whose output pictures are watermarked in an export.
pub(crate) const POINT: &str = "export_watermark";
/// The export's encoder element.
pub(crate) const ENCODER: &str = "export_enc";

/// Why a watermarked export is refused on a computer without a usable
/// encoder.
pub const NO_ENCODER: &str = "This camera's exports are watermarked, which needs a hardware \
     H.264 encoder (VA-API, NVENC, Quick Sync, Media Foundation or V4L2), and none works on \
     this computer: nothing was exported. An administrator can turn the watermark off for this \
     camera or for the recorder.";

/// Longest name, site or user shown (characters).
const MAX_FIELD_CHARS: usize = 32;
/// Longest wait for an encoder's trial run.
const ENCODER_TRIAL: Duration = Duration::from_secs(5);
/// Keyframe interval of a watermarked export (pictures).
const EXPORT_GOP: u32 = 50;

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// The corner the watermark sits in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Position {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Position {
    pub const ALL: [Self; 4] = [
        Self::TopLeft,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomRight,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopRight => "top-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomRight => "bottom-right",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    fn left(self) -> bool {
        matches!(self, Self::TopLeft | Self::BottomLeft)
    }

    fn top(self) -> bool {
        matches!(self, Self::TopLeft | Self::TopRight)
    }
}

pub const MIN_OPACITY: u8 = 10;
pub const MAX_OPACITY: u8 = 100;
pub const DEFAULT_OPACITY: u8 = 80;

fn default_opacity() -> u8 {
    DEFAULT_OPACITY
}

/// The recorder's watermark setting (`exports.watermark`): the default for
/// every camera.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatermarkConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub position: Position,
    /// Percent: 100 is fully opaque.
    #[serde(default = "default_opacity")]
    pub opacity: u8,
}

impl Default for WatermarkConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            position: Position::default(),
            opacity: DEFAULT_OPACITY,
        }
    }
}

impl WatermarkConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// `current` with the fields of `changes` applied (a `config.set`
    /// `exports.watermark` object), or why they cannot be.
    pub fn changed(current: &Self, changes: &serde_json::Value) -> anyhow::Result<Self> {
        let changes = changes
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("the watermark settings must be an object"))?;
        let mut next = current.clone();
        for (key, value) in changes {
            match key.as_str() {
                "enabled" => {
                    next.enabled = value.as_bool().ok_or_else(|| {
                        anyhow::anyhow!("watermark on or off must be true or false")
                    })?;
                }
                "position" => {
                    next.position =
                        value.as_str().and_then(Position::from_id).ok_or_else(|| {
                            anyhow::anyhow!(
                                "the watermark position must be top-left, top-right, \
                                 bottom-left or bottom-right"
                            )
                        })?;
                }
                "opacity" => {
                    next.opacity = value
                        .as_u64()
                        .filter(|o| (u64::from(MIN_OPACITY)..=u64::from(MAX_OPACITY)).contains(o))
                        .ok_or_else(|| {
                            anyhow::anyhow!("the watermark opacity must be 10 to 100 percent")
                        })? as u8;
                }
                other => anyhow::bail!("unknown watermark setting '{other}'"),
            }
        }
        Ok(next)
    }
}

// ---------------------------------------------------------------------------
// What a watermark says
// ---------------------------------------------------------------------------

/// What was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Made {
    Export,
    Snapshot,
    /// Not a watermark: the time a user asked to burn onto an evidence
    /// pack's clips (`export.pack_start`), shown as the camera and the
    /// picture's recorded time only ([`Watermark::shown_lines`]).
    Timestamp,
}

impl Made {
    fn verb(self) -> &'static str {
        match self {
            Self::Export | Self::Timestamp => "exported",
            Self::Snapshot => "snapshot",
        }
    }
}

/// One export's or snapshot's watermark.
#[derive(Debug, Clone, PartialEq)]
pub struct Watermark {
    pub camera_name: String,
    pub site_name: String,
    /// Who asked for it.
    pub user: String,
    /// When it was made (ms since the epoch).
    pub made_ms: i64,
    pub made: Made,
    pub position: Position,
    /// Percent.
    pub opacity: u8,
}

/// The watermark for an export or snapshot of camera `camera_id` asked by
/// `user` at `made_ms`, when the camera is watermarked; `None` when it is
/// not. A camera held over the edition's limit keeps its own choice; one no
/// longer in the configuration (its recordings outlive it) follows the
/// recorder's setting, under its id: never exported without the watermark
/// because it was removed.
pub fn for_camera(
    config: &crate::config::AppConfig,
    camera_id: &str,
    user: &str,
    made_ms: i64,
    made: Made,
) -> Option<Watermark> {
    let camera = config
        .cameras
        .iter()
        .chain(&config.cameras_over_limit)
        .find(|c| c.id == camera_id);
    let settings = &config.exports.watermark;
    let applies = camera.map_or(settings.enabled, |camera| {
        camera.watermark.applies(settings.enabled)
    });
    if !applies {
        return None;
    }
    Some(Watermark {
        camera_name: camera.map_or_else(|| camera_id.to_owned(), |camera| camera.name.clone()),
        site_name: config.site_name.clone(),
        user: user.to_owned(),
        made_ms,
        made,
        position: settings.position,
        opacity: settings.opacity.clamp(MIN_OPACITY, MAX_OPACITY),
    })
}

/// The user a request's watermark names: the one the IPC server set, else
/// [`LOCAL_USER`].
pub fn user_of(params: &serde_json::Value) -> String {
    params
        .get(USER_PARAM)
        .and_then(serde_json::Value::as_str)
        .filter(|user| !user.trim().is_empty())
        .unwrap_or(LOCAL_USER)
        .to_owned()
}

impl Watermark {
    /// The two lines for a picture recorded at `picture_ms`.
    pub fn lines(&self, picture_ms: i64) -> [String; 2] {
        self.lines_at(picture_ms, crate::local_time::offset_at)
    }

    fn lines_at(
        &self,
        picture_ms: i64,
        offset: impl Fn(time::OffsetDateTime) -> Option<time::UtcOffset>,
    ) -> [String; 2] {
        let camera = field(&self.camera_name, "camera");
        let user = field(&self.user, LOCAL_USER);
        let site = field(&self.site_name, "");
        let picture = format_time(picture_ms, &offset, true);
        let made = format_time(self.made_ms, &offset, false);
        let verb = self.made.verb();
        let second = if site.is_empty() {
            format!("{verb} {made} by {user}")
        } else {
            format!("{site} | {verb} {made} by {user}")
        };
        [format!("{camera} | {picture}"), second]
    }

    /// The lines drawn on a picture recorded at `picture_ms`: both
    /// [`Self::lines`], or only the first (camera and picture time) for a
    /// burned-in time ([`Made::Timestamp`]).
    pub fn shown_lines(&self, picture_ms: i64) -> Vec<String> {
        let [first, second] = self.lines(picture_ms);
        match self.made {
            Made::Timestamp => vec![first],
            Made::Export | Made::Snapshot => vec![first, second],
        }
    }
}

/// `text` as the font draws it: folded to plain letters, without control
/// characters, trimmed, at most [`MAX_FIELD_CHARS`]; `fallback` when empty.
fn field(text: &str, fallback: &str) -> String {
    let plain: String = text
        .chars()
        .filter(|c| !c.is_control())
        .map(fold)
        .collect::<String>()
        .trim()
        .to_owned();
    let plain = if plain.is_empty() {
        fallback.to_owned()
    } else {
        plain
    };
    shorten(&plain, MAX_FIELD_CHARS)
}

/// `text` cut to `max` characters, ending in `..` when cut.
fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max.saturating_sub(2)).collect();
    format!("{}..", kept.trim_end())
}

/// Latin letters with accents as the plain letter; anything else the font
/// lacks as `?`.
fn fold(c: char) -> char {
    const LATIN1: &str = "AAAAAAACEEEEIIIIDNOOOOOxOUUUUYPsaaaaaaaceeeeiiiidnooooo/ouuuuypy";
    if font::has(c) {
        return c;
    }
    match u32::from(c) {
        code @ 0xC0..=0xFF => LATIN1.chars().nth((code - 0xC0) as usize).unwrap_or('?'),
        _ => '?',
    }
}

/// `YYYY-MM-DD HH:MM[:SS] +HH:MM` in the recorder's local time.
fn format_time(
    ms: i64,
    offset: &impl Fn(time::OffsetDateTime) -> Option<time::UtcOffset>,
    seconds: bool,
) -> String {
    let utc = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let at = offset(utc).map_or(utc, |offset| utc.to_offset(offset));
    let (hours, minutes, _) = at.offset().as_hms();
    let sign = if hours < 0 || minutes < 0 { '-' } else { '+' };
    let clock = if seconds {
        format!("{:02}:{:02}:{:02}", at.hour(), at.minute(), at.second())
    } else {
        format!("{:02}:{:02}", at.hour(), at.minute())
    };
    format!(
        "{:04}-{:02}-{:02} {clock} {sign}{:02}:{:02}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        hours.unsigned_abs(),
        minutes.unsigned_abs()
    )
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// Font pixels per character cell, across (glyph and gap) and down.
const CELL_WIDTH: u32 = font::WIDTH + 1;
const LINE_HEIGHT: u32 = font::HEIGHT + 2;
/// Font pixels of dark background around the text.
const PADDING: u32 = 2;

/// The watermark laid out on a picture: a dark box with the text in it.
#[derive(Debug, Clone, PartialEq)]
struct Overlay {
    /// Top-left corner of the box in the picture (even, for 2 × 2 colour).
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    /// `width * height`: whether a pixel of the box is text.
    text: Vec<bool>,
}

/// Lay `lines` out in `position` of a `width` × `height` picture: as large
/// as about 1/30 of the picture's height allows, smaller when they would
/// not fit across, and split at their ` | ` (then cut) when they do not fit
/// even at the smallest size. `None` for a picture too small for any.
fn layout(lines: &[String], width: u32, height: u32, position: Position) -> Option<Overlay> {
    let margin = (height / 40).max(4) & !1;
    let across = width.checked_sub(2 * margin)?;
    let longest = lines.iter().map(|l| l.chars().count()).max()? as u32;
    // A box of n characters is (6n - 1 + 2 * PADDING) font pixels wide.
    let units = |chars: u32| (chars * CELL_WIDTH).saturating_sub(1) + 2 * PADDING;
    let wanted = (height / 240).max(2);
    let fits = across / units(longest.max(1));
    let scale = wanted.min(fits).max(1);
    let max_chars = (across / scale).saturating_sub(2 * PADDING - 1) / CELL_WIDTH;
    if max_chars < 8 {
        return None;
    }
    // A line too long for the picture goes on as many lines as it has
    // parts (so the time is not what gets cut off), then is cut.
    let lines: Vec<String> = lines
        .iter()
        .flat_map(|line| {
            if line.chars().count() as u32 > max_chars {
                line.split(" | ").map(str::to_owned).collect()
            } else {
                vec![line.clone()]
            }
        })
        .map(|line| shorten(&line, max_chars as usize))
        .collect();
    let chars = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0) as u32;
    let box_width = units(chars) * scale;
    let box_height = (lines.len() as u32 * LINE_HEIGHT - 2 + 2 * PADDING) * scale;
    if box_height + 2 * margin > height {
        return None;
    }
    let x = (if position.left() {
        margin
    } else {
        width - margin - box_width
    }) & !1;
    let y = (if position.top() {
        margin
    } else {
        height - margin - box_height
    }) & !1;
    let mut text = vec![false; (box_width * box_height) as usize];
    for (row, line) in lines.iter().enumerate() {
        for (column, c) in line.chars().enumerate() {
            let left = (PADDING + column as u32 * CELL_WIDTH) * scale;
            let top = (PADDING + row as u32 * LINE_HEIGHT) * scale;
            for gy in 0..font::HEIGHT {
                for gx in 0..font::WIDTH {
                    if !font::lit(c, gx, gy) {
                        continue;
                    }
                    for dy in 0..scale {
                        let py = top + gy * scale + dy;
                        let start = (py * box_width + left + gx * scale) as usize;
                        if let Some(span) = text.get_mut(start..start + scale as usize) {
                            span.fill(true);
                        }
                    }
                }
            }
        }
    }
    Some(Overlay {
        x,
        y,
        width: box_width,
        height: box_height,
        text,
    })
}

/// Text and background strengths (of 256) for `opacity` percent: the
/// background a little over half as strong as the text.
fn alphas(opacity: u8) -> (i32, i32) {
    let text = i32::from(opacity.clamp(MIN_OPACITY, MAX_OPACITY)) * 256 / 100;
    (text, text * 11 / 20)
}

fn mix(value: u8, toward: i32, alpha: i32) -> u8 {
    let value = i32::from(value);
    (value + (toward - value) * alpha / 256).clamp(0, 255) as u8
}

/// Draws one watermark into the pictures of an export, reusing its layout
/// while the text and picture size stay the same.
pub struct Stamper {
    watermark: Watermark,
    cached: Option<(String, u32, u32, Overlay)>,
}

impl Stamper {
    pub fn new(watermark: Watermark) -> Self {
        Self {
            watermark,
            cached: None,
        }
    }

    fn overlay(&mut self, picture_ms: i64, width: u32, height: u32) -> Result<&Overlay, String> {
        let lines = self.watermark.shown_lines(picture_ms);
        let key = lines.join("\n");
        let stale = self
            .cached
            .as_ref()
            .is_none_or(|(k, w, h, _)| *k != key || (*w, *h) != (width, height));
        if stale {
            let overlay = layout(&lines, width, height, self.watermark.position)
                .ok_or_else(|| format!("a {width}x{height} picture is too small to watermark"))?;
            self.cached = Some((key, width, height, overlay));
        }
        self.cached
            .as_ref()
            .map(|(_, _, _, overlay)| overlay)
            .ok_or_else(|| "no watermark layout".to_owned())
    }

    /// Draw the watermark into `buffer`, an I420 picture as `info` says,
    /// recorded at `picture_ms`. `Err` when it cannot: the picture must
    /// then not be passed on.
    pub fn stamp(
        &mut self,
        buffer: &mut gstreamer::BufferRef,
        info: &VideoInfo,
        picture_ms: i64,
    ) -> Result<(), String> {
        if info.format() != VideoFormat::I420 {
            return Err(format!("cannot watermark {:?} pictures", info.format()));
        }
        let (black, white) = if info.colorimetry().range() == VideoColorRange::Range0_255 {
            (0, 255)
        } else {
            (16, 235)
        };
        let (text_alpha, box_alpha) = alphas(self.watermark.opacity);
        let overlay = self.overlay(picture_ms, info.width(), info.height())?;
        let mut frame = gstreamer_video::VideoFrameRef::from_buffer_ref_writable(buffer, info)
            .map_err(|_| "the picture cannot be written".to_owned())?;
        let stride = |frame: &gstreamer_video::VideoFrameRef<&mut gstreamer::BufferRef>,
                      plane: usize| {
            frame
                .plane_stride()
                .get(plane)
                .and_then(|&s| usize::try_from(s).ok())
                .ok_or_else(|| "a plane of the picture has no usable stride".to_owned())
        };
        let luma_stride = stride(&frame, 0)?;
        let luma = frame
            .plane_data_mut(0)
            .map_err(|_| "the picture cannot be written".to_owned())?;
        for row in 0..overlay.height {
            let start = (overlay.y + row) as usize * luma_stride + overlay.x as usize;
            let span = luma
                .get_mut(start..start + overlay.width as usize)
                .ok_or_else(|| "the watermark reaches outside the picture".to_owned())?;
            let first = (row * overlay.width) as usize;
            let text = overlay
                .text
                .get(first..first + overlay.width as usize)
                .ok_or_else(|| "the watermark layout is incomplete".to_owned())?;
            for (pixel, &is_text) in span.iter_mut().zip(text) {
                *pixel = if is_text {
                    mix(*pixel, white, text_alpha)
                } else {
                    mix(*pixel, black, box_alpha)
                };
            }
        }
        // Colour: taken out of the box as strongly as its pixels are
        // darkened, and out of the text as it is whitened (2 × 2 pixels
        // share a colour sample; the box starts at even coordinates).
        let text_at = |column: u32, row: u32| {
            column < overlay.width
                && overlay
                    .text
                    .get((row * overlay.width + column) as usize)
                    .is_some_and(|&text| text)
        };
        for plane in [1, 2] {
            let chroma_stride = stride(&frame, plane)?;
            let data = frame
                .plane_data_mut(plane as u32)
                .map_err(|_| "the picture cannot be written".to_owned())?;
            for row in 0..overlay.height.div_ceil(2) {
                let start = (overlay.y / 2 + row) as usize * chroma_stride + overlay.x as usize / 2;
                let span = data
                    .get_mut(start..start + overlay.width.div_ceil(2) as usize)
                    .ok_or_else(|| "the watermark reaches outside the picture".to_owned())?;
                for (column, sample) in span.iter_mut().enumerate() {
                    let (x, y) = (column as u32 * 2, row * 2);
                    let text = text_at(x, y)
                        || text_at(x + 1, y)
                        || text_at(x, y + 1)
                        || text_at(x + 1, y + 1);
                    *sample = mix(*sample, 128, if text { text_alpha } else { box_alpha });
                }
            }
        }
        Ok(())
    }

    /// `picture` (as `info` describes it) copied into new system memory,
    /// with the watermark drawn into the copy. `picture` is only read: a
    /// decoder may still hold it as a reference picture, and a hardware
    /// decoder's memory copied through its own allocator can come back empty
    /// (as the privacy masks found).
    pub fn stamped_copy(
        &mut self,
        picture: &gstreamer::BufferRef,
        info: &VideoInfo,
        picture_ms: i64,
    ) -> Result<gstreamer::Buffer, String> {
        let mut copy = gstreamer::Buffer::with_size(info.size())
            .map_err(|_| "no memory for the watermarked picture".to_owned())?;
        let target = copy
            .get_mut()
            .ok_or_else(|| "the watermarked picture cannot be written".to_owned())?;
        picture
            .copy_into(
                target,
                gstreamer::BufferCopyFlags::FLAGS | gstreamer::BufferCopyFlags::TIMESTAMPS,
                ..,
            )
            .map_err(|_| "the picture's timing cannot be copied".to_owned())?;
        {
            let source = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(picture, info)
                .map_err(|_| "the picture cannot be read".to_owned())?;
            let mut frame = gstreamer_video::VideoFrameRef::from_buffer_ref_writable(target, info)
                .map_err(|_| "the watermarked picture cannot be written".to_owned())?;
            source
                .copy(&mut frame)
                .map_err(|_| "the picture cannot be copied".to_owned())?;
        }
        self.stamp(target, info, picture_ms)?;
        Ok(copy)
    }

    /// Draw the watermark into an RGB picture recorded at `picture_ms`.
    pub fn stamp_rgb(
        &mut self,
        picture: &mut image::RgbImage,
        picture_ms: i64,
    ) -> Result<(), String> {
        let (text_alpha, box_alpha) = alphas(self.watermark.opacity);
        let (width, height) = picture.dimensions();
        let overlay = self.overlay(picture_ms, width, height)?;
        for row in 0..overlay.height {
            for column in 0..overlay.width {
                let is_text = overlay
                    .text
                    .get((row * overlay.width + column) as usize)
                    .is_some_and(|&text| text);
                let pixel = picture
                    .get_pixel_mut_checked(overlay.x + column, overlay.y + row)
                    .ok_or_else(|| "the watermark reaches outside the picture".to_owned())?;
                for channel in pixel.0.iter_mut() {
                    *channel = if is_text {
                        mix(*channel, 255, text_alpha)
                    } else {
                        mix(*channel, 0, box_alpha)
                    };
                }
            }
        }
        Ok(())
    }
}

/// A snapshot JPEG with `watermark` drawn in, for a picture taken at
/// `picture_ms`; no larger than `max_bytes`. `Err` when it cannot be made:
/// the snapshot must then not be given out.
pub fn stamp_jpeg(
    jpeg: &[u8],
    watermark: &Watermark,
    picture_ms: i64,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut picture = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .map_err(|_| "the snapshot could not be read to watermark it".to_owned())?
        .to_rgb8();
    Stamper::new(watermark.clone()).stamp_rgb(&mut picture, picture_ms)?;
    for quality in [85, 70, 55] {
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
            .encode_image(&picture)
            .map_err(|_| "the watermarked snapshot could not be written".to_owned())?;
        if out.len() <= max_bytes {
            return Ok(out);
        }
    }
    Err("the watermarked snapshot is too large".into())
}

// ---------------------------------------------------------------------------
// Exports
// ---------------------------------------------------------------------------

/// A watermarked export: what it draws and the encoder chain it uses.
#[derive(Debug, Clone)]
pub struct Burn {
    pub watermark: Watermark,
    /// Pipeline text of the encoder, named [`ENCODER`], and its parser.
    pub(crate) encoder: String,
}

impl Burn {
    /// The export of `watermark` with this computer's first working H.264
    /// encoder ([`choose_encoder`]); [`NO_ENCODER`] when none works.
    pub fn prepare(watermark: Watermark) -> Result<Self, String> {
        Ok(Self {
            watermark,
            encoder: choose_encoder()?,
        })
    }

    /// With an encoder chain chosen by a test (a test computer has no
    /// hardware H.264 encoder).
    #[cfg(test)]
    pub(crate) fn with_encoder(watermark: Watermark, encoder: &str) -> Self {
        Self {
            watermark,
            encoder: encoder.to_owned(),
        }
    }
}

/// This computer's first working H.264 encoder as an encoder chain (the
/// one watermarked exports use, [`choose_encoder`]), for an evidence pack's
/// burned-in times and conversions to H.264. Trying the encoders can take a
/// few seconds: a pack asks once. [`NO_ENCODER`] when none works.
pub(crate) fn choose_h264_encoder() -> Result<String, String> {
    choose_encoder()
}

/// The encoder `factory`, named [`ENCODER`], and its parser.
pub(crate) fn encoder_chain(factory: &str) -> String {
    format!("{factory} name={ENCODER} ! h264parse")
}

/// The first H.264 encoder that encodes a few test pictures, as an encoder
/// chain: the privacy masks' hardware encoders in their order
/// ([`crate::streams::privacy::next_encoder`]), then, when none of them
/// works, Windows' further Media Foundation encoders
/// ([`further_media_foundation`]).
fn choose_encoder() -> Result<String, String> {
    gstreamer::init().map_err(|e| e.to_string())?;
    let further = further_media_foundation(
        gstreamer::Registry::get()
            .features(gstreamer::ElementFactory::static_type())
            .into_iter()
            .map(|feature| feature.name().to_string()),
    );
    let factory = pick_encoder(
        |factory| gstreamer::ElementFactory::find(factory).is_some(),
        &further,
        encodes,
    )
    .ok_or_else(|| NO_ENCODER.to_owned())?;
    if further.contains(&factory) {
        tracing::info!(
            encoder = %factory,
            "Watermarked exports use a further Media Foundation H.264 encoder; it may run on the CPU"
        );
    }
    Ok(encoder_chain(&factory))
}

/// The first encoder [`crate::streams::privacy::next_encoder`] offers that
/// `works`, passing over those that do not; when none does, the first of
/// `further` that `works`.
fn pick_encoder(
    installed: impl Fn(&str) -> bool,
    further: &[String],
    works: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut failed = Vec::new();
    while let Some(factory) = crate::streams::privacy::next_encoder(&installed, &failed) {
        if works(factory) {
            return Some(factory.to_owned());
        }
        failed.push(factory);
    }
    further.iter().find(|factory| works(factory)).cloned()
}

/// Windows' further Media Foundation H.264 encoders among the element
/// factories `registered`, in the order GStreamer found them. GStreamer
/// names the first Media Foundation H.264 encoder it finds `mfh264enc` (one
/// of the shared encoders) and each further one `mfh264device<N>enc`: the
/// hardware encoders of other graphics adapters, then Microsoft's own
/// encoder, which is part of Windows and runs on the CPU. Only watermarked
/// exports try them; other systems have none.
fn further_media_foundation(registered: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut found: Vec<(u32, String)> = registered
        .into_iter()
        .filter_map(|name| media_foundation_device(&name).map(|device| (device, name)))
        .collect();
    found.sort();
    found.dedup();
    found.into_iter().map(|(_, name)| name).collect()
}

/// `N` of a factory named `mfh264device<N>enc`.
fn media_foundation_device(factory: &str) -> Option<u32> {
    let digits = factory.strip_prefix("mfh264device")?.strip_suffix("enc")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Whether `factory` encodes a few small pictures.
fn encodes(factory: &str) -> bool {
    let description = format!(
        "videotestsrc num-buffers=3 ! video/x-raw,format=I420,width=640,height=360,framerate=25/1 ! \
         videoconvert ! {factory} ! h264parse ! fakesink"
    );
    let Ok(pipeline) = crate::pipeline::builder::build(&description) else {
        return false;
    };
    let ended = pipeline.set_state(gstreamer::State::Playing).is_ok()
        && pipeline.bus().is_some_and(|bus| {
            bus.timed_pop_filtered(
                gstreamer::ClockTime::from_mseconds(ENCODER_TRIAL.as_millis() as u64),
                &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
            )
            .is_some_and(|message| matches!(message.view(), gstreamer::MessageView::Eos(_)))
        });
    let _ = pipeline.set_state(gstreamer::State::Null);
    if !ended {
        tracing::info!(
            encoder = factory,
            "H.264 encoder does not work here; not used for watermarked exports"
        );
    }
    ended
}

/// The export's video after `parser`: decoded on the CPU, converted to
/// I420 for [`POINT`], then `encoder`.
pub(crate) fn video_chain(parser: &str, encoder: &str) -> String {
    format!(
        "{parser} ! decodebin ! videoconvert ! capsfilter name={POINT} caps=video/x-raw,format=I420 ! \
         videoconvert ! {encoder}"
    )
}

/// Make the CPU decoders that `decodebin` plugs into `pipeline` split each
/// picture between threads instead of working on several pictures at once.
/// With pictures spread over threads, the H.265 decoder lost the last
/// pictures of a short export (a timelapse) when the export ended.
pub(crate) fn whole_pictures_in(pipeline: &gstreamer::Bin) {
    for element in pipeline
        .iterate_elements()
        .into_iter()
        .filter_map(Result::ok)
    {
        if !element.factory().is_some_and(|f| f.name() == "decodebin") {
            continue;
        }
        let Ok(decodebin) = element.downcast::<gstreamer::Bin>() else {
            continue;
        };
        decodebin.connect_deep_element_added(|_, _, decoder| {
            let software = decoder
                .factory()
                .is_some_and(|f| f.name().starts_with("avdec_"));
            if software && decoder.find_property("thread-type").is_some() {
                decoder.set_property_from_str("thread-type", "slice");
            }
        });
    }
}

/// Settings for the export's encoder for `width` × `height` pictures: the
/// browser transcode's ([`crate::streams::transcode::configure_unsteered`]) at
/// about twice its bit rate, a keyframe every [`EXPORT_GOP`] pictures.
/// Properties the encoder does not have are left alone.
pub(crate) fn configure_encoder(encoder: &gstreamer::Element, width: u32, height: u32) {
    crate::streams::transcode::configure_unsteered(encoder, export_kbps(width, height), EXPORT_GOP);
}

/// The bitrate of a clip encoded again.
pub(crate) fn export_kbps(width: u32, height: u32) -> u32 {
    crate::streams::transcode::target_kbps(width, height, 0).saturating_mul(2)
}

/// Recorded times of the pictures going into a watermarked export, by the
/// presentation time they carry in the clip.
#[derive(Default)]
pub(crate) struct Walls(Mutex<BTreeMap<u64, i64>>);

impl Walls {
    /// Picture at clip time `pts` was recorded at `wall_us`.
    pub(crate) fn note(&self, pts: gstreamer::ClockTime, wall_us: i64) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(pts.nseconds(), wall_us);
        }
    }

    /// The recorded time (ms) of the picture at `pts`: its own, or from the
    /// latest one before it. What is not later than `pts` is forgotten
    /// (pictures leave the decoder in presentation order).
    fn take(&self, pts: gstreamer::ClockTime) -> Option<i64> {
        let mut map = self.0.lock().ok()?;
        let at = pts.nseconds();
        let (&noted, &wall_us) = map.range(..=at).next_back()?;
        let later = map.split_off(&(at + 1));
        *map = later;
        Some((wall_us + ((at - noted) / 1000) as i64) / 1000)
    }
}

/// Pictures watermarked and pictures that could not be (and were dropped).
#[derive(Default)]
pub(crate) struct Tally {
    pub stamped: AtomicU64,
    pub failed: AtomicU64,
}

impl Tally {
    /// `Err` unless every picture was watermarked (and there was one).
    pub(crate) fn check(&self) -> Result<u64, String> {
        let (stamped, failed) = (
            self.stamped.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed),
        );
        if failed > 0 {
            return Err(format!(
                "{failed} pictures could not be watermarked; the export was stopped"
            ));
        }
        if stamped == 0 {
            return Err("no picture could be watermarked; the export was stopped".into());
        }
        Ok(stamped)
    }
}

/// Watermark every picture leaving `pad` (I420), at the recorded time
/// `walls` gives for it. A picture that cannot be watermarked is dropped,
/// never passed on, and counted in `tally`.
pub(crate) fn install(
    pad: &gstreamer::Pad,
    watermark: Watermark,
    walls: Arc<Walls>,
    tally: Arc<Tally>,
) {
    let stamper = Mutex::new(Stamper::new(watermark));
    let info: Mutex<Option<(gstreamer::Caps, VideoInfo)>> = Mutex::new(None);
    let warned: Mutex<Option<Instant>> = Mutex::new(None);
    // Lists too: a list of pictures is never passed on unwatermarked (it
    // has no single picture to draw on, so it is dropped and counted).
    let kinds = gstreamer::PadProbeType::BUFFER | gstreamer::PadProbeType::BUFFER_LIST;
    pad.add_probe(kinds, move |pad, probe| {
        let outcome = (|| {
            let caps = pad.current_caps().ok_or("the pictures have no format")?;
            let mut known = info.lock().map_err(|_| "watermark state unavailable")?;
            if known.as_ref().is_none_or(|(seen, _)| seen != &caps) {
                let video = VideoInfo::from_caps(&caps).map_err(|_| "unknown picture format")?;
                *known = Some((caps, video));
            }
            let (_, video) = known.as_ref().ok_or("unknown picture format")?;
            let buffer = probe.buffer_mut().ok_or("no picture")?;
            let pts = buffer.pts().ok_or("a picture without a time")?;
            let picture_ms = walls
                .take(pts)
                .ok_or("a picture of unknown recording time")?;
            let mut stamper = stamper.lock().map_err(|_| "watermark state unavailable")?;
            *buffer = stamper
                .stamped_copy(buffer, video, picture_ms)
                .map_err(|_| "the picture could not be watermarked")?;
            Ok::<(), &str>(())
        })();
        match outcome {
            Ok(()) => {
                tally.stamped.fetch_add(1, Ordering::Relaxed);
                gstreamer::PadProbeReturn::Ok
            }
            Err(error) => {
                tally.failed.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut last) = warned.lock() {
                    if last.is_none_or(|at| at.elapsed() > Duration::from_secs(5)) {
                        tracing::warn!(%error, "A picture of a watermarked export was dropped");
                        *last = Some(Instant::now());
                    }
                }
                gstreamer::PadProbeReturn::Drop
            }
        }
    });
}

#[cfg(test)]
mod tests;
