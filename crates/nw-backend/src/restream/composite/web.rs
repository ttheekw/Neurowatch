//! The combined streams as the web portal shows them, and as a tile of the
//! desktop's video wall plays one.
//!
//! A browser's session ([`WebScreens::watch`]) gets the picture encoded as
//! H.264 by the graphics card, or as pictures its publication encodes on the
//! processor (VP8, in libwebrtc): never what the RTSP players get, which may
//! be H.265 and has its own keyframes.
//!
//! - One thread per stream watched, however many watch: it stops with the
//!   last viewer, and there is none before the first. A tile that is played
//!   ([`WebScreens::play`]) is a viewer too, whose picture is not encoded.
//! - A stream an RTSP player watches is drawn already ([`super::ViewThread`]
//!   hands its picture to [`WebScreens::show`]): it is used, not drawn twice.
//!   Otherwise the thread draws it itself. Restreaming may be switched off:
//!   nothing here listens on the network.
//! - When a player comes the drawing itself goes over to its view
//!   ([`WebScreens::take_over`]), and back when the last one leaves
//!   ([`WebScreens::hand_back`]): its cameras are not decoded anew.
//! - What is drawn here is also handed to the video wall. While a desktop
//!   shows the tile it is drawn in full, and made smaller for the web.
//! - On the processor the picture follows `restream.web_picture`
//!   ([`WebPicture`]): smaller and fewer a second unless set otherwise.
//! - What a publication gets is of one kind to its end. A graphics card
//!   that fails after the first picture ends the sessions; browsers open new
//!   ones, which start with what works then.
//!
//! Isolation is the composite views': nothing the recorder does waits here.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nw_core::encoded::{EncodedAccessUnit, VideoCodec};
use tokio::sync::RwLock;

use super::canvas::Canvas;
use super::encoder::{self, Choice, EncoderPipeline};
use super::tiles::{AppInputs, Counted, Counters, ViewInputs};
use super::{lock, now_unix_us, Compositor, Geometry, Refresh, Settings, ViewKind};
use crate::app_state::AppState;
use crate::restream::activity::SharedActivity;
use crate::restream::config::{CompositeConfig, VideoFormat, WebPicture};
use crate::restream::layout::{even, Rect};
use crate::restream::streams::{self, CombinedStream};
use crate::restream::wall::{ring_key, WallScreens};
use crate::streams::transcode::{Encoder, Picture, TranscodeSink, CPU};

/// The reduced picture's largest size, and most pictures a second.
pub const REDUCED: Geometry = Geometry {
    width: 960,
    height: 540,
    fps: 10,
};
/// Most the media grant of a combined stream carries.
const MAX_KBPS: u32 = 4000;
/// Streams drawn for the web at once.
const MAX_SCREENS: usize = 16;
/// How often a stream's settings are read again.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How long the settings may be out of reach before a session gives up.
const LOOK_WITHIN: Duration = Duration::from_secs(10);
/// An RTSP view's picture is used for at least this long.
const GIVEN_FRESH: Duration = Duration::from_secs(1);
/// How much longer the last picture serves when a view takes the drawing
/// over: its encoder starts first.
const TAKEN_OVER: Duration = Duration::from_secs(4);

/// A combined stream as saved now.
#[derive(Debug, Clone)]
pub(crate) enum Saved {
    /// It was removed, or its settings cannot be read.
    Gone,
    Stream(Box<CombinedStream>, WebPicture),
}

/// Where the streams and their cameras come from.
pub(crate) trait WebStreams: Send + Sync {
    /// `None`: they cannot be read now; asked again soon.
    fn saved(&self, id: &str) -> Option<Saved>;
    fn inputs(&self) -> Arc<dyn ViewInputs>;
    /// The graphics card encoder to use now, if one works.
    fn hardware(&self) -> Option<Encoder> {
        hardware()
    }
}

/// The application's streams and cameras.
pub struct AppStreams {
    state: Arc<RwLock<AppState>>,
    inputs: Arc<AppInputs>,
}

impl AppStreams {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self {
            inputs: Arc::new(AppInputs::new(Arc::clone(&state))),
            state,
        }
    }
}

impl WebStreams for AppStreams {
    fn saved(&self, id: &str) -> Option<Saved> {
        let state = self.state.try_read().ok()?;
        let restream = &state.config.restream;
        let stream = streams::read(&restream.streams)
            .into_iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.stream.ok());
        Some(match stream {
            Some(stream) => Saved::Stream(Box::new(stream), restream.web_picture),
            None => Saved::Gone,
        })
    }

    fn inputs(&self) -> Arc<dyn ViewInputs> {
        Arc::clone(&self.inputs) as Arc<dyn ViewInputs>
    }
}

fn hardware() -> Option<Encoder> {
    match encoder::preferred(VideoFormat::H264)? {
        Choice::Hardware(encoder) => Some(encoder),
        _ => None,
    }
}

/// What would encode a combined stream for the web now: the graphics card's
/// encoder, or [`CPU`]. May look for encoders: call it off the async threads.
pub fn encoder_label() -> &'static str {
    hardware().map_or(CPU, |encoder| encoder.label)
}

/// `view` as the web shows it; `reduced` for the smaller picture.
fn shaped(view: &CompositeConfig, reduced: bool) -> CompositeConfig {
    let full = Geometry::of(view);
    let mut shaped = CompositeConfig {
        width: full.width,
        height: full.height,
        fps: full.fps,
        // The RTSP players' choice; the web's is its own.
        codec: VideoFormat::default(),
        ..view.clone()
    };
    if reduced {
        let scale = (f64::from(REDUCED.width) / f64::from(full.width))
            .min(f64::from(REDUCED.height) / f64::from(full.height))
            .min(1.0);
        let scaled = |side: u32| even((f64::from(side) * scale).round() as u32).max(16);
        shaped.width = scaled(full.width);
        shaped.height = scaled(full.height);
        shaped.fps = full.fps.min(REDUCED.fps);
    }
    shaped
}

struct Screen {
    /// The thread drawing it; another one has another number.
    run: u64,
    viewers: Vec<(u64, Arc<dyn TranscodeSink>)>,
    /// Its tile on the video wall is played.
    tile: bool,
    /// The picture an RTSP view drew last, and when.
    given: Option<(Instant, Arc<Canvas>)>,
    /// What is drawn here. Locked before `Inner`, never after it.
    drawing: Drawing,
    encoder: Option<&'static str>,
}

type Drawing = Arc<Mutex<Option<Compositor>>>;

#[derive(Default)]
struct Inner {
    screens: HashMap<String, Screen>,
    /// Numbers for runs and viewers.
    last: u64,
}

impl Inner {
    fn number(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// The screen of `id`, if `run` still draws it.
    fn screen(&mut self, id: &str, run: u64) -> Option<&mut Screen> {
        self.screens.get_mut(id).filter(|screen| screen.run == run)
    }

    fn remove(&mut self, id: &str) -> Option<Screen> {
        self.screens.remove(id)
    }
}

/// The combined streams browsers watch now.
#[derive(Default)]
pub struct WebScreens {
    inner: Mutex<Inner>,
    pub(in crate::restream) activity: Arc<SharedActivity>,
    counters: Arc<Counters>,
    wall: Arc<WallScreens>,
}

/// A browser's session on a stream; dropped, the stream is not sent to it
/// any more.
pub struct WebViewer {
    screens: Arc<WebScreens>,
    id: String,
    viewer: u64,
}

impl Drop for WebViewer {
    fn drop(&mut self) {
        let mut inner = lock(&self.screens.inner);
        if let Some(screen) = inner.screens.get_mut(&self.id) {
            screen.viewers.retain(|(viewer, _)| *viewer != self.viewer);
            if screen.viewers.is_empty() && !screen.tile {
                // Its thread finds itself gone with its next picture.
                inner.remove(&self.id);
            }
        }
    }
}

impl WebScreens {
    pub fn new(activity: Arc<SharedActivity>, wall: Arc<WallScreens>) -> Self {
        Self {
            activity,
            wall,
            ..Self::default()
        }
    }

    /// Send the stream `id` to `out`. Returns at once; a stream that cannot
    /// be shown fails `out` a little later.
    pub(crate) fn watch(
        self: &Arc<Self>,
        id: &str,
        streams: Arc<dyn WebStreams>,
        out: Arc<dyn TranscodeSink>,
    ) -> Result<WebViewer, String> {
        if ring_key(id).is_none() {
            return Err("no such stream".to_owned());
        }
        let mut inner = lock(&self.inner);
        let viewer = inner.number();
        let watched = |screen: &&Screen| !screen.viewers.is_empty();
        if inner.screens.values().filter(watched).count() >= MAX_SCREENS
            && !inner.screens.get(id).as_ref().is_some_and(watched)
        {
            return Err("too many combined streams are watched on the web".to_owned());
        }
        self.screen(&mut inner, id, streams)?
            .viewers
            .push((viewer, out));
        drop(inner);
        Ok(WebViewer {
            screens: Arc::clone(self),
            id: id.to_owned(),
            viewer,
        })
    }

    /// The screen of `id`; its thread starts when there is none.
    fn screen<'a>(
        self: &Arc<Self>,
        inner: &'a mut Inner,
        id: &str,
        streams: Arc<dyn WebStreams>,
    ) -> Result<&'a mut Screen, String> {
        if !inner.screens.contains_key(id) {
            let run = inner.number();
            let drawing = Drawing::default();
            let thread = WebThread {
                id: id.to_owned(),
                run,
                screens: Arc::clone(self),
                streams,
                drawing: Arc::clone(&drawing),
            };
            // It waits for the lock held here before it looks for itself.
            std::thread::Builder::new()
                .name("smart-web".into())
                .spawn(move || thread.run())
                .map_err(|error| format!("could not start the stream: {error}"))?;
            let screen = Screen {
                run,
                viewers: Vec::new(),
                tile: false,
                given: None,
                drawing,
                encoder: None,
            };
            inner.screens.insert(id.to_owned(), screen);
        }
        let screen = inner.screens.get_mut(id);
        screen.ok_or_else(|| "could not start the stream".to_owned())
    }

    /// Play the tile of `id` on the video wall, for as long as a desktop
    /// shows it (its lease, taken before).
    pub(crate) fn play(self: &Arc<Self>, id: &str, streams: Arc<dyn WebStreams>) {
        let mut inner = lock(&self.inner);
        let played = |screen: &&Screen| screen.tile;
        if inner.screens.get(id).as_ref().is_some_and(played)
            || inner.screens.values().filter(played).count() >= MAX_SCREENS
        {
            return;
        }
        match self.screen(&mut inner, id, streams) {
            Ok(screen) => screen.tile = true,
            Err(error) => {
                tracing::warn!(stream = %id, %error, "SMARTV cannot play on the video wall");
            }
        }
    }

    /// Its tile is not played any more; whoever else watches goes on.
    pub(crate) fn stop_tile(&self, id: &str) {
        let mut inner = lock(&self.inner);
        if let Some(screen) = inner.screens.get_mut(id) {
            screen.tile = false;
            if screen.viewers.is_empty() {
                inner.remove(id);
            }
        }
    }

    /// Whether `id` is watched here, and whether its tile is played.
    pub(crate) fn shows(&self, id: &str) -> (bool, bool) {
        let inner = lock(&self.inner);
        let screen = inner.screens.get(id);
        (screen.is_some(), screen.is_some_and(|screen| screen.tile))
    }

    /// What is drawn here of `id` (a stream of this kind and name), for the
    /// view that makes it for players from now on.
    pub(super) fn take_over(&self, id: &str, of: (ViewKind, &str)) -> Option<Compositor> {
        let (run, drawing) = {
            let inner = lock(&self.inner);
            let screen = inner.screens.get(id)?;
            (screen.run, Arc::clone(&screen.drawing))
        };
        let mut drawing = lock(&drawing);
        let taken = drawing.take_if(|drawing| (drawing.kind, drawing.name.as_str()) == of)?;
        if let Some(screen) = lock(&self.inner).screen(id, run) {
            // Shown here until the view gives its first one.
            let last = Arc::new(taken.canvas.clone());
            screen.given = Some((Instant::now() + TAKEN_OVER, last));
        }
        Some(taken)
    }

    /// The view of `id` has no players any more: whoever watches here goes
    /// on with its `drawing`.
    pub(super) fn hand_back(&self, id: &str, drawing: Compositor) {
        let (run, slot) = {
            let inner = lock(&self.inner);
            let Some(screen) = inner.screens.get(id) else {
                return;
            };
            (screen.run, Arc::clone(&screen.drawing))
        };
        let mut slot = lock(&slot);
        *slot = Some(drawing);
        if let Some(screen) = lock(&self.inner).screen(id, run) {
            screen.given = None;
        }
    }

    /// `canvas` is the picture of `id` now, drawn for RTSP players: browsers
    /// watching it get the same one. Costs nothing when there are none.
    pub(crate) fn show(&self, id: &str, canvas: &Canvas) {
        if !lock(&self.inner).screens.contains_key(id) {
            return;
        }
        let picture = Arc::new(canvas.clone());
        if let Some(screen) = lock(&self.inner).screens.get_mut(id) {
            screen.given = Some((Instant::now(), picture));
        }
    }

    /// What encodes `id` for browsers now, if any watch it.
    pub fn encoder(&self, id: &str) -> Option<&'static str> {
        lock(&self.inner).screens.get(id)?.encoder
    }

    /// Nothing is watched any more (the recorder stops).
    pub fn stop(&self) {
        let mut inner = lock(&self.inner);
        let ids: Vec<String> = inner.screens.keys().cloned().collect();
        for id in ids {
            inner.remove(&id);
        }
    }

    /// What is drawn and decoded for the web.
    pub(crate) fn counters(&self) -> &Arc<Counters> {
        &self.counters
    }
}

/// A graphics card encoder at work.
struct Hardware {
    pipeline: EncoderPipeline,
    of: (u32, u32, u32),
    /// When each picture inside was drawn (µs since the Unix epoch).
    inside: VecDeque<i64>,
    strict: bool,
    _running: Counted,
}

/// Pictures an encoder may hold before the oldest time is given up.
const MAX_INSIDE: usize = 16;

/// Draws one stream for its viewers.
struct WebThread {
    id: String,
    run: u64,
    screens: Arc<WebScreens>,
    streams: Arc<dyn WebStreams>,
    drawing: Drawing,
}

/// What the browsers of one thread get.
struct ForWeb {
    /// The graphics card's encoder; without one, pictures.
    card: Option<Encoder>,
    hardware: Option<Hardware>,
    strict: bool,
    /// Something went out: what they get stays of its kind.
    sent: bool,
    last_us: i64,
    /// When the next picture is due.
    next: Instant,
    scaled: Canvas,
}

/// Who watches now.
struct Wanted {
    viewers: Vec<Arc<dyn TranscodeSink>>,
    /// A desktop shows its tile, played or not: it is drawn in full.
    on_wall: bool,
}

impl ForWeb {
    fn new(card: Option<Encoder>, now: Instant) -> Self {
        Self {
            card,
            hardware: None,
            strict: true,
            sent: false,
            last_us: i64::MIN,
            next: now,
            scaled: Canvas::new(2, 2),
        }
    }

    /// Whether a picture of `geometry` is to go out at `now`: it may be drawn
    /// more often than browsers get it.
    fn due(&mut self, geometry: Geometry, now: Instant) -> bool {
        let every = geometry.frame();
        if now + every / 4 < self.next {
            return false;
        }
        self.next = (self.next + every).max(now);
        true
    }
}

impl WebThread {
    fn run(self) {
        let running = Counted::new(&self.screens.counters, |c| &c.views);
        let feed = self.screens.wall.feed(&self.id);
        tracing::info!(stream = %self.id, "Combined stream watched on the web or the video wall");
        let ended = self.serve();
        *lock(&self.drawing) = None;
        drop(feed);
        drop(running);
        match ended {
            Ok(()) => {
                tracing::info!(stream = %self.id, "Combined stream no longer watched there");
            }
            Err(error) => {
                tracing::warn!(stream = %self.id, %error, "Combined stream on the web stopped");
                let gone = {
                    let mut inner = lock(&self.screens.inner);
                    inner
                        .screen(&self.id, self.run)
                        .is_some()
                        .then(|| inner.remove(&self.id))
                        .flatten()
                };
                for (_, viewer) in gone.into_iter().flat_map(|screen| screen.viewers) {
                    viewer.fail();
                }
            }
        }
    }

    /// Who watches now; `None` once nobody does.
    fn wanted(&self) -> Option<Wanted> {
        let mut inner = lock(&self.screens.inner);
        // Asked with the lock held: a desktop takes its lease before it says
        // Play, which would find a screen here that is about to end.
        let on_wall = self.screens.wall.asked(&self.id);
        let screen = inner.screen(&self.id, self.run)?;
        screen.tile &= on_wall;
        if screen.viewers.is_empty() && !screen.tile {
            inner.remove(&self.id);
            return None;
        }
        Some(Wanted {
            viewers: screen
                .viewers
                .iter()
                .map(|(_, out)| Arc::clone(out))
                .collect(),
            on_wall,
        })
    }

    /// A picture drawn for RTSP players at most `fresh` ago. Asked for with
    /// the drawing locked: who draws may just have changed.
    fn given(&self, fresh: Duration) -> Option<Arc<Canvas>> {
        let mut inner = lock(&self.screens.inner);
        let screen = inner.screen(&self.id, self.run)?;
        screen.given.take_if(|(at, _)| at.elapsed() > fresh);
        screen.given.as_ref().map(|(_, canvas)| Arc::clone(canvas))
    }

    fn encodes(&self, label: Option<&'static str>) {
        if let Some(screen) = lock(&self.screens.inner).screen(&self.id, self.run) {
            screen.encoder = label;
        }
    }

    /// The browsers cannot be served: they are let go, and it goes on for a
    /// tile that is played. An error when there is none.
    fn without_web(&self, error: String) -> Result<(), String> {
        let gone = {
            let mut inner = lock(&self.screens.inner);
            let Some(screen) = inner.screen(&self.id, self.run) else {
                return Ok(());
            };
            if !screen.tile {
                return Err(error);
            }
            screen.encoder = None;
            std::mem::take(&mut screen.viewers)
        };
        tracing::warn!(stream = %self.id, %error, "Combined stream on the web stopped");
        for (_, viewer) in gone {
            viewer.fail();
        }
        Ok(())
    }

    fn serve(&self) -> Result<(), String> {
        gstreamer::init().map_err(|error| error.to_string())?;
        let settings: Settings = Arc::default();
        let mut saved: Option<(Box<CombinedStream>, WebPicture)> = None;
        let mut looked: Option<Instant> = None;
        let mut read_at = Instant::now();
        let mut web: Option<ForWeb> = None;
        let mut next = Instant::now();
        loop {
            let now = Instant::now();
            if looked.is_none_or(|at| now.saturating_duration_since(at) >= LOOK_EVERY) {
                match self.streams.saved(&self.id) {
                    Some(Saved::Gone) => return Err("the stream is gone".to_owned()),
                    Some(Saved::Stream(stream, picture)) => {
                        saved = Some((stream, picture));
                        looked = Some(now);
                        read_at = now;
                    }
                    None if now.saturating_duration_since(read_at) > LOOK_WITHIN => {
                        return Err("its settings could not be read".to_owned());
                    }
                    None => {}
                }
            }
            let Some((stream, picture)) = saved.as_ref() else {
                if self.wanted().is_none() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            let full = Geometry::of(&stream.view);
            let Some(wanted) = self.wanted() else {
                return Ok(());
            };
            if wanted.viewers.is_empty() {
                // Only the tile: nothing is encoded.
                if web.take().is_some() {
                    self.encodes(None);
                }
            } else if web.is_none() {
                web = Some(ForWeb::new(self.streams.hardware(), now));
            }
            let card = web.as_ref().is_some_and(|web| web.card.is_some());
            if web.is_some() && !card && *picture == WebPicture::Off {
                web = None;
                self.without_web("combined streams are switched off on the web here".to_owned())?;
                continue;
            }
            let reduced = web.is_some() && !card && *picture == WebPicture::Reduced;
            // What browsers get; it is drawn so unless the wall shows it too.
            let shape = shaped(&stream.view, reduced);
            let for_web = Geometry::of(&shape);

            // Kept from here to the end of the turn: a view that takes the
            // drawing over waits for this picture.
            let mut drawing = lock(&self.drawing);
            let given = self.given(GIVEN_FRESH.max(full.frame() * 3));
            let mut every = for_web.frame();
            let canvas: &Canvas = match given.as_deref() {
                Some(given) => {
                    // Drawn for the RTSP players: not a second time.
                    *drawing = None;
                    given
                }
                None => {
                    // One in full stays so: a tile that stops changes nothing
                    // for the browsers.
                    let whole = wanted.on_wall
                        || drawing.as_ref().is_some_and(|held| held.geometry == full);
                    let (shape, geometry) = if whole {
                        (shaped(&stream.view, false), full)
                    } else {
                        (shape, for_web)
                    };
                    every = geometry.frame();
                    *lock(&settings) = shape;
                    let same =
                        |held: &Compositor| held.kind == stream.kind && held.name == stream.name;
                    let held = match drawing.take().filter(same) {
                        Some(held)
                            if held.geometry == geometry
                                && Arc::ptr_eq(&held.settings, &settings) =>
                        {
                            held
                        }
                        Some(held) => held.carry(Arc::clone(&settings), geometry),
                        None => Compositor::new(
                            (stream.kind, stream.name.clone()),
                            self.streams.inputs(),
                            Arc::clone(&settings),
                            Arc::clone(&self.screens.activity),
                            Arc::clone(&self.screens.counters),
                            geometry,
                        ),
                    };
                    let compositor = drawing.insert(held);
                    if compositor.refresh(now) == Refresh::Restart {
                        *drawing = None;
                        continue;
                    }
                    let canvas = compositor.compose(now);
                    self.screens.wall.show(&self.id, canvas);
                    canvas
                }
            };
            let sent = web.as_mut().map_or(Ok(()), |out| {
                if out.due(for_web, now) {
                    self.send(out, &wanted.viewers, canvas, for_web)
                } else {
                    Ok(())
                }
            });
            drop(drawing);
            if let Err(error) = sent {
                web = None;
                self.without_web(error)?;
                continue;
            }

            next += every;
            let after = Instant::now();
            match next.checked_duration_since(after) {
                Some(wait) => std::thread::sleep(wait),
                None if after.saturating_duration_since(next) > every * 2 => {
                    next = after;
                }
                None => {}
            }
        }
    }

    /// Send `canvas` to the browsers in the size of `geometry`.
    fn send(
        &self,
        web: &mut ForWeb,
        viewers: &[Arc<dyn TranscodeSink>],
        canvas: &Canvas,
        geometry: Geometry,
    ) -> Result<(), String> {
        let size = (geometry.width, geometry.height);
        let same = (canvas.width(), canvas.height()) == size;
        if !same {
            if (web.scaled.width(), web.scaled.height()) != size {
                web.scaled = Canvas::new(size.0, size.1);
            }
            let whole = Rect::new(0, 0, size.0, size.1);
            web.scaled.blit(&canvas.image(), whole);
        }
        let canvas = if same { canvas } else { &web.scaled };
        let at_us = now_unix_us().max(web.last_us.saturating_add(1));
        web.last_us = at_us;
        let Some(encoder) = web.card else {
            if !web.sent {
                self.encodes(Some(CPU));
                web.sent = true;
            }
            let picture = Arc::new(picture_of(canvas, at_us));
            for viewer in viewers {
                viewer.picture(&picture);
            }
            return Ok(());
        };
        let of = (size.0, size.1, geometry.fps);
        if web
            .hardware
            .as_ref()
            .is_some_and(|hardware| hardware.of != of)
        {
            web.hardware = None;
            for viewer in viewers {
                viewer.resync();
            }
        }
        let strict = web.strict;
        match self.encode(&mut web.hardware, encoder, of, strict, canvas, at_us) {
            Ok(units) => {
                for unit in &units {
                    web.sent = true;
                    for viewer in viewers {
                        viewer.unit(unit);
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    stream = %self.id, encoder = encoder.factory, %error, strict,
                    "Encoding a combined stream for the web failed"
                );
                web.hardware = None;
                if strict {
                    // Without asking for a profile, some will do.
                    web.strict = false;
                } else {
                    encoder::failed(Choice::Hardware(encoder));
                    if web.sent {
                        return Err(error);
                    }
                    web.strict = true;
                    web.card = self
                        .streams
                        .hardware()
                        .filter(|next| next.factory != encoder.factory);
                }
            }
        }
        Ok(())
    }

    /// Put `canvas` into the graphics card's encoder (started when there is
    /// none) and take out what is ready.
    fn encode(
        &self,
        running: &mut Option<Hardware>,
        encoder: Encoder,
        of: (u32, u32, u32),
        strict: bool,
        canvas: &Canvas,
        at_us: i64,
    ) -> Result<Vec<EncodedAccessUnit>, String> {
        let hardware = match running {
            Some(hardware) => hardware,
            None => {
                let (width, height, fps) = of;
                let pipeline =
                    EncoderPipeline::start_for_web(encoder, width, height, fps, MAX_KBPS, strict)?;
                self.encodes(Some(encoder.label));
                running.insert(Hardware {
                    pipeline,
                    of,
                    inside: VecDeque::new(),
                    strict,
                    _running: Counted::new(&self.screens.counters, |c| &c.encoders),
                })
            }
        };
        if hardware.pipeline.push(canvas.bytes()) {
            hardware.inside.push_back(at_us);
            while hardware.inside.len() > MAX_INSIDE {
                hardware.inside.pop_front();
            }
        }
        let first = !hardware.pipeline.produced();
        let units: Vec<EncodedAccessUnit> = hardware
            .pipeline
            .pull()
            .into_iter()
            .map(|frame| EncodedAccessUnit {
                frame: None,
                codec: VideoCodec::H264,
                payload: frame.data,
                keyframe: frame.keyframe,
                width: of.0,
                height: of.1,
                timestamp_us: hardware.inside.pop_front().unwrap_or(at_us),
                pts_us: i64::try_from(frame.pts.as_micros()).ok(),
            })
            .collect();
        if first && !units.is_empty() {
            tracing::info!(
                stream = %self.id, encoder = encoder.factory, strict = hardware.strict,
                "Combined stream encodes for the web"
            );
        }
        match hardware.pipeline.problem() {
            Some(problem) => Err(problem),
            None => Ok(units),
        }
    }
}

fn picture_of(canvas: &Canvas, timestamp_us: i64) -> Picture {
    let [y, u, v] = canvas.image().planes;
    Picture {
        width: canvas.width(),
        height: canvas.height(),
        y: y.to_vec(),
        u: u.to_vec(),
        v: v.to_vec(),
        timestamp_us,
        frame: None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use nw_core::camera::CameraConfig;

    use super::*;
    use crate::restream::composite::canvas::Yuv;
    use crate::streams::{decoded, Subscription};

    #[derive(Default)]
    struct NoVideo;

    impl ViewInputs for NoVideo {
        fn cameras(&self) -> Option<Vec<CameraConfig>> {
            Some(vec![CameraConfig::new("Door", "rtsp://door/main")])
        }
        fn open(&self, _: &CameraConfig, _: &'static str) -> Result<Subscription, String> {
            Err("no video in this test".to_owned())
        }
        fn decoded(&self, _: &CameraConfig) -> Vec<Arc<decoded::Channel>> {
            Vec::new()
        }
    }

    struct Fake {
        saved: Mutex<Saved>,
        card: bool,
    }

    impl Fake {
        fn new(picture: WebPicture) -> Arc<Self> {
            let stream: CombinedStream = serde_json::from_value(serde_json::json!({
                "id": "shop", "name": "Shop", "kind": "stitched", "path": "shop",
                "width": 1280, "height": 720, "fps": 25, "codec": "h265"
            }))
            .unwrap();
            Arc::new(Self {
                saved: Mutex::new(Saved::Stream(Box::new(stream), picture)),
                card: false,
            })
        }
    }

    impl WebStreams for Fake {
        fn saved(&self, _: &str) -> Option<Saved> {
            Some(lock(&self.saved).clone())
        }
        fn inputs(&self) -> Arc<dyn ViewInputs> {
            Arc::new(NoVideo)
        }
        fn hardware(&self) -> Option<Encoder> {
            self.card.then(hardware).flatten()
        }
    }

    #[derive(Default)]
    struct Seen {
        units: Mutex<Vec<EncodedAccessUnit>>,
        pictures: Mutex<Vec<Arc<Picture>>>,
        failed: AtomicBool,
        resyncs: AtomicUsize,
    }

    impl TranscodeSink for Seen {
        fn unit(&self, unit: &EncodedAccessUnit) {
            lock(&self.units).push(unit.clone());
        }
        fn picture(&self, picture: &Arc<Picture>) {
            lock(&self.pictures).push(Arc::clone(picture));
        }
        fn resync(&self) {
            self.resyncs.fetch_add(1, Ordering::SeqCst);
        }
        fn fail(&self) {
            self.failed.store(true, Ordering::SeqCst);
        }
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn drawn(screens: &WebScreens) -> usize {
        screens.counters().views.load(Ordering::SeqCst)
    }

    #[test]
    fn the_reduced_picture_keeps_its_shape_and_never_grows() {
        let view = |width, height, fps| CompositeConfig {
            width,
            height,
            fps,
            codec: VideoFormat::H265,
            ..CompositeConfig::default()
        };
        let of = |view: &CompositeConfig, reduced| {
            let shaped = shaped(view, reduced);
            assert_eq!(shaped.codec, VideoFormat::default(), "the web's own choice");
            (shaped.width, shaped.height, shaped.fps)
        };
        assert_eq!(of(&view(1920, 1080, 25), true), (960, 540, 10));
        assert_eq!(of(&view(1920, 1080, 25), false), (1920, 1080, 25));
        assert_eq!(of(&view(1080, 1920, 5), true), (304, 540, 5));
        assert_eq!(of(&view(640, 360, 15), true), (640, 360, 10));
    }

    #[tokio::test]
    async fn one_drawing_serves_every_viewer_and_ends_with_the_last() {
        let screens = Arc::new(WebScreens::default());
        let streams = Fake::new(WebPicture::Reduced);
        let (one, two) = (Arc::new(Seen::default()), Arc::new(Seen::default()));
        let watch = |seen: &Arc<Seen>| {
            let out = Arc::clone(seen) as Arc<dyn TranscodeSink>;
            screens
                .watch("shop", Arc::clone(&streams) as Arc<dyn WebStreams>, out)
                .unwrap()
        };
        let first = watch(&one);
        let second = watch(&two);
        until("both see it", || {
            !lock(&one.pictures).is_empty() && !lock(&two.pictures).is_empty()
        })
        .await;
        assert_eq!(drawn(&screens), 1);
        assert_eq!(screens.encoder("shop"), Some(CPU));
        let picture = Arc::clone(&lock(&one.pictures)[0]);
        assert_eq!((picture.width, picture.height), (960, 540));
        assert_eq!(picture.y.len(), 960 * 540);
        assert_eq!(picture.u.len(), 480 * 270);
        drop(first);
        let seen = lock(&two.pictures).len();
        until("the other goes on", || lock(&two.pictures).len() > seen + 2).await;
        let times: Vec<i64> = lock(&two.pictures).iter().map(|p| p.timestamp_us).collect();
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "{times:?}");
        drop(second);
        until("nothing runs", || drawn(&screens) == 0).await;
        assert!(screens.counters().idle());
        assert_eq!(screens.encoder("shop"), None);
        assert!(!one.failed.load(Ordering::SeqCst) && !two.failed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_picture_drawn_for_players_is_not_drawn_again() {
        let screens = Arc::new(WebScreens::default());
        let mut canvas = Canvas::new(1280, 720);
        canvas.clear(Yuv {
            y: 77,
            u: 90,
            v: 160,
        });
        screens.show("shop", &canvas);
        let seen = Arc::new(Seen::default());
        let viewer = screens
            .watch(
                "shop",
                Fake::new(WebPicture::Full),
                Arc::clone(&seen) as Arc<dyn TranscodeSink>,
            )
            .unwrap();
        let theirs = || {
            lock(&seen.pictures)
                .last()
                .is_some_and(|picture| picture.y.iter().all(|y| *y == 77))
        };
        let tiles = || screens.counters().tiles.load(Ordering::SeqCst);
        until("its own drawing", || tiles() == 1).await;
        until("the players' picture", || {
            screens.show("shop", &canvas);
            theirs()
        })
        .await;
        assert_eq!(tiles(), 0, "its own drawing ended");
        // The players leave: it draws again.
        until("its own drawing again", || tiles() == 1 && !theirs()).await;
        drop(viewer);
    }

    /// A smart stream shown on the wall, and its lease taken by a desktop.
    fn on_the_wall(screens: &WebScreens, picture: WebPicture) -> (String, Arc<Fake>) {
        let id = format!("test-{}", uuid::Uuid::new_v4());
        let stream: CombinedStream = serde_json::from_value(serde_json::json!({
            "id": id, "name": "Shop", "kind": "smart", "path": "shop",
            "width": 1280, "height": 720, "fps": 25, "wall": {"shown": true, "play": true}
        }))
        .unwrap();
        let shown = [stream.clone()];
        screens
            .wall
            .watch("ui", &shown, None, Duration::from_secs(30));
        let saved = Mutex::new(Saved::Stream(Box::new(stream), picture));
        (id, Arc::new(Fake { saved, card: false }))
    }

    #[tokio::test]
    async fn a_played_tile_is_drawn_once_for_everyone_and_encoded_for_nobody() {
        let screens = Arc::new(WebScreens::default());
        let (id, streams) = on_the_wall(&screens, WebPicture::Reduced);
        let streams = || Arc::clone(&streams) as Arc<dyn WebStreams>;
        screens.play(&id, streams());
        screens.play(&id, streams());
        until("its picture", || screens.wall.rings() == 1).await;
        assert_eq!(drawn(&screens), 1);
        assert_eq!(screens.encoder(&id), None, "nothing is encoded for a tile");
        assert_eq!(screens.shows(&id), (true, true));
        // A browser comes: the same drawing, made smaller for it.
        let seen = Arc::new(Seen::default());
        let out = Arc::clone(&seen) as Arc<dyn TranscodeSink>;
        let viewer = screens.watch(&id, streams(), out).unwrap();
        until("the browser sees it", || lock(&seen.pictures).len() > 5).await;
        assert_eq!(drawn(&screens), 1, "drawn once");
        assert_eq!(screens.encoder(&id), Some(CPU));
        assert!(lock(&seen.pictures)
            .iter()
            .all(|picture| (picture.width, picture.height) == (960, 540)));
        let times: Vec<i64> = lock(&seen.pictures)
            .iter()
            .map(|p| p.timestamp_us)
            .collect();
        let each = (times[5] - times[0]) / 5;
        assert!(
            each > 80_000,
            "ten a second, not the drawing's 25: {each} µs"
        );
        // Stop on the tile is nothing to the browser, nor the other way.
        screens.stop_tile(&id);
        let before = lock(&seen.pictures).len();
        until("it goes on", || lock(&seen.pictures).len() > before + 2).await;
        assert!(!seen.failed.load(Ordering::SeqCst));
        screens.play(&id, streams());
        drop(viewer);
        until("no encoder", || screens.encoder(&id).is_none()).await;
        assert_eq!(drawn(&screens), 1);
        // The desktop is gone: nothing goes on for it.
        screens.wall.watch("ui", &[], None, Duration::ZERO);
        until("nothing runs", || screens.counters().idle()).await;
        assert_eq!(screens.shows(&id), (false, false));
        until("no ring is left", || screens.wall.rings() == 0).await;
    }

    #[tokio::test]
    async fn a_tile_that_moves_goes_on_and_one_that_comes_back_plays() {
        let screens = Arc::new(WebScreens::default());
        let (id, streams) = on_the_wall(&screens, WebPicture::Reduced);
        let Saved::Stream(stream, _) = lock(&streams.saved).clone() else {
            unreachable!()
        };
        let shown = [*stream];
        let ask = |shown: &[CombinedStream]| {
            screens
                .wall
                .watch("ui", shown, None, Duration::from_secs(30));
        };
        screens.play(&id, Arc::clone(&streams) as Arc<dyn WebStreams>);
        until("its picture", || screens.wall.rings() == 1).await;
        let run = lock(&screens.inner).screens[&id].run;
        for _ in 0..20 {
            ask(&[]);
            tokio::time::sleep(Duration::from_millis(30)).await;
            ask(&shown);
            screens.play(&id, Arc::clone(&streams) as Arc<dyn WebStreams>);
        }
        assert_eq!(lock(&screens.inner).screens[&id].run, run, "the same one");
        // Away for as long as it lasts: whenever it comes back, it plays.
        for wait in (980..1040).step_by(6) {
            ask(&[]);
            tokio::time::sleep(Duration::from_millis(wait)).await;
            ask(&shown);
            screens.play(&id, Arc::clone(&streams) as Arc<dyn WebStreams>);
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert_eq!(screens.shows(&id), (true, true), "away for {wait} ms");
        }
        ask(&[]);
        until("nothing runs", || screens.counters().idle()).await;
    }

    #[tokio::test]
    async fn a_player_takes_the_drawing_over_and_gives_it_back() {
        let screens = Arc::new(WebScreens::default());
        let (id, streams) = on_the_wall(&screens, WebPicture::Full);
        screens.play(&id, streams as Arc<dyn WebStreams>);
        let tiles = || screens.counters().tiles.load(Ordering::SeqCst);
        until("its own drawing", || tiles() == 1).await;
        assert!(screens.take_over(&id, (ViewKind::Smart, "Other")).is_none());
        let drawing = screens.take_over(&id, (ViewKind::Smart, "Shop")).unwrap();
        // The view's encoder takes its time: no second drawing meanwhile.
        tokio::time::sleep(GIVEN_FRESH + Duration::from_millis(500)).await;
        assert_eq!(tiles(), 1, "the cameras are taken once");
        assert_eq!(screens.wall.rings(), 1, "and the tile keeps its picture");
        let feed = screens.wall.feed(&id);
        let canvas = drawing.canvas.clone();
        for _ in 0..10 {
            screens.show(&id, &canvas);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let started = drawing.started;
        screens.hand_back(&id, drawing);
        drop(feed);
        for _ in 0..20 {
            assert_eq!(tiles(), 1, "it goes on with the same cameras");
            assert_eq!(screens.wall.rings(), 1);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let run = Arc::clone(&lock(&screens.inner).screens[&id].drawing);
        let same = lock(&run).as_ref().unwrap().started == started;
        assert!(same, "the drawing itself came back");
        drop(run);
        screens.stop_tile(&id);
        until("nothing runs", || screens.counters().idle()).await;
        // Nobody watches here: what is handed back ends.
        assert!(screens.take_over(&id, (ViewKind::Smart, "Shop")).is_none());
    }

    #[tokio::test]
    async fn a_web_picture_switched_off_leaves_the_tile_alone() {
        let screens = Arc::new(WebScreens::default());
        let (id, streams) = on_the_wall(&screens, WebPicture::Off);
        screens.play(&id, Arc::clone(&streams) as Arc<dyn WebStreams>);
        until("its picture", || screens.wall.rings() == 1).await;
        let seen = Arc::new(Seen::default());
        let out = Arc::clone(&seen) as Arc<dyn TranscodeSink>;
        let _viewer = screens.watch(&id, streams, out).unwrap();
        until("the browser is let go", || {
            seen.failed.load(Ordering::SeqCst)
        })
        .await;
        assert_eq!(screens.shows(&id), (true, true));
        assert_eq!(screens.wall.rings(), 1);
    }

    #[tokio::test]
    async fn a_stream_that_is_gone_or_switched_off_ends_its_sessions() {
        let screens = Arc::new(WebScreens::default());
        let watch = |streams: Arc<Fake>| {
            let seen = Arc::new(Seen::default());
            let out = Arc::clone(&seen) as Arc<dyn TranscodeSink>;
            (screens.watch("shop", streams, out).unwrap(), seen)
        };
        let (_viewer, seen) = watch(Fake::new(WebPicture::Off));
        until("switched off", || seen.failed.load(Ordering::SeqCst)).await;
        assert!(lock(&seen.pictures).is_empty());
        let streams = Fake::new(WebPicture::Full);
        let (_viewer, seen) = watch(Arc::clone(&streams));
        until("a picture", || !lock(&seen.pictures).is_empty()).await;
        *lock(&streams.saved) = Saved::Gone;
        until("removed", || seen.failed.load(Ordering::SeqCst)).await;
        until("nothing runs", || drawn(&screens) == 0).await;
        // An id the settings could not have got from NeuroWatch.
        let out = Arc::new(Seen::default());
        assert!(screens.watch("../x", streams, out).is_err());
    }

    #[tokio::test]
    async fn the_graphics_card_gives_browsers_h264_whatever_players_get() {
        let _ = gstreamer::init();
        if hardware().is_none() {
            return; // no graphics card encoder here
        }
        let screens = Arc::new(WebScreens::default());
        let Saved::Stream(stream, _) = lock(&Fake::new(WebPicture::Off).saved).clone() else {
            unreachable!()
        };
        // Switched off is about the processor only.
        let streams = Arc::new(Fake {
            saved: Mutex::new(Saved::Stream(stream, WebPicture::Off)),
            card: true,
        });
        let seen = Arc::new(Seen::default());
        let out = Arc::clone(&seen) as Arc<dyn TranscodeSink>;
        let viewer = screens.watch("shop", streams, out).unwrap();
        until("units", || {
            lock(&seen.units).len() > 5 || seen.failed.load(Ordering::SeqCst)
        })
        .await;
        let units = lock(&seen.units).clone();
        if units.is_empty() {
            return; // installed, but this machine's cannot encode
        }
        assert!(units[0].keyframe);
        assert!(units.iter().all(|unit| unit.codec == VideoCodec::H264
            && (unit.width, unit.height) == (1280, 720)
            && unit.payload.starts_with(&[0, 0, 0, 1])));
        assert!(units
            .windows(2)
            .all(|p| p[0].timestamp_us < p[1].timestamp_us));
        assert!(lock(&seen.pictures).is_empty());
        assert_ne!(screens.encoder("shop"), Some(CPU));
        drop(viewer);
        until("nothing runs", || screens.counters().idle()).await;
    }
}
