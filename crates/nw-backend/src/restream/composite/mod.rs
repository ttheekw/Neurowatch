//! The composite views: one RTSP stream showing several cameras in a grid.
//!
//! - Stitched View (`/views/stitched`): every included camera, all the
//!   time.
//! - Motion View (`/views/motion`): cameras with motion now or within the
//!   inactivity window; a quiet branded screen when there are none
//!   ([`art::Slate`]).
//! - Smart View (`/views/smart`): every included camera, those with motion,
//!   object detection or the cameras' own analytics (intrusion, line
//!   crossing) brought forward large for a while ([`director`]).
//!
//! Tiles glide to their places ([`tiles::Place`]).
//!
//! Strictly on demand: a view composes, decodes and encodes only while a
//! player watches it (or just described it, [`DESCRIBE_LINGER`]); with no
//! player nothing runs at all, not even a thread. Each running view has
//! one thread of its own that, at the configured rate:
//!
//! 1. works out the cameras to show (configuration order, at most
//!    [`MAX_TILES`]),
//! 2. keeps one [`Tile`] per camera, which reuses pictures already decoded
//!    for the desktop and decodes the camera's sub stream itself only when
//!    there are none ([`tiles`]),
//! 3. draws them letterboxed with their names ([`canvas`], [`art`]),
//! 4. encodes the picture with a hardware H.264 encoder or VP8
//!    ([`encoder`]) and hands the RTP packets to its players.
//!
//! Isolation: everything a view reads from the application it reads
//! without waiting, every queue it shares with a camera is bounded and
//! droppable, and every failure (an encoder, a decoder, a camera) ends at
//! most this view's stream; players then reconnect.

pub mod art;
pub mod canvas;
pub mod director;
pub mod encoder;
pub mod tiles;

#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use nw_core::camera::CameraConfig;

use super::activity::SharedActivity;
use super::config::{
    CompositeConfig, VideoFormat, DEFAULT_FPS, DEFAULT_HEIGHT, DEFAULT_WIDTH, MAX_FPS,
};
use super::layout::{self, even, letterbox, Rect, MAX_TILES};
use super::rtp::{nal_units, ntp_from_unix_us, Packetizer, Payload};
use super::server::{Directory, Found};
use super::source::{
    random_u32, Batch, Codec, Fanout, MediaSource, StreamDescription, Track, DESCRIBE_LINGER,
    DESCRIBE_TIMEOUT, LINGER,
};
use super::urls::{resolve, Target, ViewKind};
use art::{Lettering, Slate};
use canvas::{Canvas, Yuv};
use director::Director;
use encoder::{Choice, Encoded, EncoderPipeline};
use tiles::{Counted, Counters, Snapshot, Tile, ViewInputs};

const VIDEO_PT: u8 = 96;
/// How often a running view reads the cameras and settings again.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(1);
/// How long a starting view waits for its first look at the settings.
const FIRST_SNAPSHOT_WAIT: Duration = Duration::from_millis(500);
/// How often the view's RTCP sender report goes out.
const REPORT_EVERY: Duration = Duration::from_secs(5);
/// Pixels between neighbouring tiles (on each side of a tile).
const TILE_GAP: u32 = 2;
/// At most one tile of a view starts its own decoder in this long, so a
/// large view does not start dozens at once.
const DECODER_START_EVERY: Duration = Duration::from_millis(250);
/// Largest composite picture accepted from the settings.
const MAX_SIZE: (u32, u32) = (3840, 2160);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// A view's picture size and rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Default for Geometry {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            fps: DEFAULT_FPS,
        }
    }
}

impl Geometry {
    /// From the settings; a size or rate out of range is the default.
    pub fn of(settings: &CompositeConfig) -> Self {
        let sized = (16..=MAX_SIZE.0).contains(&settings.width)
            && (16..=MAX_SIZE.1).contains(&settings.height);
        let (width, height) = if sized {
            (even(settings.width), even(settings.height))
        } else {
            (DEFAULT_WIDTH, DEFAULT_HEIGHT)
        };
        let fps = if (1..=MAX_FPS).contains(&settings.fps) {
            settings.fps
        } else {
            DEFAULT_FPS
        };
        Self { width, height, fps }
    }

    fn frame(&self) -> Duration {
        Duration::from_nanos(1_000_000_000 / u64::from(self.fps.max(1)))
    }
}

/// The cameras in the composite views, in configuration order.
fn included(snapshot: &Snapshot) -> impl Iterator<Item = &CameraConfig> {
    snapshot
        .cameras
        .iter()
        .filter(|camera| snapshot.settings.includes(&camera.id))
}

/// The included cameras with recent activity for `kind`.
fn active(kind: ViewKind, snapshot: &Snapshot, activity: &SharedActivity) -> Vec<String> {
    activity.active(kind, included(snapshot).map(|camera| camera.id.as_str()))
}

/// The cameras `kind` shows now, in configuration order and at most
/// [`MAX_TILES`]: the included ones, for the Motion View only those with
/// recent motion. `forward`, the cameras the Smart View shows large, have a
/// place even when they come after the last one that fits.
pub fn wanted(
    kind: ViewKind,
    snapshot: &Snapshot,
    activity: &SharedActivity,
    forward: &[String],
) -> Vec<CameraConfig> {
    let moving = (kind == ViewKind::Motion).then(|| active(kind, snapshot, activity));
    let shown: Vec<&CameraConfig> = included(snapshot)
        .filter(|camera| moving.as_ref().is_none_or(|ids| ids.contains(&camera.id)))
        .collect();
    let mut room = MAX_TILES.saturating_sub(forward.len());
    shown
        .into_iter()
        .filter(|camera| {
            if forward.contains(&camera.id) {
                return true;
            }
            let fits = room > 0;
            room = room.saturating_sub(1);
            fits
        })
        .take(MAX_TILES)
        .cloned()
        .collect()
}

/// What a view says when it has no camera to show; `any`: there are cameras
/// it could show.
pub fn idle_text(kind: ViewKind, any: bool) -> &'static str {
    match kind {
        ViewKind::Motion if any => "All quiet. Cameras appear here when something moves.",
        _ => "No cameras to show yet. Choose them on the Restreaming page.",
    }
}

/// `cell` less `gap` pixels on every side.
fn inset(cell: Rect, gap: u32) -> Rect {
    Rect::new(
        cell.x.saturating_add(gap),
        cell.y.saturating_add(gap),
        cell.width.saturating_sub(gap.saturating_mul(2)),
        cell.height.saturating_sub(gap.saturating_mul(2)),
    )
}

/// What the view's settings check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Go,
    /// The picture size, rate or video format changed: the stream starts again.
    Restart,
}

/// A running view's picture.
struct Compositor {
    kind: ViewKind,
    inputs: Arc<dyn ViewInputs>,
    activity: Arc<SharedActivity>,
    counters: Arc<Counters>,
    geometry: Geometry,
    snapshot: Option<Snapshot>,
    snapshot_at: Option<Instant>,
    tiles: Vec<Tile>,
    /// When the next tile may start its own decoder.
    next_decoder_start: Option<Instant>,
    canvas: Canvas,
    letters: Lettering,
    slate: Slate,
    director: Director,
    started: Instant,
}

impl Compositor {
    fn new(
        kind: ViewKind,
        inputs: Arc<dyn ViewInputs>,
        activity: Arc<SharedActivity>,
        counters: Arc<Counters>,
        geometry: Geometry,
    ) -> Self {
        Self {
            kind,
            inputs,
            activity,
            counters,
            geometry,
            snapshot: None,
            snapshot_at: None,
            tiles: Vec::new(),
            next_decoder_start: None,
            canvas: Canvas::new(geometry.width, geometry.height),
            letters: Lettering::default(),
            slate: Slate::default(),
            director: Director::default(),
            started: Instant::now(),
        }
    }

    fn accept(&mut self, snapshot: Snapshot, now: Instant) {
        self.activity.set_window(Duration::from_secs(u64::from(
            snapshot.settings.inactivity_secs,
        )));
        self.snapshot = Some(snapshot);
        self.snapshot_at = Some(now);
    }

    /// Read the cameras and settings again when due (never waits: when
    /// they cannot be read now, the last ones serve until the next tick).
    fn refresh(&mut self, now: Instant) -> Refresh {
        if self
            .snapshot_at
            .is_some_and(|at| now.saturating_duration_since(at) < SNAPSHOT_EVERY)
        {
            return Refresh::Go;
        }
        let Some(snapshot) = self.inputs.snapshot() else {
            return Refresh::Go;
        };
        if Geometry::of(&snapshot.settings) != self.geometry
            || snapshot.settings.codec != self.format()
        {
            return Refresh::Restart;
        }
        self.accept(snapshot, now);
        Refresh::Go
    }

    /// The video format asked for.
    fn format(&self) -> VideoFormat {
        self.snapshot
            .as_ref()
            .map_or_else(VideoFormat::default, |snapshot| snapshot.settings.codec)
    }

    /// Keep a tile for each of `wanted`, in its order: existing tiles
    /// carry on, new ones start, the rest stop (dropped).
    fn reconcile(&mut self, wanted: &[CameraConfig], now: Instant) {
        let mut old = std::mem::take(&mut self.tiles);
        for camera in wanted {
            match old.iter().position(|tile| tile.camera().id == camera.id) {
                Some(at) => {
                    let mut tile = old.swap_remove(at);
                    tile.update(camera);
                    self.tiles.push(tile);
                }
                None => self.tiles.push(Tile::new(
                    camera.clone(),
                    Arc::clone(&self.inputs),
                    Arc::clone(&self.counters),
                    self.geometry.fps,
                    now,
                )),
            }
        }
    }

    /// The cameras to show large: the Smart View's with activity.
    fn forward(&mut self, now: Instant) -> Vec<String> {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return Vec::new();
        };
        if self.kind != ViewKind::Smart {
            return Vec::new();
        }
        let present: Vec<&str> = included(snapshot).map(|c| c.id.as_str()).collect();
        let active = active(self.kind, snapshot, &self.activity);
        self.director.update(&active, &present, now)
    }

    /// Send every tile to its place: a grid, or `forward` large with the
    /// others around them.
    fn arrange(&mut self, forward: &[String], grow: bool, now: Instant) {
        let (width, height) = (self.canvas.width(), self.canvas.height());
        let is_forward = |tile: &Tile| forward.contains(&tile.camera().id);
        let big = self.tiles.iter().filter(|tile| is_forward(tile)).count();
        if big == 0 || big == self.tiles.len() {
            let cells = layout::tiles(self.tiles.len(), width, height);
            for (tile, cell) in self.tiles.iter_mut().zip(cells) {
                let large = big > 0 && forward.contains(&tile.camera().id);
                tile.place.aim(cell, large, grow, now);
            }
            return;
        }
        let (large, around) = layout::focus(big, self.tiles.len() - big, width, height);
        let mut around = around.into_iter();
        for tile in &mut self.tiles {
            // In the order they came forward, so one that stays keeps its
            // place when another joins.
            let rank = forward.iter().position(|id| *id == tile.camera().id);
            let cell = match rank {
                Some(rank) => large.get(rank).copied(),
                None => around.next(),
            };
            if let Some(cell) = cell {
                tile.place.aim(cell, rank.is_some(), grow, now);
            }
        }
    }

    /// Draw the picture of `now`.
    fn compose(&mut self, now: Instant) -> &Canvas {
        let forward = self.forward(now);
        let cameras = match &self.snapshot {
            Some(snapshot) => wanted(self.kind, snapshot, &self.activity, &forward),
            None => Vec::new(),
        };
        let grow = !self.tiles.is_empty();
        self.reconcile(&cameras, now);
        if self.tiles.is_empty() {
            let any = self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| included(snapshot).next().is_some());
            self.slate.draw(
                &mut self.canvas,
                &mut self.letters,
                self.kind.label(),
                idle_text(self.kind, any),
                now.saturating_duration_since(self.started),
            );
            return &self.canvas;
        }
        self.arrange(&forward, grow, now);
        self.canvas.clear(Yuv::BACKGROUND);
        // Larger ones over smaller ones while they pass each other.
        let mut order: Vec<(u64, usize)> = self
            .tiles
            .iter()
            .enumerate()
            .map(|(index, tile)| {
                let at = tile.place.at(now);
                (u64::from(at.width) * u64::from(at.height), index)
            })
            .collect();
        order.sort_unstable();
        for (_, index) in order {
            let Some(tile) = self.tiles.get_mut(index) else {
                continue;
            };
            let may_start = self.next_decoder_start.is_none_or(|at| now >= at);
            if tile.poll(inset(tile.place.target(), TILE_GAP), now, may_start) {
                self.next_decoder_start = Some(now + DECODER_START_EVERY);
            }
            let inner = inset(tile.place.at(now), TILE_GAP);
            match tile.picture() {
                Some(picture) => {
                    self.canvas.fill(inner, Yuv::BLACK);
                    let at = letterbox(picture.width(), picture.height(), inner);
                    self.canvas.blit(&picture.image(), at);
                }
                None => {
                    let text = if tile.unavailable() {
                        "Not available"
                    } else {
                        "Connecting"
                    };
                    art::no_picture(&mut self.canvas, &mut self.letters, inner, text);
                }
            }
            self.letters
                .name(&mut self.canvas, &tile.camera().name, inner);
            let framed = (tile.place.framed(now) * 255.0) as u8;
            let line = (self.canvas.height() / 240).max(2);
            self.canvas.frame(
                inner,
                (inner.height / 24).clamp(2, 14),
                Yuv::BACKGROUND,
                (line, art::color(art::ACCENT), framed),
            );
        }
        &self.canvas
    }

    /// Cameras on screen now (tests).
    #[cfg(test)]
    fn shown(&self) -> Vec<String> {
        self.tiles
            .iter()
            .map(|tile| tile.camera().id.clone())
            .collect()
    }
}

/// µs since the Unix epoch now.
fn now_unix_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_micros()).unwrap_or(0))
}

/// A view's encoded frames as RTP, and its description once the first
/// keyframe gives it.
struct Output {
    fanout: Arc<Fanout>,
    choice: Choice,
    packetizer: Packetizer,
    ts_start: u32,
    last_ts: u32,
    described: bool,
    last_report: Option<Instant>,
}

impl Output {
    fn new(fanout: Arc<Fanout>, choice: Choice) -> Self {
        let payload = match choice {
            Choice::Hardware(_) => Payload::H264,
            Choice::HardwareH265(_) => Payload::H265,
            Choice::Vp8 => Payload::Vp8,
        };
        let ts_start = random_u32();
        Self {
            fanout,
            choice,
            packetizer: Packetizer::new(payload, VIDEO_PT, random_u32(), random_u32() as u16),
            ts_start,
            last_ts: ts_start,
            described: false,
            last_report: None,
        }
    }

    /// The description players get: the codec in use, with the H.264 or
    /// H.265 parameter sets of `keyframe`.
    fn description(&self, keyframe: &[u8]) -> StreamDescription {
        let sets = |is_set: fn(u8) -> bool| {
            nal_units(keyframe)
                .into_iter()
                .filter(|nal| nal.first().is_some_and(|first| is_set(*first)))
                .map(<[u8]>::to_vec)
                .collect()
        };
        let codec = match self.choice {
            Choice::Hardware(_) => Codec::H264 {
                parameter_sets: sets(|first| matches!(first & 0x1f, 7 | 8)),
            },
            Choice::HardwareH265(_) => Codec::H265 {
                parameter_sets: sets(|first| matches!((first >> 1) & 0x3f, 32..=34)),
            },
            Choice::Vp8 => Codec::Vp8,
        };
        StreamDescription {
            tracks: vec![Track {
                codec,
                payload_type: VIDEO_PT,
                ssrc: self.packetizer.ssrc(),
            }],
        }
    }

    /// Packetize `frame` and hand it to the players; nothing goes out
    /// before the first keyframe (which describes the stream).
    fn send(&mut self, frame: &Encoded) {
        if !self.described {
            if !frame.keyframe {
                return;
            }
            let description = self.description(&frame.data);
            self.fanout.set_described(description);
            self.described = true;
        }
        let ticks = frame.pts.as_nanos() * 90_000 / 1_000_000_000;
        let ts = self.ts_start.wrapping_add(ticks as u32);
        self.last_ts = ts;
        let packets = self.packetizer.packetize(&frame.data, ts);
        if !packets.is_empty() {
            self.fanout.send(Batch::rtp(0, frame.keyframe, packets));
        }
    }

    /// The RTCP sender report, when due.
    fn report(&mut self, now: Instant) {
        if !self.described
            || self
                .last_report
                .is_some_and(|at| now.saturating_duration_since(at) < REPORT_EVERY)
        {
            return;
        }
        self.last_report = Some(now);
        let report = self
            .packetizer
            .sender_report(ntp_from_unix_us(now_unix_us()), self.last_ts);
        self.fanout.send(Batch::rtcp(0, report));
    }
}

/// What a view's thread works with.
struct ViewThread {
    kind: ViewKind,
    inputs: Arc<dyn ViewInputs>,
    activity: Arc<SharedActivity>,
    counters: Arc<Counters>,
    fanout: Arc<Fanout>,
    encoder: Arc<Mutex<Option<&'static str>>>,
    problem: Arc<Mutex<Option<String>>>,
}

/// How a view's thread ended.
enum Ended {
    /// Nobody watches any more (the fanout already knows).
    Unwanted,
    /// The stream must start again (new settings, another encoder):
    /// players reconnect and describe it again.
    Restart,
    /// It cannot go on.
    Failed(String),
}

impl ViewThread {
    fn run(self) {
        let _running = Counted::new(&self.counters, |c| &c.views);
        let view = self.kind.key();
        tracing::info!(view, "Restreaming composite view started");
        let ended = self.compose_until_done();
        *lock(&self.encoder) = None;
        match ended {
            Ended::Unwanted => {
                tracing::info!(view, "Restreaming composite view stopped (no players)");
            }
            Ended::Restart => {
                tracing::info!(view, "Restreaming composite view restarts");
                self.fanout.finish(None);
            }
            Ended::Failed(error) => {
                tracing::warn!(view, %error, "Restreaming composite view stopped");
                *lock(&self.problem) = Some(error.clone());
                self.fanout.finish(Some(error));
            }
        }
    }

    /// The settings at the start, waiting a little for them.
    fn first_snapshot(&self) -> Option<Snapshot> {
        let deadline = Instant::now() + FIRST_SNAPSHOT_WAIT;
        loop {
            if let Some(snapshot) = self.inputs.snapshot() {
                return Some(snapshot);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn compose_until_done(&self) -> Ended {
        let first = self.first_snapshot();
        let geometry = first.as_ref().map_or_else(Geometry::default, |snapshot| {
            Geometry::of(&snapshot.settings)
        });
        let mut compositor = Compositor::new(
            self.kind,
            Arc::clone(&self.inputs),
            Arc::clone(&self.activity),
            Arc::clone(&self.counters),
            geometry,
        );
        if let Some(first) = first {
            compositor.accept(first, Instant::now());
        }
        let interval = geometry.frame();
        let mut running: Option<(EncoderPipeline, Counted)> = None;
        let mut output: Option<Output> = None;
        let mut proven = false;
        let mut next = Instant::now();
        loop {
            if self.fanout.finish_if_unwanted() {
                return Ended::Unwanted;
            }
            let now = Instant::now();
            if compositor.refresh(now) == Refresh::Restart {
                return Ended::Restart;
            }
            if running.is_none() {
                let format = compositor.format();
                let Some(choice) = encoder::preferred(format) else {
                    return Ended::Failed(encoder::none_left(format));
                };
                match EncoderPipeline::start(choice, geometry.width, geometry.height, geometry.fps)
                {
                    Ok(pipeline) => {
                        tracing::info!(
                            view = self.kind.key(),
                            encoder = choice.label(),
                            "Restreaming composite view encodes"
                        );
                        *lock(&self.encoder) = Some(choice.label());
                        if output.as_ref().is_none_or(|out| out.choice != choice) {
                            output = Some(Output::new(Arc::clone(&self.fanout), choice));
                        }
                        running = Some((pipeline, Counted::new(&self.counters, |c| &c.encoders)));
                        proven = false;
                    }
                    Err(error) => {
                        tracing::info!(
                            encoder = choice.factory(),
                            %error,
                            "Restreaming composite encoder could not start; trying the next"
                        );
                        encoder::failed(choice);
                        continue;
                    }
                }
            }
            let canvas = compositor.compose(now);
            let mut problem = None;
            if let Some((pipeline, _)) = running.as_mut() {
                pipeline.push(canvas.bytes());
                let frames = pipeline.pull();
                if !frames.is_empty() && !proven {
                    encoder::proven(compositor.format(), pipeline.choice());
                    *lock(&self.problem) = None;
                    proven = true;
                }
                if let Some(out) = output.as_mut() {
                    for frame in &frames {
                        out.send(frame);
                    }
                    out.report(now);
                }
                problem = pipeline
                    .problem()
                    .map(|problem| (pipeline.choice(), problem));
            }
            if let Some((choice, problem)) = problem {
                tracing::warn!(
                    view = self.kind.key(),
                    encoder = choice.factory(),
                    %problem,
                    "Restreaming composite encoder failed; trying the next"
                );
                running = None;
                encoder::failed(choice);
                if output.as_ref().is_some_and(|out| out.described) {
                    // Players were told this codec: they describe it again.
                    return Ended::Restart;
                }
            }
            next += interval;
            let after = Instant::now();
            match next.checked_duration_since(after) {
                Some(wait) => std::thread::sleep(wait),
                None if after.saturating_duration_since(next) > interval.saturating_mul(2) => {
                    // Far behind: start counting again rather than rush.
                    next = after;
                }
                None => {}
            }
        }
    }
}

/// One composite view: a [`MediaSource`] the server can stream.
pub struct CompositeView {
    kind: ViewKind,
    inputs: Arc<dyn ViewInputs>,
    activity: Arc<SharedActivity>,
    counters: Arc<Counters>,
    fanout: Arc<Fanout>,
    encoder: Arc<Mutex<Option<&'static str>>>,
    /// Why it could not be made last time, until it can.
    problem: Arc<Mutex<Option<String>>>,
    describe_linger: Duration,
}

impl CompositeView {
    pub fn kind(&self) -> ViewKind {
        self.kind
    }

    /// Whether its thread runs now.
    pub fn running(&self) -> bool {
        self.fanout.running()
    }

    fn spawn(&self) {
        let thread = ViewThread {
            kind: self.kind,
            inputs: Arc::clone(&self.inputs),
            activity: Arc::clone(&self.activity),
            counters: Arc::clone(&self.counters),
            fanout: Arc::clone(&self.fanout),
            encoder: Arc::clone(&self.encoder),
            problem: Arc::clone(&self.problem),
        };
        let spawned = std::thread::Builder::new()
            .name(format!("restream-{}", self.kind.key()))
            .spawn(move || thread.run());
        if let Err(error) = spawned {
            self.fanout
                .finish(Some(format!("could not start the view: {error}")));
        }
    }
}

impl MediaSource for CompositeView {
    fn describe(&self) -> BoxFuture<'_, Result<Arc<StreamDescription>, String>> {
        Box::pin(async move {
            self.fanout.hold(self.describe_linger);
            if self.fanout.start() {
                self.spawn();
            }
            self.fanout.wait_described(DESCRIBE_TIMEOUT).await
        })
    }

    fn fanout(&self) -> &Arc<Fanout> {
        &self.fanout
    }

    fn encoder(&self) -> Option<String> {
        let label: Option<&'static str> = *lock(&self.encoder);
        label.map(str::to_owned)
    }

    fn problem(&self) -> Option<String> {
        lock(&self.problem).clone()
    }
}

/// The three composite views, made once; a view that is not watched holds
/// nothing but its settings' reader.
pub struct CompositeViews {
    views: Vec<Arc<CompositeView>>,
    counters: Arc<Counters>,
}

impl CompositeViews {
    /// The views of the application's cameras, settings and shared
    /// connections, shown by `activity`.
    pub fn for_app(
        state: Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
        activity: Arc<SharedActivity>,
    ) -> Self {
        Self::new(Arc::new(tiles::AppInputs::new(state)), activity)
    }

    pub(crate) fn new(inputs: Arc<dyn ViewInputs>, activity: Arc<SharedActivity>) -> Self {
        Self::with_lingers(inputs, activity, DESCRIBE_LINGER, LINGER)
    }

    /// With other holds after a `DESCRIBE` and after the last player
    /// (tests).
    pub(crate) fn with_lingers(
        inputs: Arc<dyn ViewInputs>,
        activity: Arc<SharedActivity>,
        describe_linger: Duration,
        linger: Duration,
    ) -> Self {
        let counters = Arc::new(Counters::default());
        let views = ViewKind::ALL
            .into_iter()
            .map(|kind| {
                Arc::new(CompositeView {
                    kind,
                    inputs: Arc::clone(&inputs),
                    activity: Arc::clone(&activity),
                    counters: Arc::clone(&counters),
                    fanout: Fanout::with_linger(linger),
                    encoder: Arc::new(Mutex::new(None)),
                    problem: Arc::new(Mutex::new(None)),
                    describe_linger,
                })
            })
            .collect();
        Self { views, counters }
    }

    pub fn view(&self, kind: ViewKind) -> Option<Arc<CompositeView>> {
        self.views.iter().find(|view| view.kind == kind).cloned()
    }

    /// What every view is doing.
    pub fn counters(&self) -> &Arc<Counters> {
        &self.counters
    }

    /// Forget why views could not be made: the settings changed.
    pub fn clear_problems(&self) {
        for view in &self.views {
            *lock(&view.problem) = None;
        }
    }

    /// Views running now.
    pub fn running(&self) -> usize {
        self.views.iter().filter(|view| view.running()).count()
    }

    /// Players of every view now.
    pub fn clients(&self) -> usize {
        self.views.iter().map(|view| view.clients()).sum()
    }
}

impl Directory for CompositeViews {
    fn find<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Option<Found>> {
        Box::pin(async move {
            let Some(Target::View(kind)) = resolve(path, &[]) else {
                // Cameras are served elsewhere.
                return None;
            };
            let source: Arc<dyn MediaSource> = self.view(kind)?;
            Some(Found {
                key: kind.path(),
                name: kind.label().to_owned(),
                kind: "view",
                source,
            })
        })
    }
}
