//! The combined streams: one RTSP stream showing several cameras in a grid,
//! as many as the user added ([`super::streams`]), each of one kind:
//!
//! - Stitched View: every included camera, all the time.
//! - Motion View: cameras with motion now or within the inactivity window; a
//!   quiet branded screen when there are none ([`art::Slate`]).
//! - Smart View: every included camera, those with motion,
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
//!    there are none, and its main stream while it is shown large if the
//!    stream is set to ([`tiles`]),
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
pub mod web;

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, Ordering};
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
use super::streams::CombinedStream;
use super::urls::{resolve, Target, ViewKind};
use super::wall::WallScreens;
use art::{Lettering, Slate};
use canvas::{Canvas, Yuv};
use director::Director;
use encoder::{Choice, Encoded, EncoderPipeline};
use tiles::{Counted, Counters, Snapshot, Tile, Use, UsesSlot, ViewInputs};
use web::WebScreens;

const VIDEO_PT: u8 = 96;
/// How often a running view reads the cameras and settings again.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(1);
/// How long a starting view waits for its first look at the settings.
const FIRST_SNAPSHOT_WAIT: Duration = Duration::from_millis(500);
/// How often a drawing says what it takes its pictures from.
const TELL_EVERY: Duration = Duration::from_millis(250);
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

/// A stream's cameras and picture as saved now; a change reaches the running
/// view with its next look.
type Settings = Arc<Mutex<CompositeConfig>>;

/// The cameras and settings now, if they can be read at once.
fn look(inputs: &dyn ViewInputs, settings: &Settings) -> Option<Snapshot> {
    Some(Snapshot {
        cameras: inputs.cameras()?,
        settings: lock(settings).clone(),
    })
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
    activity.active(
        kind,
        Duration::from_secs(u64::from(snapshot.settings.inactivity_secs)),
        included(snapshot).map(|camera| camera.id.as_str()),
    )
}

/// The cameras the Smart View shows large at `now`; none in another view.
pub(crate) fn bring_forward(
    director: &mut Director,
    kind: ViewKind,
    snapshot: &Snapshot,
    activity: &SharedActivity,
    now: Instant,
) -> Vec<String> {
    if kind != ViewKind::Smart {
        return Vec::new();
    }
    let present: Vec<&str> = included(snapshot).map(|c| c.id.as_str()).collect();
    director.update(&active(kind, snapshot, activity), &present, now)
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
    /// The stream's name, for its quiet screen.
    name: String,
    inputs: Arc<dyn ViewInputs>,
    settings: Settings,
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
    /// The next picture is the first of another size: tiles do not glide.
    resized: bool,
    /// What it takes its pictures from, for Diagnostics, and when last told.
    uses: UsesSlot,
    told: Option<Instant>,
}

impl Compositor {
    fn new(
        (kind, name): (ViewKind, String),
        inputs: Arc<dyn ViewInputs>,
        settings: Settings,
        activity: Arc<SharedActivity>,
        counters: Arc<Counters>,
        geometry: Geometry,
    ) -> Self {
        Self {
            kind,
            name,
            inputs,
            settings,
            activity,
            uses: UsesSlot::new(&counters),
            told: None,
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
            resized: false,
        }
    }

    /// The same drawing going on for others, by `settings` of theirs and in
    /// `geometry`: its cameras' decoders and pictures stay, so nobody sees
    /// the change.
    fn carry(mut self, settings: Settings, geometry: Geometry) -> Self {
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.settings = lock(&settings).clone();
        }
        self.settings = settings;
        self.snapshot_at = None;
        if geometry != self.geometry {
            if (geometry.width, geometry.height) != (self.geometry.width, self.geometry.height) {
                self.canvas = Canvas::new(geometry.width, geometry.height);
            }
            self.geometry = geometry;
            self.resized = true;
            for tile in &mut self.tiles {
                tile.resize(geometry.fps);
            }
        }
        self
    }

    fn accept(&mut self, snapshot: Snapshot, now: Instant) {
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
        let Some(snapshot) = look(self.inputs.as_ref(), &self.settings) else {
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
        bring_forward(&mut self.director, self.kind, snapshot, &self.activity, now)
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

    /// Say what the tiles take their pictures from, now and then.
    fn tell_uses(&mut self, now: Instant) {
        if self
            .told
            .is_some_and(|at| now.saturating_duration_since(at) < TELL_EVERY)
        {
            return;
        }
        self.told = Some(now);
        let uses = self.tiles.iter().flat_map(|tile| {
            tile.pictures(now).map(|pictures| Use {
                name: self.name.clone(),
                kind: self.kind.key(),
                camera_id: tile.camera().id.clone(),
                pictures,
            })
        });
        self.uses.set(uses.collect());
    }

    /// Draw the picture of `now`.
    fn compose(&mut self, now: Instant) -> &Canvas {
        let forward = self.forward(now);
        let cameras = match &self.snapshot {
            Some(snapshot) => wanted(self.kind, snapshot, &self.activity, &forward),
            None => Vec::new(),
        };
        let (enlarged, show_names) = self
            .snapshot
            .as_ref()
            .map_or((Default::default(), true), |snapshot| {
                (snapshot.settings.enlarged, snapshot.settings.show_names)
            });
        let grow = !self.tiles.is_empty() && !std::mem::take(&mut self.resized);
        self.reconcile(&cameras, now);
        self.tell_uses(now);
        if self.tiles.is_empty() {
            let any = self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| included(snapshot).next().is_some());
            self.slate.draw(
                &mut self.canvas,
                &mut self.letters,
                &self.name,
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
            let large = tile.place.is_forward().then_some(enlarged);
            let cell = inset(tile.place.target(), TILE_GAP);
            if tile.poll(cell, large, now, may_start) {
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
            if show_names {
                self.letters
                    .name(&mut self.canvas, &tile.camera().name, inner);
            }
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
    /// The stream's id.
    id: String,
    wall: Arc<WallScreens>,
    web: Arc<WebScreens>,
    kind: ViewKind,
    name: String,
    inputs: Arc<dyn ViewInputs>,
    settings: Settings,
    retired: Arc<AtomicBool>,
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
    /// The stream was removed or replaced: its players' sessions end.
    Retired,
    /// It cannot go on.
    Failed(String),
}

impl ViewThread {
    fn run(self) {
        let _running = Counted::new(&self.counters, |c| &c.views);
        let view = self.name.as_str();
        tracing::info!(view, "Restreaming composite view started");
        let feed = self.wall.feed(&self.id);
        let ended = self.compose_until_done();
        drop(feed);
        *lock(&self.encoder) = None;
        match ended {
            Ended::Unwanted => {
                tracing::info!(view, "Restreaming composite view stopped (no players)");
            }
            Ended::Restart => {
                tracing::info!(view, "Restreaming composite view restarts");
                self.fanout.finish(None);
            }
            Ended::Retired => {
                tracing::info!(view, "Restreaming composite view removed or changed");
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
            if let Some(snapshot) = look(self.inputs.as_ref(), &self.settings) {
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
        // Drawn already for a browser or the video wall: that one goes on.
        let of = (self.kind, self.name.as_str());
        let mut compositor = match self.web.take_over(&self.id, of) {
            Some(drawing) => drawing.carry(Arc::clone(&self.settings), geometry),
            None => Compositor::new(
                (self.kind, self.name.clone()),
                Arc::clone(&self.inputs),
                Arc::clone(&self.settings),
                Arc::clone(&self.activity),
                Arc::clone(&self.counters),
                geometry,
            ),
        };
        if let Some(first) = first {
            compositor.accept(first, Instant::now());
        }
        let ended = self.compose(&mut compositor, geometry);
        self.web.hand_back(&self.id, compositor);
        ended
    }

    fn compose(&self, compositor: &mut Compositor, geometry: Geometry) -> Ended {
        let interval = geometry.frame();
        let mut running: Option<(EncoderPipeline, Counted)> = None;
        let mut output: Option<Output> = None;
        let mut proven = false;
        let mut next = Instant::now();
        loop {
            if self.retired.load(Ordering::Acquire) {
                return Ended::Retired;
            }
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
                            view = %self.name,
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
            self.wall.show(&self.id, canvas);
            self.web.show(&self.id, canvas);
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
                    view = %self.name,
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

/// What a combined stream is doing, for the status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewState {
    /// Not checked yet ([`CompositeView::load`]).
    Loading,
    /// Nobody watches it: it starts when a player asks.
    Ready,
    /// A player asked; no picture is out yet.
    Starting,
    Running,
    /// It could not be made; tried again when a player asks.
    Failed,
}

/// One combined stream: a [`MediaSource`] the server can stream.
pub struct CompositeView {
    stream: CombinedStream,
    settings: Settings,
    inputs: Arc<dyn ViewInputs>,
    wall: Arc<WallScreens>,
    web: Arc<WebScreens>,
    activity: Arc<SharedActivity>,
    counters: Arc<Counters>,
    fanout: Arc<Fanout>,
    encoder: Arc<Mutex<Option<&'static str>>>,
    /// Why it could not be made last time, until it can.
    problem: Arc<Mutex<Option<String>>>,
    loaded: AtomicBool,
    retired: Arc<AtomicBool>,
    describe_linger: Duration,
}

impl CompositeView {
    /// The stream's id.
    pub fn id(&self) -> &str {
        &self.stream.id
    }

    /// Whether its thread runs now.
    pub fn running(&self) -> bool {
        self.fanout.running()
    }

    /// Check that this computer can make it, before a player asks. May look
    /// for the graphics hardware's encoders: call it off the async threads.
    pub fn load(&self) {
        let format = lock(&self.settings).codec;
        *lock(&self.problem) = (gstreamer::init().is_err() || encoder::preferred(format).is_none())
            .then(|| encoder::none_left(format));
        self.loaded.store(true, Ordering::Release);
    }

    pub fn state(&self) -> ViewState {
        if self.running() && self.fanout.description().is_some() {
            ViewState::Running
        } else if lock(&self.problem).is_some() {
            ViewState::Failed
        } else if self.running() {
            ViewState::Starting
        } else if !self.loaded.load(Ordering::Acquire) {
            ViewState::Loading
        } else {
            ViewState::Ready
        }
    }

    /// Whether `stream` is this one with at most other cameras or picture
    /// settings, which a running view takes up by itself, or another place
    /// on the video wall, which is nothing to its players.
    fn serves(&self, stream: &CombinedStream) -> bool {
        CombinedStream {
            view: self.stream.view.clone(),
            wall: self.stream.wall,
            ..stream.clone()
        } == self.stream
    }

    /// Its players' sessions end; whoever still holds it gets nothing new.
    fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }

    fn spawn(&self) {
        let thread = ViewThread {
            id: self.stream.id.clone(),
            wall: Arc::clone(&self.wall),
            web: Arc::clone(&self.web),
            kind: self.stream.kind,
            name: self.stream.name.clone(),
            inputs: Arc::clone(&self.inputs),
            settings: Arc::clone(&self.settings),
            retired: Arc::clone(&self.retired),
            activity: Arc::clone(&self.activity),
            counters: Arc::clone(&self.counters),
            fanout: Arc::clone(&self.fanout),
            encoder: Arc::clone(&self.encoder),
            problem: Arc::clone(&self.problem),
        };
        let spawned = std::thread::Builder::new()
            .name(format!("restream-{}", self.stream.kind.key()))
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
            if self.retired.load(Ordering::Acquire) {
                return Err("the stream was removed or changed".into());
            }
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

/// The combined streams served now ([`CompositeViews::sync`]); one that is
/// not watched holds nothing but its settings.
pub struct CompositeViews {
    views: Mutex<Vec<Arc<CompositeView>>>,
    inputs: Arc<dyn ViewInputs>,
    /// Desktops showing these pictures too.
    wall: Arc<WallScreens>,
    /// Browsers watching these pictures too.
    web: Arc<WebScreens>,
    activity: Arc<SharedActivity>,
    counters: Arc<Counters>,
    describe_linger: Duration,
    linger: Duration,
}

impl CompositeViews {
    /// The streams of the application's cameras and shared connections,
    /// shown by `activity`.
    pub fn for_app(
        state: Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
        activity: Arc<SharedActivity>,
        wall: Arc<WallScreens>,
        web: Arc<WebScreens>,
    ) -> Self {
        Self {
            wall,
            web,
            ..Self::new(Arc::new(tiles::AppInputs::new(state)), activity)
        }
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
        Self {
            views: Mutex::default(),
            inputs,
            wall: Arc::default(),
            web: Arc::default(),
            activity,
            counters: Arc::new(Counters::default()),
            describe_linger,
            linger,
        }
    }

    /// Serve `streams` from now on, and give back those to
    /// [`CompositeView::load`]. One that is as before carries on with its
    /// players; other cameras or picture settings reach it as it runs; one
    /// with a new name, kind, address or login starts anew, and the players
    /// of what is gone are let go.
    pub fn sync(&self, streams: &[CombinedStream]) -> Vec<Arc<CompositeView>> {
        let mut views = lock(&self.views);
        let mut old = std::mem::take(&mut *views);
        let mut to_load = Vec::new();
        for stream in streams {
            let kept = old
                .iter()
                .position(|view| view.serves(stream))
                .map(|at| old.swap_remove(at));
            let view = match kept {
                Some(view) => {
                    let mut settings = lock(&view.settings);
                    let other_format = settings.codec != stream.view.codec;
                    *settings = stream.view.clone();
                    drop(settings);
                    if other_format || view.problem().is_some() {
                        *lock(&view.problem) = None;
                        view.loaded.store(false, Ordering::Release);
                        to_load.push(Arc::clone(&view));
                    }
                    view
                }
                None => {
                    let view = Arc::new(CompositeView {
                        settings: Arc::new(Mutex::new(stream.view.clone())),
                        stream: stream.clone(),
                        inputs: Arc::clone(&self.inputs),
                        wall: Arc::clone(&self.wall),
                        web: Arc::clone(&self.web),
                        activity: Arc::clone(&self.activity),
                        counters: Arc::clone(&self.counters),
                        fanout: Fanout::with_linger(self.linger),
                        encoder: Arc::new(Mutex::new(None)),
                        problem: Arc::new(Mutex::new(None)),
                        loaded: AtomicBool::new(false),
                        retired: Arc::new(AtomicBool::new(false)),
                        describe_linger: self.describe_linger,
                    });
                    to_load.push(Arc::clone(&view));
                    view
                }
            };
            views.push(view);
        }
        for gone in old {
            gone.retire();
        }
        to_load
    }

    /// The stream with `id`.
    pub fn view(&self, id: &str) -> Option<Arc<CompositeView>> {
        lock(&self.views)
            .iter()
            .find(|view| view.id() == id)
            .cloned()
    }

    /// What every view is doing.
    pub fn counters(&self) -> &Arc<Counters> {
        &self.counters
    }

    /// Views running now.
    pub fn running(&self) -> usize {
        lock(&self.views)
            .iter()
            .filter(|view| view.running())
            .count()
    }

    /// Players of every view now.
    pub fn clients(&self) -> usize {
        lock(&self.views).iter().map(|view| view.clients()).sum()
    }
}

impl Directory for CompositeViews {
    fn find<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Option<Found>> {
        Box::pin(async move {
            let Some(Target::View(name)) = resolve(path, &[]) else {
                // Cameras are served elsewhere.
                return None;
            };
            let view = lock(&self.views)
                .iter()
                .find(|view| view.stream.path == name)
                .cloned()?;
            Some(Found {
                key: view.stream.address(),
                name: view.stream.name.clone(),
                kind: "view",
                access: view.stream.login(),
                source: view,
            })
        })
    }
}
