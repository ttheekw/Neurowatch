//! The combined streams as the web portal shows them.
//!
//! A browser's session ([`WebScreens::watch`]) gets the picture encoded as
//! H.264 by the graphics card, or as pictures its publication encodes on the
//! processor (VP8, in libwebrtc): never what the RTSP players get, which may
//! be H.265 and has its own keyframes.
//!
//! - One thread per stream watched, however many watch: it stops with the
//!   last viewer, and there is none before the first.
//! - A stream an RTSP player watches is drawn already ([`super::ViewThread`]
//!   hands its picture to [`WebScreens::show`]): it is used, not drawn twice.
//!   Otherwise the thread draws it itself. Restreaming may be switched off:
//!   nothing here listens on the network.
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
use tokio_util::sync::CancellationToken;

use super::canvas::Canvas;
use super::encoder::{self, Choice, EncoderPipeline};
use super::tiles::{AppInputs, Counted, Counters, ViewInputs};
use super::{lock, now_unix_us, Compositor, Geometry, Refresh, Settings};
use crate::app_state::AppState;
use crate::events::EventHub;
use crate::restream::activity::{self, SharedActivity};
use crate::restream::config::{CompositeConfig, VideoFormat, WebPicture};
use crate::restream::layout::{even, Rect};
use crate::restream::streams::{self, CombinedStream};
use crate::restream::wall::ring_key;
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
    /// The picture an RTSP view drew last, and when.
    given: Option<(Instant, Arc<Canvas>)>,
    encoder: Option<&'static str>,
}

#[derive(Default)]
struct Inner {
    screens: HashMap<String, Screen>,
    /// Numbers for runs and viewers.
    last: u64,
    /// Ends the feed of events; there is one while anything is watched.
    follow: Option<CancellationToken>,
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
        let gone = self.screens.remove(id);
        if self.screens.is_empty() {
            if let Some(follow) = self.follow.take() {
                follow.cancel();
            }
        }
        gone
    }
}

/// The combined streams browsers watch now.
#[derive(Default)]
pub struct WebScreens {
    inner: Mutex<Inner>,
    activity: Arc<SharedActivity>,
    counters: Arc<Counters>,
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
            if screen.viewers.is_empty() {
                // Its thread finds itself gone with its next picture.
                inner.remove(&self.id);
            }
        }
    }
}

impl WebScreens {
    pub fn new(activity: Arc<SharedActivity>) -> Self {
        Self {
            activity,
            ..Self::default()
        }
    }

    /// Send the stream `id` to `out`. Returns at once; a stream that cannot
    /// be shown fails `out` a little later. Call it on the runtime: the
    /// events are followed while anything is watched.
    pub(crate) fn watch(
        self: &Arc<Self>,
        id: &str,
        streams: Arc<dyn WebStreams>,
        hub: &EventHub,
        out: Arc<dyn TranscodeSink>,
    ) -> Result<WebViewer, String> {
        if ring_key(id).is_none() {
            return Err("no such stream".to_owned());
        }
        let mut inner = lock(&self.inner);
        let viewer = inner.number();
        if let Some(screen) = inner.screens.get_mut(id) {
            screen.viewers.push((viewer, out));
        } else {
            if inner.screens.len() >= MAX_SCREENS {
                return Err("too many combined streams are watched on the web".to_owned());
            }
            let run = inner.number();
            let thread = WebThread {
                id: id.to_owned(),
                run,
                screens: Arc::clone(self),
                streams,
            };
            // It waits for the lock held here before it looks for itself.
            std::thread::Builder::new()
                .name("smart-web".into())
                .spawn(move || thread.run())
                .map_err(|error| format!("could not start the stream: {error}"))?;
            inner.screens.insert(
                id.to_owned(),
                Screen {
                    run,
                    viewers: vec![(viewer, out)],
                    given: None,
                    encoder: None,
                },
            );
            if inner.follow.is_none() {
                let follow = CancellationToken::new();
                tokio::spawn(activity::follow(
                    hub.subscribe(),
                    Arc::clone(&self.activity),
                    follow.clone(),
                ));
                inner.follow = Some(follow);
            }
        }
        drop(inner);
        Ok(WebViewer {
            screens: Arc::clone(self),
            id: id.to_owned(),
            viewer,
        })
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
    #[cfg(test)]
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
}

impl WebThread {
    fn run(self) {
        let running = Counted::new(&self.screens.counters, |c| &c.views);
        tracing::info!(stream = %self.id, "Combined stream watched on the web");
        let ended = self.serve();
        drop(running);
        match ended {
            Ok(()) => {
                tracing::info!(stream = %self.id, "Combined stream no longer watched on the web");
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

    /// The viewers now and a picture drawn for RTSP players at most `fresh`
    /// ago; `None` once nobody watches.
    #[allow(clippy::type_complexity)]
    fn wanted(
        &self,
        fresh: Duration,
    ) -> Option<(Vec<Arc<dyn TranscodeSink>>, Option<Arc<Canvas>>)> {
        let mut inner = lock(&self.screens.inner);
        let screen = inner.screen(&self.id, self.run)?;
        if screen
            .given
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() > fresh)
        {
            screen.given = None;
        }
        Some((
            screen
                .viewers
                .iter()
                .map(|(_, out)| Arc::clone(out))
                .collect(),
            screen.given.as_ref().map(|(_, canvas)| Arc::clone(canvas)),
        ))
    }

    fn encodes(&self, label: &'static str) {
        if let Some(screen) = lock(&self.screens.inner).screen(&self.id, self.run) {
            screen.encoder = Some(label);
        }
    }

    fn serve(&self) -> Result<(), String> {
        gstreamer::init().map_err(|error| error.to_string())?;
        let mut card = self.streams.hardware();
        let settings: Settings = Arc::default();
        let mut saved: Option<(Box<CombinedStream>, WebPicture)> = None;
        let mut looked: Option<Instant> = None;
        let mut read_at = Instant::now();
        let mut drawing: Option<Compositor> = None;
        let mut scaled = Canvas::new(2, 2);
        let mut hardware: Option<Hardware> = None;
        let mut strict = true;
        let mut sent = false;
        let mut last_us = i64::MIN;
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
                if self.wanted(GIVEN_FRESH).is_none() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            if card.is_none() && *picture == WebPicture::Off {
                return Err("combined streams are switched off on the web here".to_owned());
            }
            let reduced = card.is_none() && *picture == WebPicture::Reduced;
            let shape = shaped(&stream.view, reduced);
            let geometry = Geometry::of(&shape);
            let drawn_every = Geometry::of(&stream.view).frame();
            let Some((viewers, given)) = self.wanted(GIVEN_FRESH.max(drawn_every * 3)) else {
                return Ok(());
            };
            *lock(&settings) = shape;

            let canvas: &Canvas = match given.as_deref() {
                Some(given) => {
                    // Drawn for the RTSP players: not a second time.
                    drawing = None;
                    if (given.width(), given.height()) == (geometry.width, geometry.height) {
                        given
                    } else {
                        if (scaled.width(), scaled.height()) != (geometry.width, geometry.height) {
                            scaled = Canvas::new(geometry.width, geometry.height);
                        }
                        let whole = Rect::new(0, 0, geometry.width, geometry.height);
                        scaled.blit(&given.image(), whole);
                        &scaled
                    }
                }
                None => {
                    if drawing.as_ref().is_some_and(|drawing| {
                        drawing.geometry != geometry
                            || drawing.kind != stream.kind
                            || drawing.name != stream.name
                    }) {
                        drawing = None;
                    }
                    let compositor = drawing.get_or_insert_with(|| {
                        Compositor::new(
                            (stream.kind, stream.name.clone()),
                            self.streams.inputs(),
                            Arc::clone(&settings),
                            Arc::clone(&self.screens.activity),
                            Arc::clone(&self.screens.counters),
                            geometry,
                        )
                    });
                    if compositor.refresh(now) == Refresh::Restart {
                        drawing = None;
                        continue;
                    }
                    compositor.compose(now)
                }
            };

            let at_us = now_unix_us().max(last_us.saturating_add(1));
            last_us = at_us;
            if let Some(encoder) = card {
                let of = (canvas.width(), canvas.height(), geometry.fps);
                if hardware.as_ref().is_some_and(|hardware| hardware.of != of) {
                    hardware = None;
                    for viewer in &viewers {
                        viewer.resync();
                    }
                }
                let outcome = self.encode(&mut hardware, encoder, of, strict, canvas, at_us);
                match outcome {
                    Ok(units) => {
                        for unit in &units {
                            sent = true;
                            for viewer in &viewers {
                                viewer.unit(unit);
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            stream = %self.id, encoder = encoder.factory, %error, strict,
                            "Encoding a combined stream for the web failed"
                        );
                        hardware = None;
                        if strict {
                            // Without asking for a profile, some will do.
                            strict = false;
                        } else {
                            encoder::failed(Choice::Hardware(encoder));
                            if sent {
                                return Err(error);
                            }
                            strict = true;
                            card = self
                                .streams
                                .hardware()
                                .filter(|next| next.factory != encoder.factory);
                        }
                        continue;
                    }
                }
            } else {
                if !sent {
                    self.encodes(CPU);
                    sent = true;
                }
                let picture = Arc::new(picture_of(canvas, at_us));
                for viewer in &viewers {
                    viewer.picture(&picture);
                }
            }

            next += geometry.frame();
            let after = Instant::now();
            match next.checked_duration_since(after) {
                Some(wait) => std::thread::sleep(wait),
                None if after.saturating_duration_since(next) > geometry.frame() * 2 => {
                    next = after;
                }
                None => {}
            }
        }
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
                self.encodes(encoder.label);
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

    fn hub() -> EventHub {
        EventHub::new(Arc::new(Mutex::new(
            crate::db::connection::open_in_memory().unwrap(),
        )))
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
        let (screens, hub) = (Arc::new(WebScreens::default()), hub());
        let streams = Fake::new(WebPicture::Reduced);
        let (one, two) = (Arc::new(Seen::default()), Arc::new(Seen::default()));
        let watch = |seen: &Arc<Seen>| {
            let out = Arc::clone(seen) as Arc<dyn TranscodeSink>;
            screens
                .watch(
                    "shop",
                    Arc::clone(&streams) as Arc<dyn WebStreams>,
                    &hub,
                    out,
                )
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
        assert!(lock(&screens.inner).follow.is_none());
        assert!(!one.failed.load(Ordering::SeqCst) && !two.failed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_picture_drawn_for_players_is_not_drawn_again() {
        let (screens, hub) = (Arc::new(WebScreens::default()), hub());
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
                &hub,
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

    #[tokio::test]
    async fn a_stream_that_is_gone_or_switched_off_ends_its_sessions() {
        let (screens, hub) = (Arc::new(WebScreens::default()), hub());
        let watch = |streams: Arc<Fake>| {
            let seen = Arc::new(Seen::default());
            let out = Arc::clone(&seen) as Arc<dyn TranscodeSink>;
            (screens.watch("shop", streams, &hub, out).unwrap(), seen)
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
        assert!(screens.watch("../x", streams, &hub, out).is_err());
    }

    #[tokio::test]
    async fn the_graphics_card_gives_browsers_h264_whatever_players_get() {
        let _ = gstreamer::init();
        if hardware().is_none() {
            return; // no graphics card encoder here
        }
        let (screens, hub) = (Arc::new(WebScreens::default()), hub());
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
        let viewer = screens.watch("shop", streams, &hub, out).unwrap();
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
