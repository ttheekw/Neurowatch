//! Stream health check: passive measurements of a camera stream, taken from
//! the units already passing through its hub, and a plain-English verdict
//! with tuning advice.
//!
//! Nothing here decodes, opens a connection or waits. [`HealthMeter::observe`]
//! does a few comparisons and additions per video unit and one write into a
//! fixed-size ring per keyframe, so its memory never grows however long the
//! stream runs. Windows (the last 10 minutes, the last hour) are applied when
//! diagnostics are read ([`HealthMeter::snapshot`]), and the verdict
//! ([`evaluate`]) is worked out only then, from the snapshot and the
//! camera's configuration.
//!
//! What leaves this module is credential-free: the camera id, the stream's
//! name (`main`, `sub`, `other_N`), fixed codes, numbers, and text built
//! from fixed templates and those numbers.

use serde::Serialize;
use std::time::{Duration, Instant};

/// GOPs whose interval, frame rate and bitrate are kept.
const GOP_SAMPLES: usize = 32;
/// Timestamp jumps, and disconnects, kept (more than any rule counts).
const EVENT_SAMPLES: usize = 16;
/// Drop totals kept: one every [`DROP_SAMPLE_EVERY`] or more, so a minute.
const DROP_SAMPLES: usize = 13;
/// A GOP shorter or longer than this is a broken measurement, not a GOP.
const MIN_GOP: Duration = Duration::from_millis(1);
const MAX_GOP: Duration = Duration::from_secs(120);
/// Timestamps that move this much further ahead than the wall clock did
/// jumped forward (a real pause moves both).
const FORWARD_SLACK_NS: u64 = 1_000_000_000;
/// Timestamps that go back by more than this jumped back. Smaller steps
/// back are B-frames in a stream whose units carry only a presentation time.
const BACKWARD_SLACK_NS: u64 = 500_000_000;
/// Drop totals are read at most this often (they lock each subscriber queue).
const DROP_SAMPLE_EVERY: Duration = Duration::from_secs(5);
/// GOP samples older than this no longer describe the stream.
const GOP_WINDOW: Duration = Duration::from_secs(10 * 60);
const JUMP_WINDOW: Duration = Duration::from_secs(10 * 60);
const DISCONNECT_WINDOW: Duration = Duration::from_secs(60 * 60);
const DROP_WINDOW: Duration = Duration::from_secs(60);

/// A "Healthy" verdict needs a connected stream with this much evidence.
const HEALTHY_MIN_GOPS: u32 = 3;
const HEALTHY_MIN_SECONDS: f64 = 10.0;
/// The frame rate and bitrate rules need this much.
const STEADY_MIN_GOPS: u32 = 8;
const STEADY_MIN_SECONDS: f64 = 20.0;
const KEYFRAME_ADVISORY_S: f64 = 4.0;
const KEYFRAME_WARNING_S: f64 = 6.0;
const FPS_CV_ADVISORY: f64 = 0.20;
const FPS_CV_WARNING: f64 = 0.40;
/// Largest over smallest per-GOP bitrate that is still a steady stream.
const BITRATE_SWING: f64 = 4.0;
/// A near-empty GOP (a still scene) does not make a swing on its own.
const BITRATE_FLOOR_BPS: f64 = 64_000.0;
const JUMPS_ADVISORY: u32 = 3;
const JUMPS_WARNING: u32 = 10;
const RECONNECTS_ADVISORY: u32 = 3;
const RECONNECTS_WARNING: u32 = 6;
/// Units other readers (viewers, plugins) may skip in a minute.
const OTHER_DROPS_ADVISORY: u64 = 25;
/// A main stream this tall is costly to decode in every grid tile.
const GRID_ADVISORY_HEIGHT: u32 = 1440;

/// A fixed-size ring: pushing overwrites the oldest entry, never allocates.
#[derive(Debug, Clone, Copy)]
struct Ring<T: Copy, const N: usize> {
    items: [Option<T>; N],
    next: usize,
}

impl<T: Copy, const N: usize> Ring<T, N> {
    fn new() -> Self {
        Self {
            items: [None; N],
            next: 0,
        }
    }

    fn push(&mut self, item: T) {
        if let Some(slot) = self.items.get_mut(self.next) {
            *slot = Some(item);
        }
        self.next = (self.next + 1) % N;
    }

    /// Oldest first.
    fn iter(&self) -> impl Iterator<Item = T> + '_ {
        (0..N).filter_map(move |offset| self.items.get((self.next + offset) % N).copied().flatten())
    }

    fn latest(&self) -> Option<T> {
        self.items.get((self.next + N - 1) % N).copied().flatten()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.items.iter().filter(|item| item.is_some()).count()
    }
}

#[derive(Debug, Clone, Copy)]
struct GopSample {
    interval_us: u32,
    frames: u32,
    bytes: u64,
    at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct DropSample {
    at: Instant,
    recording: u64,
    other: u64,
}

/// Which clock a GOP was timed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clock {
    /// The units' decode (else presentation) time.
    Camera,
    /// When the units arrived (units without timestamps).
    Arrival,
}

/// One stream's passive measurements. Fixed size (asserted in tests).
#[derive(Debug, Clone)]
pub struct HealthMeter {
    origin: Instant,
    gops: Ring<GopSample, GOP_SAMPLES>,
    jumps: Ring<Instant, EVENT_SAMPLES>,
    disconnects: Ring<Instant, EVENT_SAMPLES>,
    drops: Ring<DropSample, DROP_SAMPLES>,
    gop_start: Option<(u64, Clock)>,
    gop_frames: u32,
    gop_bytes: u64,
    /// A timestamp jump inside the running GOP: its interval means nothing.
    gop_tainted: bool,
    /// The previous video unit's timestamp, and when it arrived.
    last_clock: Option<(u64, Instant)>,
    /// Video arrived since the last (re)connect.
    delivered: bool,
    first_video: Option<Instant>,
    profile: Option<&'static str>,
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

impl HealthMeter {
    pub fn new(now: Instant) -> Self {
        Self {
            origin: now,
            gops: Ring::new(),
            jumps: Ring::new(),
            disconnects: Ring::new(),
            drops: Ring::new(),
            gop_start: None,
            gop_frames: 0,
            gop_bytes: 0,
            gop_tainted: false,
            last_clock: None,
            delivered: false,
            first_video: None,
            profile: None,
        }
    }

    /// A video unit of `bytes`, with its decode time if it has one. O(1),
    /// no allocation.
    pub fn observe(&mut self, keyframe: bool, bytes: usize, decode_ns: Option<u64>, now: Instant) {
        self.delivered = true;
        self.first_video.get_or_insert(now);
        let (clock, kind) = match decode_ns {
            Some(ns) => {
                if let Some((previous, arrived)) = self.last_clock {
                    let wall = nanos(now.saturating_duration_since(arrived));
                    let back = previous.saturating_sub(ns) > BACKWARD_SLACK_NS;
                    let ahead = ns.saturating_sub(previous) > wall.saturating_add(FORWARD_SLACK_NS);
                    if back || ahead {
                        self.jumps.push(now);
                        self.gop_tainted = true;
                    }
                }
                self.last_clock = Some((ns, now));
                (ns, Clock::Camera)
            }
            None => (
                nanos(now.saturating_duration_since(self.origin)),
                Clock::Arrival,
            ),
        };
        if keyframe {
            self.close_gop(clock, kind, now);
            self.gop_start = Some((clock, kind));
            self.gop_frames = 0;
            self.gop_bytes = 0;
            self.gop_tainted = false;
        }
        if self.gop_start.is_some() {
            self.gop_frames = self.gop_frames.saturating_add(1);
            self.gop_bytes = self.gop_bytes.saturating_add(bytes as u64);
        }
    }

    fn close_gop(&mut self, clock: u64, kind: Clock, now: Instant) {
        let Some((start, start_kind)) = self.gop_start else {
            return;
        };
        if self.gop_tainted || start_kind != kind || clock < start {
            return;
        }
        let interval = Duration::from_nanos(clock - start);
        if !(MIN_GOP..=MAX_GOP).contains(&interval) {
            return;
        }
        self.gops.push(GopSample {
            interval_us: u32::try_from(interval.as_micros()).unwrap_or(u32::MAX),
            frames: self.gop_frames,
            bytes: self.gop_bytes,
            at: now,
        });
    }

    /// The video profile of the latest keyframe's caps, if they name one.
    pub fn set_profile(&mut self, profile: Option<&'static str>) {
        self.profile = profile;
    }

    /// Whether drop totals are due (at most once every 5 s).
    pub fn wants_drop_sample(&self, now: Instant) -> bool {
        self.drops
            .latest()
            .is_none_or(|sample| now.saturating_duration_since(sample.at) >= DROP_SAMPLE_EVERY)
    }

    /// The subscribers' drop totals now: the recording's, everyone else's.
    pub fn sample_drops(&mut self, now: Instant, recording: u64, other: u64) {
        self.drops.push(DropSample {
            at: now,
            recording,
            other,
        });
    }

    /// The connection was lost. Counted only if it had delivered video; the
    /// clocks start again, so the next connection's timestamps are never
    /// taken for a jump.
    pub fn disconnected(&mut self, now: Instant) {
        if self.delivered {
            self.disconnects.push(now);
        }
        self.delivered = false;
        self.first_video = None;
        self.gop_start = None;
        self.gop_frames = 0;
        self.gop_bytes = 0;
        self.gop_tainted = false;
        self.last_clock = None;
    }

    /// What was measured, over each measurement's window. Read time only.
    pub fn snapshot(&self, now: Instant) -> HealthSnapshot {
        let within = |at: Instant, window: Duration| now.saturating_duration_since(at) <= window;
        let mut intervals = Stats::default();
        let mut fps = Stats::default();
        let mut bps = Stats::default();
        for gop in self.gops.iter().filter(|gop| within(gop.at, GOP_WINDOW)) {
            let seconds = f64::from(gop.interval_us) / 1e6;
            if seconds <= 0.0 {
                continue;
            }
            intervals.add(seconds);
            fps.add(f64::from(gop.frames) / seconds);
            bps.add(gop.bytes as f64 * 8.0 / seconds);
        }
        let count = |ring: &Ring<Instant, EVENT_SAMPLES>, window: Duration| {
            ring.iter().filter(|at| within(*at, window)).count() as u32
        };
        let (mut recording_drops, mut other_drops) = (0u64, 0u64);
        let mut previous: Option<DropSample> = None;
        for sample in self
            .drops
            .iter()
            .filter(|sample| within(sample.at, DROP_WINDOW))
        {
            if let Some(before) = previous {
                // Totals fall when a subscriber leaves: only rises count.
                recording_drops = recording_drops
                    .saturating_add(sample.recording.saturating_sub(before.recording));
                other_drops = other_drops.saturating_add(sample.other.saturating_sub(before.other));
            }
            previous = Some(sample);
        }
        HealthSnapshot {
            keyframe_interval_s: intervals.spread(),
            fps: fps.spread(),
            fps_cv: fps.cv(),
            video_bps: bps.spread(),
            gop_samples: intervals.count,
            observed_s: self.first_video.map_or(0.0, |first| {
                now.saturating_duration_since(first).as_secs_f64()
            }),
            timestamp_jumps: count(&self.jumps, JUMP_WINDOW),
            disconnects: count(&self.disconnects, DISCONNECT_WINDOW),
            recording_drops,
            other_drops,
            profile: self.profile,
        }
    }
}

/// Running count, sum, spread and latest of a series.
#[derive(Debug, Default)]
struct Stats {
    count: u32,
    sum: f64,
    sum_sq: f64,
    min: f64,
    max: f64,
    latest: f64,
}

impl Stats {
    fn add(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        if self.count == 0 {
            self.min = value;
            self.max = value;
        } else {
            self.min = self.min.min(value);
            self.max = self.max.max(value);
        }
        self.count += 1;
        self.sum += value;
        self.sum_sq += value * value;
        self.latest = value;
    }

    fn average(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum / f64::from(self.count))
    }

    fn spread(&self) -> Option<Spread> {
        Some(Spread {
            latest: self.latest,
            average: self.average()?,
            min: self.min,
            max: self.max,
        })
    }

    /// Coefficient of variation (standard deviation over the mean).
    fn cv(&self) -> Option<f64> {
        let mean = self.average().filter(|mean| *mean > 0.0)?;
        let variance = (self.sum_sq / f64::from(self.count) - mean * mean).max(0.0);
        Some(variance.sqrt() / mean)
    }
}

/// The latest, average, smallest and largest of a measurement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Spread {
    pub latest: f64,
    pub average: f64,
    pub min: f64,
    pub max: f64,
}

impl Spread {
    fn rounded(self, digits: i32) -> Self {
        Self {
            latest: round(self.latest, digits),
            average: round(self.average, digits),
            min: round(self.min, digits),
            max: round(self.max, digits),
        }
    }
}

fn round(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

/// One stream's measurements, over their windows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HealthSnapshot {
    /// Seconds between keyframes, on the camera's clock.
    pub keyframe_interval_s: Option<Spread>,
    /// Frames a second, per GOP.
    pub fps: Option<Spread>,
    /// How much the per-GOP frame rate varies (0: steady).
    pub fps_cv: Option<f64>,
    /// Compressed video bits a second, per GOP.
    pub video_bps: Option<Spread>,
    pub gop_samples: u32,
    /// Seconds of video since the connection (re)started.
    pub observed_s: f64,
    /// In the last 10 minutes.
    pub timestamp_jumps: u32,
    /// Connections lost after they delivered video, in the last hour.
    pub disconnects: u32,
    /// Units skipped in the last minute or so: by the recording, by others.
    pub recording_drops: u64,
    pub other_drops: u64,
    pub profile: Option<&'static str>,
}

/// A camera's overall verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Healthy,
    Advisory,
    Warning,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Advisory,
    Warning,
}

/// One observation and what to do about it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finding {
    pub code: &'static str,
    pub severity: Severity,
    pub stream: String,
    pub summary: String,
    pub advice: &'static str,
}

/// One stream's measurements, as sent.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamHealth {
    pub stream: String,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// `AAC`, `G.711 A-law`, …, `none`, or `other`; absent until described.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyframe_interval_s: Option<Spread>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<Spread>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps_cv: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_bps: Option<Spread>,
    pub timestamp_jumps: u32,
    pub disconnects: u32,
    /// Units the stream's subscribers lost, in total (as `stream_connections`).
    pub queue_drops: u64,
    /// Units they lost in the last minute or so.
    pub recent_drops: u64,
    pub gop_samples: u32,
    pub observed_s: f64,
}

/// A camera's stream health check, as sent.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CameraHealth {
    pub camera_id: String,
    pub status: Status,
    /// The recorder encodes this camera's video itself (privacy masks, USB):
    /// its keyframe interval and bitrate are not the camera's settings.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reencoded: bool,
    pub findings: Vec<Finding>,
    pub streams: Vec<StreamHealth>,
}

/// One stream of a camera, for [`evaluate`].
#[derive(Debug, Clone, Default)]
pub struct StreamInput {
    /// `main`, `sub`, `main+sub` or `other_N`.
    pub stream: String,
    /// As in `stream_connections` (`streaming`, `idle`, `retrying`, …).
    pub state: &'static str,
    /// Desktop decoders reading it (`roles.desktop`).
    pub desktop_views: u32,
    pub codec: Option<&'static str>,
    pub size: Option<(u32, u32)>,
    pub queue_drops: u64,
    /// The hub's audio label once described (`Some(None)`: no audio).
    pub audio: Option<Option<String>>,
    pub snapshot: HealthSnapshot,
}

/// A camera, for [`evaluate`].
#[derive(Debug, Clone, Default)]
pub struct EvalInput {
    pub camera_id: String,
    /// Privacy-masked or USB: the recorder's own encoder decides the
    /// keyframe interval and bitrate.
    pub reencoded: bool,
    /// Cameras the desktop shows now (2 or more: a grid).
    pub viewed_cameras: usize,
    pub streams: Vec<StreamInput>,
}

const LONG_KEYFRAME_INTERVAL: &str = "long_keyframe_interval";
const GRID_DECODING_MAIN_STREAM: &str = "grid_decoding_main_stream";
const UNSTABLE_FPS: &str = "unstable_fps";
const BITRATE_SWINGS: &str = "bitrate_swings";
const TIMESTAMP_JUMPS: &str = "timestamp_jumps";
const FREQUENT_RECONNECTS: &str = "frequent_reconnects";
const QUEUE_DROPS: &str = "queue_drops";
const AUDIO_CODEC_NOTICE: &str = "audio_codec_notice";
const H265_COMPATIBILITY_NOTE: &str = "h265_compatibility_note";

/// Findings of equal severity come in this order.
const CODE_ORDER: [&str; 9] = [
    LONG_KEYFRAME_INTERVAL,
    GRID_DECODING_MAIN_STREAM,
    UNSTABLE_FPS,
    BITRATE_SWINGS,
    TIMESTAMP_JUMPS,
    FREQUENT_RECONNECTS,
    QUEUE_DROPS,
    AUDIO_CODEC_NOTICE,
    H265_COMPATIBILITY_NOTE,
];

const KEYFRAME_ADVICE: &str = "Set the I-frame / keyframe interval to 1 to 2 seconds in the camera's video settings (or the GOP to 1-2x the frame rate).";
const GRID_ADVICE: &str = "Pick Sub in the tile's stream menu (or clear a Main pick) to cut decoder load. Single view uses Main on purpose.";
const FPS_ADVICE: &str = "Turn off smart or dynamic frame-rate features and set a fixed frame rate; check the camera's network link.";
const BITRATE_ADVICE: &str = "Set a bitrate cap (or constant bitrate) in the camera's video settings so recordings and bandwidth stay predictable.";
const JUMPS_ADVICE: &str = "Sync the camera's clock with NTP and update its firmware; switch the transport to TCP if it uses UDP.";
const RECONNECTS_ADVICE: &str =
    "Check the camera's cable, power and Wi-Fi signal; lower its bitrate if the link is saturated.";
const RECORDING_DROPS_ADVICE: &str = "Check the recording drive's speed and free space.";
const OTHER_DROPS_ADVICE: &str =
    "Use the substream for viewing, or lower resolution or frame rate.";
const AUDIO_ADVICE: &str = "Set the camera's audio to AAC or G.711.";
const H265_ADVICE: &str = "Browsers need it converted and some computers decode it on the CPU; use H.264 for the widest compatibility.";

/// A fixed name for a video profile from the parser's caps: never the
/// caps' own text.
pub fn profile_name(profile: &str) -> &'static str {
    match profile {
        "baseline" => "baseline",
        "constrained-baseline" => "constrained-baseline",
        "main" => "main",
        "extended" => "extended",
        "high" => "high",
        "high-10" => "high-10",
        "high-4:2:2" => "high-4:2:2",
        "high-4:4:4" => "high-4:4:4",
        "main-10" => "main-10",
        "main-12" => "main-12",
        "main-still-picture" => "main-still-picture",
        _ => "other",
    }
}

/// A fixed name for an audio label: never the camera's own text.
fn audio_name(label: &str) -> &'static str {
    match label {
        "AAC" => "AAC",
        "G.711 A-law" => "G.711 A-law",
        "G.711 µ-law" => "G.711 µ-law",
        "Opus" => "Opus",
        "PCM" => "PCM",
        "G.726" => "G.726",
        _ => "other",
    }
}

fn audio_codec(audio: Option<Option<&str>>) -> Option<&'static str> {
    match audio {
        None => None,
        Some(None) => Some("none"),
        Some(Some(label)) => Some(audio_name(label)),
    }
}

/// `main` (and `main+sub`) first, then `sub`, then the others by number.
fn stream_rank(stream: &str) -> (u8, u32) {
    match stream {
        "main" | "main+sub" => (0, 0),
        "sub" => (1, 0),
        other => match other.strip_prefix("other_").and_then(|n| n.parse().ok()) {
            Some(number) => (2, number),
            None => (3, 0),
        },
    }
}

fn code_rank(code: &str) -> usize {
    CODE_ORDER
        .iter()
        .position(|known| *known == code)
        .unwrap_or(CODE_ORDER.len())
}

/// The stream, capitalised, for a summary's subject.
fn stream_title(stream: &str) -> String {
    match stream_rank(stream) {
        (0, _) => "Main stream".into(),
        (1, _) => "Substream".into(),
        (2, number) => format!("Other stream {number}"),
        _ => "Stream".into(),
    }
}

/// Said after a measurement when it is not the main stream's.
fn on(stream: &str) -> String {
    match stream_rank(stream) {
        (0, _) => String::new(),
        (1, _) => " on the substream".into(),
        (2, number) => format!(" on other stream {number}"),
        _ => " on another stream".into(),
    }
}

fn rate(bps: f64) -> String {
    if bps >= 1_000_000.0 {
        format!("{:.1} Mbit/s", bps / 1_000_000.0)
    } else {
        format!("{:.0} kbit/s", bps / 1000.0)
    }
}

fn frames(count: u64) -> String {
    if count == 1 {
        "1 frame".into()
    } else {
        format!("{count} frames")
    }
}

fn times(count: u64) -> String {
    if count == 1 {
        "once".into()
    } else {
        format!("{count} times")
    }
}

/// The verdict and findings for one camera. Pure and deterministic.
pub fn evaluate(input: &EvalInput) -> CameraHealth {
    let sub_available = input
        .streams
        .iter()
        .any(|s| s.stream == "sub" && !matches!(s.state, "retrying" | "unavailable"));
    let mut findings = Vec::new();
    for stream in &input.streams {
        stream_findings(input, stream, sub_available, &mut findings);
    }
    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| code_rank(a.code).cmp(&code_rank(b.code)))
            .then_with(|| stream_rank(&a.stream).cmp(&stream_rank(&b.stream)))
    });
    let evidence = input.streams.iter().any(|s| {
        matches!(s.state, "streaming" | "idle")
            && s.snapshot.gop_samples >= HEALTHY_MIN_GOPS
            && s.snapshot.observed_s >= HEALTHY_MIN_SECONDS
    });
    let status = match findings.iter().map(|f| f.severity).max() {
        Some(Severity::Warning) => Status::Warning,
        Some(Severity::Advisory) => Status::Advisory,
        _ if evidence => Status::Healthy,
        _ => Status::Unknown,
    };
    CameraHealth {
        camera_id: input.camera_id.clone(),
        status,
        reencoded: input.reencoded,
        findings,
        streams: input.streams.iter().map(stream_health).collect(),
    }
}

fn stream_health(input: &StreamInput) -> StreamHealth {
    let snapshot = &input.snapshot;
    StreamHealth {
        stream: input.stream.clone(),
        state: input.state,
        codec: input.codec,
        profile: snapshot.profile,
        width: input.size.map(|(width, _)| width),
        height: input.size.map(|(_, height)| height),
        audio_codec: audio_codec(input.audio.as_ref().map(Option::as_deref)),
        keyframe_interval_s: snapshot.keyframe_interval_s.map(|s| s.rounded(3)),
        fps: snapshot.fps.map(|s| s.rounded(2)),
        fps_cv: snapshot.fps_cv.map(|cv| round(cv, 3)),
        video_bps: snapshot.video_bps.map(|s| s.rounded(0)),
        timestamp_jumps: snapshot.timestamp_jumps,
        disconnects: snapshot.disconnects,
        queue_drops: input.queue_drops,
        recent_drops: snapshot
            .recording_drops
            .saturating_add(snapshot.other_drops),
        gop_samples: snapshot.gop_samples,
        observed_s: round(snapshot.observed_s, 1),
    }
}

fn stream_findings(
    input: &EvalInput,
    stream: &StreamInput,
    sub_available: bool,
    findings: &mut Vec<Finding>,
) {
    let snap = &stream.snapshot;
    let name = stream.stream.as_str();
    let where_ = on(name);
    let mut add = |code, severity, summary: String, advice| {
        findings.push(Finding {
            code,
            severity,
            stream: stream.stream.clone(),
            summary,
            advice,
        });
    };

    if let Some(keyframes) = snap
        .keyframe_interval_s
        .filter(|k| !input.reencoded && snap.gop_samples >= 3 && k.average > KEYFRAME_ADVISORY_S)
    {
        let severity = if keyframes.average > KEYFRAME_WARNING_S {
            Severity::Warning
        } else {
            Severity::Advisory
        };
        add(
            LONG_KEYFRAME_INTERVAL,
            severity,
            format!(
                "Keyframe every {:.1} s{where_}: live view and clips start slowly.",
                keyframes.average
            ),
            KEYFRAME_ADVICE,
        );
    }

    if name == "main" && stream.desktop_views > 0 && sub_available && input.viewed_cameras >= 2 {
        let (severity, summary) = match stream.size {
            Some((width, height)) => (
                if height >= GRID_ADVISORY_HEIGHT {
                    Severity::Advisory
                } else {
                    Severity::Info
                },
                format!(
                    "Grid is decoding the {width}×{height} main stream; a substream is available."
                ),
            ),
            None => (
                Severity::Info,
                "Grid is decoding the main stream; a substream is available.".to_owned(),
            ),
        };
        add(GRID_DECODING_MAIN_STREAM, severity, summary, GRID_ADVICE);
    }

    let steady = snap.gop_samples >= STEADY_MIN_GOPS && snap.observed_s >= STEADY_MIN_SECONDS;
    if let (true, Some(cv), Some(fps)) = (steady, snap.fps_cv, snap.fps) {
        if cv >= FPS_CV_ADVISORY {
            let severity = if cv >= FPS_CV_WARNING {
                Severity::Warning
            } else {
                Severity::Advisory
            };
            add(
                UNSTABLE_FPS,
                severity,
                format!(
                    "Frame rate{where_} varies between {:.1} and {:.1} fps.",
                    fps.min, fps.max
                ),
                FPS_ADVICE,
            );
        }
    }
    if let (true, false, Some(bps)) = (steady, input.reencoded, snap.video_bps) {
        if bps.max / bps.min.max(BITRATE_FLOOR_BPS) >= BITRATE_SWING {
            add(
                BITRATE_SWINGS,
                Severity::Advisory,
                format!(
                    "Bitrate{where_} swings from {} to {}.",
                    rate(bps.min),
                    rate(bps.max)
                ),
                BITRATE_ADVICE,
            );
        }
    }

    if snap.timestamp_jumps >= JUMPS_ADVISORY {
        let severity = if snap.timestamp_jumps >= JUMPS_WARNING {
            Severity::Warning
        } else {
            Severity::Advisory
        };
        add(
            TIMESTAMP_JUMPS,
            severity,
            format!(
                "Timestamps{where_} jumped {} in 10 minutes.",
                times(u64::from(snap.timestamp_jumps))
            ),
            JUMPS_ADVICE,
        );
    }

    if snap.disconnects >= RECONNECTS_ADVISORY {
        let severity = if snap.disconnects >= RECONNECTS_WARNING {
            Severity::Warning
        } else {
            Severity::Advisory
        };
        add(
            FREQUENT_RECONNECTS,
            severity,
            format!(
                "Connection{where_} dropped {} in the last hour.",
                times(u64::from(snap.disconnects))
            ),
            RECONNECTS_ADVICE,
        );
    }

    if snap.recording_drops > 0 {
        add(
            QUEUE_DROPS,
            Severity::Warning,
            format!(
                "Recording{where_} skipped {} in the last minute.",
                frames(snap.recording_drops)
            ),
            RECORDING_DROPS_ADVICE,
        );
    }
    if snap.other_drops >= OTHER_DROPS_ADVISORY {
        add(
            QUEUE_DROPS,
            Severity::Advisory,
            format!(
                "A viewer or plugin{where_} fell behind and skipped {}.",
                frames(snap.other_drops)
            ),
            OTHER_DROPS_ADVICE,
        );
    }

    if let Some(Some(label)) = &stream.audio {
        if !crate::pipeline::audio::recordable(label) {
            let summary = match audio_name(label) {
                "other" => format!("Sound{where_} is in a format recordings cannot keep."),
                known => format!("Sound{where_} is {known}: recordings keep no sound."),
            };
            add(
                AUDIO_CODEC_NOTICE,
                Severity::Advisory,
                summary,
                AUDIO_ADVICE,
            );
        }
    }

    if stream.codec == Some("h265") && !input.reencoded {
        let depth = if snap.profile == Some("main-10") {
            " (10-bit)"
        } else {
            ""
        };
        add(
            H265_COMPATIBILITY_NOTE,
            Severity::Info,
            format!("{} is H.265{depth}.", stream_title(name)),
            H265_ADVICE,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// Feed `count` video units 40 ms apart on both clocks from `start`,
    /// timestamps from 0, a keyframe every 2 s.
    fn feed(meter: &mut HealthMeter, start: Instant, count: u64) {
        for i in 0..count {
            let at = start + Duration::from_millis(i * 40);
            meter.observe(i % 50 == 0, 100, Some(i * 40 * MS), at);
        }
    }

    #[test]
    fn keyframe_interval_is_measured_on_the_camera_clock() {
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        // 25 fps, a keyframe every 2 s; arrival times jitter, timestamps do not.
        let mut last = start;
        for i in 0..=500u64 {
            last = start + Duration::from_millis(i * 40 + (i % 3) * 15);
            meter.observe(i % 50 == 0, 1000, Some(i * 40 * MS), last);
        }
        let snap = meter.snapshot(last);
        assert_eq!(snap.gop_samples, 10);
        let keyframes = snap.keyframe_interval_s.unwrap();
        assert_eq!(keyframes.latest, 2.0);
        assert_eq!(keyframes.average, 2.0);
        assert_eq!(keyframes.max, 2.0);
        assert_eq!(snap.timestamp_jumps, 0);
        assert!(snap.observed_s >= 20.0);
        let fps = snap.fps.unwrap();
        assert!((fps.average - 25.0).abs() < 1e-9, "{fps:?}");
        assert!(snap.fps_cv.unwrap() < 1e-6);
    }

    #[test]
    fn fps_and_bitrate_are_per_gop() {
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        let mut at = start;
        let mut ts = 0u64;
        // 2 s GOPs: 50 frames of 1000 bytes, then 25 frames of 4000 bytes.
        for gop in 0..8u64 {
            let (frames, step, bytes) = if gop % 2 == 0 {
                (50u64, 40u64, 1000usize)
            } else {
                (25, 80, 4000)
            };
            for i in 0..frames {
                meter.observe(i == 0, bytes, Some(ts * MS), at);
                ts += step;
                at += Duration::from_millis(step);
            }
        }
        meter.observe(true, 1000, Some(ts * MS), at);
        let snap = meter.snapshot(at);
        assert_eq!(snap.gop_samples, 8);
        let fps = snap.fps.unwrap();
        assert_eq!((fps.min, fps.max, fps.latest), (12.5, 25.0, 12.5));
        let bps = snap.video_bps.unwrap();
        // 50 × 1000 B in 2 s = 200 kbit/s; 25 × 4000 B in 2 s = 400 kbit/s.
        assert_eq!((bps.min, bps.max), (200_000.0, 400_000.0));
        assert!((snap.fps_cv.unwrap() - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn b_frames_are_not_timestamp_jumps() {
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        // Decode times rise; presentation times go back a frame or two
        // (I P B B P B B …). Neither is a jump.
        let pts = [0u64, 120, 40, 80, 240, 160, 200, 360, 280, 320];
        let mut pts_only = HealthMeter::new(start);
        for (i, presented) in (0u64..).zip(pts) {
            let at = start + Duration::from_millis(i * 40);
            meter.observe(i == 0, 100, Some(i * 40 * MS), at);
            pts_only.observe(i == 0, 100, Some(presented * MS), at);
        }
        assert_eq!(meter.snapshot(start).timestamp_jumps, 0, "decode times");
        assert_eq!(
            pts_only.snapshot(start).timestamp_jumps,
            0,
            "presentation times only"
        );
    }

    #[test]
    fn backward_and_forward_jumps_count_but_real_pauses_do_not() {
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        let at = |ms: u64| start + Duration::from_millis(ms);
        meter.observe(true, 100, Some(10_000 * MS), at(0));
        meter.observe(false, 100, Some(10_040 * MS), at(40));
        // Back 10 s.
        meter.observe(false, 100, Some(40 * MS), at(80));
        assert_eq!(meter.snapshot(at(80)).timestamp_jumps, 1);
        // Ahead 5 s while 40 ms passed.
        meter.observe(false, 100, Some(5_080 * MS), at(120));
        assert_eq!(meter.snapshot(at(120)).timestamp_jumps, 2);
        // The GOP the jumps happened in is not measured.
        meter.observe(true, 100, Some(5_120 * MS), at(160));
        assert_eq!(meter.snapshot(at(160)).gop_samples, 0);
        // A real 5 s pause moves both clocks: not a jump.
        meter.observe(false, 100, Some(10_120 * MS), at(5_160));
        meter.observe(true, 100, Some(10_160 * MS), at(5_200));
        let snap = meter.snapshot(at(5_200));
        assert_eq!(snap.timestamp_jumps, 2);
        assert_eq!(snap.gop_samples, 1);
        let keyframes = snap.keyframe_interval_s.unwrap();
        assert!((keyframes.latest - 5.04).abs() < 1e-9, "{keyframes:?}");
    }

    #[test]
    fn a_reconnect_resets_clocks_and_counts_only_delivered_connections() {
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        meter.disconnected(start);
        assert_eq!(meter.snapshot(start).disconnects, 0, "nothing delivered");
        feed(&mut meter, start, 100);
        let lost = start + Duration::from_secs(4);
        meter.disconnected(lost);
        assert_eq!(meter.snapshot(lost).disconnects, 1);
        assert_eq!(meter.snapshot(lost).observed_s, 0.0);
        // A failed attempt delivers nothing: not counted again.
        meter.disconnected(lost + Duration::from_secs(1));
        assert_eq!(meter.snapshot(lost).disconnects, 1);
        // The new connection's clock starts at 0 again: not a jump.
        let back = lost + Duration::from_secs(2);
        feed(&mut meter, back, 101);
        let snap = meter.snapshot(back + Duration::from_secs(4));
        assert_eq!(snap.timestamp_jumps, 0);
        assert_eq!(snap.gop_samples, 1 + 2, "GOPs before and after");
        assert_eq!(snap.disconnects, 1);
    }

    #[test]
    fn old_events_leave_their_windows() {
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        meter.observe(true, 100, Some(10_000 * MS), start);
        meter.observe(false, 100, Some(0), start);
        meter.disconnected(start);
        meter.sample_drops(start, 0, 0);
        meter.sample_drops(start + Duration::from_secs(5), 10, 30);
        let soon = meter.snapshot(start + Duration::from_secs(5));
        assert_eq!(
            (
                soon.timestamp_jumps,
                soon.disconnects,
                soon.recording_drops,
                soon.other_drops
            ),
            (1, 1, 10, 30)
        );
        let later = meter.snapshot(start + Duration::from_secs(70));
        assert_eq!(
            (later.recording_drops, later.other_drops),
            (0, 0),
            "a minute"
        );
        assert_eq!(later.timestamp_jumps, 1);
        let much_later = meter.snapshot(start + Duration::from_secs(11 * 60));
        assert_eq!(much_later.timestamp_jumps, 0, "10 minutes");
        assert_eq!(much_later.disconnects, 1);
        assert_eq!(
            meter
                .snapshot(start + Duration::from_secs(61 * 60))
                .disconnects,
            0,
            "an hour"
        );
    }

    #[test]
    fn drop_totals_are_sampled_at_most_every_five_seconds_and_only_rises_count() {
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        assert!(meter.wants_drop_sample(start));
        meter.sample_drops(start, 5, 100);
        assert!(!meter.wants_drop_sample(start + Duration::from_secs(4)));
        assert!(meter.wants_drop_sample(start + Duration::from_secs(5)));
        // A viewer with 100 drops left, a new one lost 20.
        meter.sample_drops(start + Duration::from_secs(5), 5, 0);
        meter.sample_drops(start + Duration::from_secs(10), 5, 20);
        let snap = meter.snapshot(start + Duration::from_secs(10));
        assert_eq!((snap.recording_drops, snap.other_drops), (0, 20));
    }

    #[test]
    fn state_stays_bounded_over_a_simulated_day() {
        assert!(std::mem::size_of::<HealthMeter>() < 4096);
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        let mut ts = 0u64;
        // A day at 25 fps (about 2.2 M units), with a jump every 10 minutes,
        // a reconnect every hour and drop totals whenever due.
        for i in 0..(24 * 3600 * 25u64) {
            let at = start + Duration::from_millis(i * 40);
            ts += 40;
            if i % 15_000 == 0 {
                ts += 60_000;
            }
            if i % 90_000 == 0 {
                meter.disconnected(at);
            }
            let keyframe = i % 50 == 0;
            meter.observe(keyframe, 2000, Some(ts * MS), at);
            if keyframe && meter.wants_drop_sample(at) {
                meter.sample_drops(at, i / 1000, i / 100);
            }
        }
        assert!(meter.gops.len() <= GOP_SAMPLES);
        assert!(meter.jumps.len() <= EVENT_SAMPLES);
        assert!(meter.disconnects.len() <= EVENT_SAMPLES);
        assert!(meter.drops.len() <= DROP_SAMPLES);
        let snap = meter.snapshot(start + Duration::from_millis(24 * 3600 * 25 * 40));
        assert_eq!(snap.gop_samples, GOP_SAMPLES as u32);
        assert!(snap.timestamp_jumps <= 1, "{snap:?}");
        assert!(snap.disconnects <= 1, "{snap:?}");
    }

    #[test]
    fn units_without_timestamps_are_timed_on_arrival_without_jump_checks() {
        let start = Instant::now();
        let mut meter = HealthMeter::new(start);
        for i in 0..=100u64 {
            meter.observe(
                i % 50 == 0,
                100,
                None,
                start + Duration::from_millis(i * 40),
            );
        }
        let snap = meter.snapshot(start + Duration::from_secs(4));
        assert_eq!(snap.gop_samples, 2);
        assert_eq!(snap.keyframe_interval_s.unwrap().average, 2.0);
        assert_eq!(snap.timestamp_jumps, 0);
    }

    // Evaluation.

    fn spread(value: f64) -> Spread {
        Spread {
            latest: value,
            average: value,
            min: value,
            max: value,
        }
    }

    fn healthy(stream: &str) -> StreamInput {
        StreamInput {
            stream: stream.into(),
            state: "streaming",
            desktop_views: 0,
            codec: Some("h264"),
            size: Some((1920, 1080)),
            queue_drops: 0,
            audio: Some(Some("AAC".into())),
            snapshot: HealthSnapshot {
                keyframe_interval_s: Some(spread(2.0)),
                fps: Some(Spread {
                    latest: 25.0,
                    average: 25.0,
                    min: 24.8,
                    max: 25.1,
                }),
                fps_cv: Some(0.01),
                video_bps: Some(Spread {
                    latest: 2_000_000.0,
                    average: 2_000_000.0,
                    min: 1_600_000.0,
                    max: 2_400_000.0,
                }),
                gop_samples: 30,
                observed_s: 600.0,
                profile: Some("main"),
                ..HealthSnapshot::default()
            },
        }
    }

    fn camera(streams: Vec<StreamInput>) -> EvalInput {
        EvalInput {
            camera_id: "cam-1".into(),
            reencoded: false,
            viewed_cameras: 1,
            streams,
        }
    }

    fn codes(health: &CameraHealth) -> Vec<(&'static str, Severity)> {
        health
            .findings
            .iter()
            .map(|f| (f.code, f.severity))
            .collect()
    }

    fn with(mut stream: StreamInput, change: impl FnOnce(&mut StreamInput)) -> StreamInput {
        change(&mut stream);
        stream
    }

    #[test]
    fn a_healthy_camera_has_no_findings() {
        let health = evaluate(&camera(vec![healthy("main"), healthy("sub")]));
        assert_eq!(health.status, Status::Healthy);
        assert!(health.findings.is_empty(), "{:?}", health.findings);
        assert_eq!(health.streams.len(), 2);
        assert_eq!(health.streams[0].audio_codec, Some("AAC"));
    }

    #[test]
    fn long_keyframe_intervals_at_both_edges() {
        let interval = |seconds: f64| {
            evaluate(&camera(vec![with(healthy("main"), |s| {
                s.snapshot.keyframe_interval_s = Some(spread(seconds));
            })]))
        };
        assert_eq!(interval(4.0).status, Status::Healthy, "exactly 4 s is fine");
        let advisory = interval(4.1);
        assert_eq!(
            codes(&advisory),
            [(LONG_KEYFRAME_INTERVAL, Severity::Advisory)]
        );
        assert_eq!(advisory.status, Status::Advisory);
        assert_eq!(
            advisory.findings[0].summary,
            "Keyframe every 4.1 s: live view and clips start slowly."
        );
        assert_eq!(advisory.findings[0].advice, KEYFRAME_ADVICE);
        let warning = interval(6.1);
        assert_eq!(
            codes(&warning),
            [(LONG_KEYFRAME_INTERVAL, Severity::Warning)]
        );
        assert_eq!(warning.status, Status::Warning);
        // Too few GOPs: not judged.
        let few = evaluate(&camera(vec![with(healthy("main"), |s| {
            s.snapshot.keyframe_interval_s = Some(spread(8.0));
            s.snapshot.gop_samples = 2;
        })]));
        assert!(few.findings.is_empty());
        assert_eq!(few.status, Status::Unknown);
    }

    #[test]
    fn an_unsteady_frame_rate() {
        let fps = |cv: f64| {
            evaluate(&camera(vec![with(healthy("main"), |s| {
                s.snapshot.fps_cv = Some(cv);
                s.snapshot.fps = Some(Spread {
                    latest: 25.0,
                    average: 18.0,
                    min: 9.8,
                    max: 25.0,
                });
            })]))
        };
        assert!(fps(0.19).findings.is_empty());
        let advisory = fps(0.2);
        assert_eq!(codes(&advisory), [(UNSTABLE_FPS, Severity::Advisory)]);
        assert_eq!(
            advisory.findings[0].summary,
            "Frame rate varies between 9.8 and 25.0 fps."
        );
        assert_eq!(codes(&fps(0.4)), [(UNSTABLE_FPS, Severity::Warning)]);
        // Not enough evidence yet.
        let early = evaluate(&camera(vec![with(healthy("main"), |s| {
            s.snapshot.fps_cv = Some(0.5);
            s.snapshot.observed_s = 15.0;
        })]));
        assert!(early.findings.is_empty());
    }

    #[test]
    fn bitrate_swings_are_advisory_only() {
        let swing = |min: f64, max: f64| {
            evaluate(&camera(vec![with(healthy("main"), |s| {
                s.snapshot.video_bps = Some(Spread {
                    latest: max,
                    average: (min + max) / 2.0,
                    min,
                    max,
                });
            })]))
        };
        let swings = swing(600_000.0, 6_200_000.0);
        assert_eq!(codes(&swings), [(BITRATE_SWINGS, Severity::Advisory)]);
        assert_eq!(
            swings.findings[0].summary,
            "Bitrate swings from 600 kbit/s to 6.2 Mbit/s."
        );
        assert!(swing(1_000_000.0, 3_900_000.0).findings.is_empty());
        // A still scene's near-empty GOP is floored at 64 kbit/s.
        assert!(swing(1_000.0, 200_000.0).findings.is_empty());
        assert_eq!(swing(1_000.0, 20_000_000.0).status, Status::Advisory);
    }

    #[test]
    fn timestamp_jumps_reconnects_and_drops() {
        let jumps = |n: u32| {
            evaluate(&camera(vec![with(healthy("main"), |s| {
                s.snapshot.timestamp_jumps = n;
            })]))
        };
        assert!(jumps(2).findings.is_empty());
        assert_eq!(codes(&jumps(4)), [(TIMESTAMP_JUMPS, Severity::Advisory)]);
        assert_eq!(
            jumps(4).findings[0].summary,
            "Timestamps jumped 4 times in 10 minutes."
        );
        assert_eq!(codes(&jumps(10)), [(TIMESTAMP_JUMPS, Severity::Warning)]);

        // Counted while the camera is still away, too.
        let reconnects = |n: u32| {
            evaluate(&camera(vec![with(healthy("main"), |s| {
                s.state = "retrying";
                s.snapshot = HealthSnapshot {
                    disconnects: n,
                    ..HealthSnapshot::default()
                };
            })]))
        };
        assert_eq!(reconnects(2).status, Status::Unknown);
        assert!(reconnects(2).findings.is_empty());
        let five = reconnects(5);
        assert_eq!(codes(&five), [(FREQUENT_RECONNECTS, Severity::Advisory)]);
        assert_eq!(
            five.findings[0].summary,
            "Connection dropped 5 times in the last hour."
        );
        assert_eq!(
            codes(&reconnects(6)),
            [(FREQUENT_RECONNECTS, Severity::Warning)]
        );

        let drops = |recording: u64, other: u64| {
            evaluate(&camera(vec![with(healthy("main"), |s| {
                s.snapshot.recording_drops = recording;
                s.snapshot.other_drops = other;
            })]))
        };
        assert!(drops(0, 24).findings.is_empty());
        let recording = drops(120, 0);
        assert_eq!(codes(&recording), [(QUEUE_DROPS, Severity::Warning)]);
        assert_eq!(
            recording.findings[0].summary,
            "Recording skipped 120 frames in the last minute."
        );
        assert_eq!(recording.findings[0].advice, RECORDING_DROPS_ADVICE);
        let viewer = drops(0, 60);
        assert_eq!(codes(&viewer), [(QUEUE_DROPS, Severity::Advisory)]);
        assert_eq!(viewer.findings[0].advice, OTHER_DROPS_ADVICE);
        assert_eq!(
            viewer.findings[0].summary,
            "A viewer or plugin fell behind and skipped 60 frames."
        );
    }

    #[test]
    fn the_grid_decoding_the_main_stream() {
        let grid = |height: Option<u32>, sub: Option<&'static str>, viewed: usize| {
            let main = with(healthy("main"), |s| {
                s.desktop_views = 1;
                s.size = height.map(|h| (h * 16 / 9, h));
            });
            let mut streams = vec![main];
            if let Some(state) = sub {
                streams.push(with(healthy("sub"), |s| s.state = state));
            }
            evaluate(&EvalInput {
                viewed_cameras: viewed,
                ..camera(streams)
            })
        };
        let uhd = grid(Some(2160), Some("idle"), 4);
        assert_eq!(
            codes(&uhd),
            [(GRID_DECODING_MAIN_STREAM, Severity::Advisory)]
        );
        assert_eq!(
            uhd.findings[0].summary,
            "Grid is decoding the 3840×2160 main stream; a substream is available."
        );
        assert_eq!(uhd.status, Status::Advisory);
        let hd = grid(Some(1080), Some("disconnected"), 4);
        assert_eq!(codes(&hd), [(GRID_DECODING_MAIN_STREAM, Severity::Info)]);
        assert_eq!(hd.status, Status::Healthy, "info never changes the verdict");
        assert_eq!(
            codes(&grid(None, Some("idle"), 4)),
            [(GRID_DECODING_MAIN_STREAM, Severity::Info)]
        );
        assert!(
            grid(Some(2160), Some("idle"), 1).findings.is_empty(),
            "single view"
        );
        assert!(
            grid(Some(2160), None, 4).findings.is_empty(),
            "no substream"
        );
        assert!(grid(Some(2160), Some("retrying"), 4).findings.is_empty());
        assert!(grid(Some(2160), Some("unavailable"), 4).findings.is_empty());
        // One URL for both: nothing to switch to.
        let shared = evaluate(&EvalInput {
            viewed_cameras: 4,
            ..camera(vec![with(healthy("main+sub"), |s| {
                s.desktop_views = 1;
                s.size = Some((3840, 2160));
            })])
        });
        assert!(shared.findings.is_empty());
    }

    #[test]
    fn audio_that_recordings_cannot_keep() {
        let audio = |label: Option<&str>| {
            evaluate(&camera(vec![with(healthy("main"), |s| {
                s.audio = Some(label.map(str::to_owned));
            })]))
        };
        let g726 = audio(Some("G.726"));
        assert_eq!(codes(&g726), [(AUDIO_CODEC_NOTICE, Severity::Advisory)]);
        assert_eq!(
            g726.findings[0].summary,
            "Sound is G.726: recordings keep no sound."
        );
        assert!(audio(Some("AAC")).findings.is_empty());
        assert!(audio(None).findings.is_empty());
        assert_eq!(audio(None).streams[0].audio_codec, Some("none"));
        // A camera's own text never leaves: an unknown format is "other".
        let odd = audio(Some("X-PRIVATE-CODEC"));
        assert_eq!(odd.streams[0].audio_codec, Some("other"));
        let text = serde_json::to_string(&odd).unwrap();
        assert!(!text.contains("PRIVATE"), "{text}");
    }

    #[test]
    fn profiles_have_fixed_names() {
        assert_eq!(profile_name("high"), "high");
        assert_eq!(profile_name("main-10"), "main-10");
        assert_eq!(profile_name("anything a camera says"), "other");
    }

    #[test]
    fn h265_is_a_note_only() {
        let health = evaluate(&camera(vec![with(healthy("main"), |s| {
            s.codec = Some("h265");
            s.snapshot.profile = Some("main-10");
        })]));
        assert_eq!(codes(&health), [(H265_COMPATIBILITY_NOTE, Severity::Info)]);
        assert_eq!(health.findings[0].summary, "Main stream is H.265 (10-bit).");
        assert_eq!(health.status, Status::Healthy);
    }

    #[test]
    fn a_reencoded_camera_skips_what_its_encoder_decides() {
        let health = evaluate(&EvalInput {
            reencoded: true,
            ..camera(vec![with(healthy("main"), |s| {
                s.codec = Some("h265");
                s.snapshot.keyframe_interval_s = Some(spread(8.0));
                s.snapshot.video_bps = Some(Spread {
                    latest: 1.0,
                    average: 1.0,
                    min: 100_000.0,
                    max: 9_000_000.0,
                });
                s.snapshot.timestamp_jumps = 4;
            })])
        });
        assert_eq!(codes(&health), [(TIMESTAMP_JUMPS, Severity::Advisory)]);
        assert!(health.reencoded);
        let text = serde_json::to_value(&health).unwrap();
        assert_eq!(text["reencoded"], serde_json::json!(true));
        let plain = serde_json::to_value(evaluate(&camera(vec![healthy("main")]))).unwrap();
        assert!(plain.get("reencoded").is_none());
    }

    #[test]
    fn too_little_data_or_disconnected_waits_for_data() {
        let early = evaluate(&camera(vec![with(healthy("main"), |s| {
            s.snapshot.gop_samples = 2;
        })]));
        assert_eq!(early.status, Status::Unknown);
        assert!(early.findings.is_empty());
        let short = evaluate(&camera(vec![with(healthy("main"), |s| {
            s.snapshot.observed_s = 9.0;
        })]));
        assert_eq!(short.status, Status::Unknown);
        for state in ["disconnected", "unavailable", "connecting", "retrying"] {
            let away = evaluate(&camera(vec![StreamInput {
                stream: "main".into(),
                state,
                ..StreamInput::default()
            }]));
            assert_eq!(away.status, Status::Unknown, "{state}");
            assert!(away.findings.is_empty(), "{state}");
        }
        let idle = evaluate(&camera(vec![with(healthy("main"), |s| s.state = "idle")]));
        assert_eq!(
            idle.status,
            Status::Healthy,
            "connected with nobody reading"
        );
        assert_eq!(evaluate(&camera(Vec::new())).status, Status::Unknown);
    }

    #[test]
    fn findings_come_in_a_fixed_order() {
        let input = EvalInput {
            viewed_cameras: 3,
            ..camera(vec![
                with(healthy("other_2"), |s| s.snapshot.timestamp_jumps = 12),
                with(healthy("sub"), |s| {
                    s.snapshot.keyframe_interval_s = Some(spread(5.0));
                    s.codec = Some("h265");
                }),
                with(healthy("main"), |s| {
                    s.desktop_views = 2;
                    s.size = Some((3840, 2160));
                    s.snapshot.keyframe_interval_s = Some(spread(5.0));
                    s.snapshot.timestamp_jumps = 3;
                    s.codec = Some("h265");
                }),
            ])
        };
        let health = evaluate(&input);
        let order: Vec<_> = health
            .findings
            .iter()
            .map(|f| (f.severity, f.code, f.stream.as_str()))
            .collect();
        assert_eq!(
            order,
            [
                (Severity::Warning, TIMESTAMP_JUMPS, "other_2"),
                (Severity::Advisory, LONG_KEYFRAME_INTERVAL, "main"),
                (Severity::Advisory, LONG_KEYFRAME_INTERVAL, "sub"),
                (Severity::Advisory, GRID_DECODING_MAIN_STREAM, "main"),
                (Severity::Advisory, TIMESTAMP_JUMPS, "main"),
                (Severity::Info, H265_COMPATIBILITY_NOTE, "main"),
                (Severity::Info, H265_COMPATIBILITY_NOTE, "sub"),
            ]
        );
        assert_eq!(health.status, Status::Warning);
        assert_eq!(
            health.findings[2].summary,
            "Keyframe every 5.0 s on the substream: live view and clips start slowly."
        );
        assert_eq!(
            health.findings[0].summary,
            "Timestamps on other stream 2 jumped 12 times in 10 minutes."
        );
        assert_eq!(health.findings[6].summary, "Substream is H.265.");
        assert_eq!(evaluate(&input), health, "deterministic");
    }

    #[test]
    fn the_wire_shape_is_snake_case_and_rounded() {
        let health = evaluate(&camera(vec![with(healthy("main"), |s| {
            s.snapshot.keyframe_interval_s = Some(spread(2.000_04));
            s.snapshot.observed_s = 12.345;
        })]));
        let value = serde_json::to_value(&health).unwrap();
        assert_eq!(value["status"], "healthy");
        assert_eq!(value["camera_id"], "cam-1");
        let stream = &value["streams"][0];
        assert_eq!(stream["stream"], "main");
        assert_eq!(stream["codec"], "h264");
        assert_eq!(stream["profile"], "main");
        assert_eq!(stream["width"], 1920);
        assert_eq!(stream["keyframe_interval_s"]["average"], 2.0);
        assert_eq!(stream["observed_s"], 12.3);
        assert_eq!(stream["recent_drops"], 0);
        let warning = evaluate(&camera(vec![with(healthy("main"), |s| {
            s.snapshot.recording_drops = 1;
        })]));
        let value = serde_json::to_value(&warning).unwrap();
        assert_eq!(value["status"], "warning");
        assert_eq!(value["findings"][0]["severity"], "warning");
        assert_eq!(value["findings"][0]["code"], "queue_drops");
        assert_eq!(value["findings"][0]["stream"], "main");
        assert_eq!(
            value["findings"][0]["summary"],
            "Recording skipped 1 frame in the last minute."
        );
    }
}
