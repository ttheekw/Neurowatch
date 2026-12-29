//! The composite views: which cameras each shows, and end to end over a
//! real RTSP connection on `127.0.0.1` (skipped where this computer has no
//! encoder a view can use).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nw_core::camera::CameraConfig;
use nw_core::event::{EventKind, EventNotice, EventPhase, EventRecord, EventSource};

use super::*;
use crate::restream::config::RestreamAccess;
use crate::restream::rtp::depacketize;
use crate::restream::server::{bind, Options, Server};
use crate::restream::tests::{until, uri, Client};
use crate::streams::{decoded, StreamHubs, SubscriberPolicy, Subscription};

/// Cameras and settings chosen by the test; tiles subscribe through
/// `hubs` when given, else opening fails (a camera that is not there).
struct TestInputs {
    hubs: Option<StreamHubs>,
    cameras: Mutex<Vec<CameraConfig>>,
    settings: Settings,
    opened: AtomicUsize,
}

impl TestInputs {
    fn snapshot(&self) -> Option<Snapshot> {
        look(self, &self.settings)
    }

    fn compositor(
        self: &Arc<Self>,
        kind: ViewKind,
        activity: &Arc<SharedActivity>,
        geometry: Geometry,
    ) -> Compositor {
        Compositor::new(
            (kind, kind.label().to_owned()),
            Arc::clone(self) as Arc<dyn ViewInputs>,
            Arc::clone(&self.settings),
            Arc::clone(activity),
            Arc::new(Counters::default()),
            geometry,
        )
    }
}

/// A combined stream at `/views/<id>` with the test's settings.
fn stream(id: &str, kind: ViewKind) -> CombinedStream {
    CombinedStream {
        id: id.into(),
        name: kind.label().into(),
        kind,
        path: id.into(),
        wall: Default::default(),
        access: Default::default(),
        view: settings(),
    }
}

/// The views of `inputs` serving `streams`, with short holds.
fn views_of(
    inputs: &Arc<TestInputs>,
    activity: Arc<SharedActivity>,
    streams: &[CombinedStream],
) -> Arc<CompositeViews> {
    let hold = Duration::from_millis(300);
    let inputs = Arc::clone(inputs) as Arc<dyn ViewInputs>;
    let views = CompositeViews::with_lingers(inputs, activity, hold, hold);
    for view in views.sync(streams) {
        view.load();
    }
    Arc::new(views)
}

impl ViewInputs for TestInputs {
    fn cameras(&self) -> Option<Vec<CameraConfig>> {
        Some(self.cameras.lock().unwrap().clone())
    }

    fn open(&self, camera: &CameraConfig, stream: &'static str) -> Result<Subscription, String> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        let hubs = self.hubs.as_ref().ok_or("no camera here")?;
        let mut source = camera.clone();
        source.url = camera.stream_url(stream).ok_or("no such stream")?;
        hubs.subscribe(&source, tiles::tile_policy(), None)
    }

    fn decoded(&self, camera: &CameraConfig) -> Vec<Arc<decoded::Channel>> {
        self.hubs
            .as_ref()
            .map(|hubs| hubs.decoded_candidates(camera))
            .unwrap_or_default()
    }
}

fn settings() -> CompositeConfig {
    CompositeConfig {
        width: 320,
        height: 180,
        fps: 10,
        codec: VideoFormat::Auto,
        inactivity_secs: 1,
        enlarged: Default::default(),
        show_names: true,
        cameras: None,
    }
}

fn inputs(cameras: Vec<CameraConfig>, hubs: Option<StreamHubs>) -> Arc<TestInputs> {
    Arc::new(TestInputs {
        hubs,
        cameras: Mutex::new(cameras),
        settings: Arc::new(Mutex::new(settings())),
        opened: AtomicUsize::new(0),
    })
}

fn camera(name: &str) -> CameraConfig {
    CameraConfig::new(name, format!("rtsp://camera.invalid/{name}"))
}

fn notice(id: i64, camera_id: &str, kind: EventKind, phase: EventPhase) -> EventNotice {
    let event: EventRecord = serde_json::from_value(serde_json::json!({
        "id": id,
        "camera_id": camera_id,
        "kind": kind,
        "source": EventSource::Builtin,
        "start_ms": 1_000,
        "end_ms": if phase == EventPhase::End { Some(2_000) } else { None },
    }))
    .unwrap();
    EventNotice {
        seq: u64::try_from(id).unwrap(),
        phase,
        event,
    }
}

fn compositor(
    kind: ViewKind,
    inputs: &Arc<TestInputs>,
    activity: &Arc<SharedActivity>,
) -> Compositor {
    let snapshot = inputs.snapshot().unwrap();
    let mut compositor = inputs.compositor(kind, activity, Geometry::of(&snapshot.settings));
    compositor.accept(snapshot, Instant::now());
    compositor
}

/// Pixels as light as text in the canvas.
fn lit(canvas: &Canvas) -> usize {
    let mut count = 0;
    for y in 0..canvas.height() {
        for x in 0..canvas.width() {
            if canvas.pixel(x, y).unwrap().y >= 180 {
                count += 1;
            }
        }
    }
    count
}

#[test]
fn geometry_comes_from_the_settings_within_bounds() {
    assert_eq!(
        Geometry::of(&CompositeConfig::default()),
        Geometry {
            width: 1280,
            height: 720,
            fps: 10
        }
    );
    let odd = CompositeConfig {
        width: 641,
        height: 361,
        fps: 30,
        ..CompositeConfig::default()
    };
    assert_eq!(
        Geometry::of(&odd),
        Geometry {
            width: 640,
            height: 360,
            fps: 30
        }
    );
    let broken = CompositeConfig {
        width: 0,
        height: 100_000,
        fps: 0,
        ..CompositeConfig::default()
    };
    assert_eq!(Geometry::of(&broken), Geometry::default());
    assert_eq!(Geometry::default().frame(), Duration::from_millis(100));
}

#[test]
fn the_stitched_view_shows_every_included_camera_in_order() {
    let cameras = vec![camera("front"), camera("yard"), camera("garage")];
    let mut snapshot = Snapshot {
        cameras: cameras.clone(),
        settings: settings(),
    };
    let activity = SharedActivity::default();
    let ids = |list: Vec<CameraConfig>| -> Vec<String> { list.into_iter().map(|c| c.id).collect() };
    assert_eq!(
        ids(wanted(ViewKind::Stitched, &snapshot, &activity, &[])),
        ids(cameras.clone())
    );
    snapshot.settings.cameras = Some(vec![cameras[2].id.clone(), cameras[0].id.clone()]);
    assert_eq!(
        ids(wanted(ViewKind::Stitched, &snapshot, &activity, &[])),
        [cameras[0].id.clone(), cameras[2].id.clone()]
    );
    // At most 36, the first ones.
    snapshot.cameras = (0..40).map(|n| camera(&format!("cam{n}"))).collect();
    snapshot.settings.cameras = None;
    let shown = wanted(ViewKind::Stitched, &snapshot, &activity, &[]);
    assert_eq!(shown.len(), MAX_TILES);
    assert_eq!(shown[0].name, "cam0");
    assert_eq!(shown[35].name, "cam35");
}

#[test]
fn the_motion_view_shows_only_cameras_with_recent_motion() {
    let cameras = vec![camera("front"), camera("yard")];
    let yard = cameras[1].id.clone();
    let inputs = inputs(cameras, None);
    let activity = Arc::new(SharedActivity::default());
    let mut view = compositor(ViewKind::Motion, &inputs, &activity);
    let idle = lit(view.compose(Instant::now()));
    assert!(view.shown().is_empty(), "no motion, no camera");
    assert!(idle > 0, "the idle slate says so");
    // Object detection is not motion.
    activity.observe(&notice(1, &yard, EventKind::Object, EventPhase::Start));
    view.compose(Instant::now());
    assert!(view.shown().is_empty());
    activity.observe(&notice(2, &yard, EventKind::Motion, EventPhase::Start));
    view.compose(Instant::now());
    assert_eq!(view.shown(), [yard.clone()]);
    activity.observe(&notice(2, &yard, EventKind::Motion, EventPhase::End));
    view.compose(Instant::now());
    assert_eq!(
        view.shown(),
        [yard.clone()],
        "kept for the inactivity window"
    );
    // The window is 1 s in these settings.
    std::thread::sleep(Duration::from_millis(1100));
    view.compose(Instant::now());
    assert!(view.shown().is_empty(), "gone after the window");
    assert_eq!(view.counters.tiles.load(Ordering::SeqCst), 0);
}

#[test]
fn the_smart_view_shows_every_camera_and_brings_activity_forward() {
    let cameras: Vec<CameraConfig> = (0..40).map(|n| camera(&format!("cam{n}"))).collect();
    let id = |n: usize| cameras[n].id.clone();
    let inputs = inputs(cameras.clone(), None);
    let activity = Arc::new(SharedActivity::default());
    let mut view = compositor(ViewKind::Smart, &inputs, &activity);
    let start = Instant::now();
    let place = |view: &Compositor, id: &str| {
        let tile = view.tiles.iter().find(|tile| tile.camera().id == id);
        tile.map(|tile| tile.place)
    };
    view.compose(start);
    assert_eq!(view.shown().len(), MAX_TILES, "everything, quiet or not");
    let quiet = place(&view, &id(2)).unwrap().at(start);
    // A camera tampered with is no activity; motion and objects are. The
    // last camera had no room until now.
    activity.observe(&notice(1, &id(5), EventKind::Tamper, EventPhase::Start));
    activity.observe(&notice(2, &id(2), EventKind::Motion, EventPhase::Start));
    activity.observe(&notice(3, &id(39), EventKind::Object, EventPhase::Start));
    view.compose(start);
    assert_eq!(view.shown().len(), MAX_TILES);
    let there = start + tiles::MOVE;
    for n in [2, 39] {
        let place = place(&view, &id(n)).unwrap();
        assert!(
            place.at(there).width >= quiet.width * 3 / 2,
            "cam{n} is large"
        );
        assert_eq!(place.framed(there), 1.0);
    }
    let other = place(&view, &id(5)).unwrap();
    assert!(other.at(there).width < quiet.width && other.framed(there) == 0.0);
    // Over: everything goes back to the grid, not before it was held.
    activity.observe(&notice(2, &id(2), EventKind::Motion, EventPhase::End));
    activity.observe(&notice(3, &id(39), EventKind::Object, EventPhase::End));
    std::thread::sleep(Duration::from_millis(1100));
    view.compose(start + Duration::from_secs(5));
    assert!(place(&view, &id(2)).unwrap().target().width > quiet.width);
    view.compose(start + Duration::from_secs(9));
    let back = place(&view, &id(2)).unwrap();
    assert_eq!(back.target(), quiet);
    assert!(place(&view, &id(39)).is_none(), "no room again");
}

/// Pictures of the views for a look: `NW_VIEW_PICTURES=<folder> cargo test
/// -- --ignored view_pictures` (raw I420, 1280 × 720).
#[test]
#[ignore = "writes pictures to look at"]
fn view_pictures() {
    let Ok(folder) = std::env::var("NW_VIEW_PICTURES") else {
        return;
    };
    let names = [
        "Front door",
        "Driveway",
        "Garden",
        "Garage",
        "Back yard",
        "Gate",
        "Shop",
    ];
    let cameras: Vec<CameraConfig> = names.iter().map(|name| camera(name)).collect();
    let inputs = inputs(cameras.clone(), None);
    {
        let mut settings = inputs.settings.lock().unwrap();
        settings.width = 1280;
        settings.height = 720;
        settings.inactivity_secs = 30;
    }
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let save = |name: &str, canvas: &Canvas| {
        std::fs::write(format!("{folder}/{name}.yuv"), canvas.bytes()).unwrap();
    };
    let activity = Arc::new(SharedActivity::default());
    let mut motion = compositor(ViewKind::Motion, &inputs, &activity);
    save("motion-idle", motion.compose(at(1500)));
    let mut smart = compositor(ViewKind::Smart, &inputs, &activity);
    smart.compose(at(0));
    // Something to see in the tiles.
    for (n, tile) in smart.tiles.iter_mut().enumerate().skip(1) {
        let mut picture = Canvas::new(640, 360);
        let shade = u8::try_from(40 + n * 22).unwrap();
        picture.gradient(
            Yuv::from_rgb(shade, 120, 200 - shade / 2),
            Yuv::from_rgb(20, shade, 60),
        );
        tile.show(picture);
    }
    save("smart-quiet", smart.compose(at(100)));
    activity.observe(&notice(
        1,
        &cameras[4].id,
        EventKind::Motion,
        EventPhase::Start,
    ));
    smart.compose(at(1000));
    save("smart-moving", smart.compose(at(1450)));
    save("smart-one", smart.compose(at(2000)));
    activity.observe(&notice(
        2,
        &cameras[1].id,
        EventKind::Object,
        EventPhase::Start,
    ));
    smart.compose(at(6000));
    save("smart-two", smart.compose(at(7000)));
}

#[test]
fn tiles_are_laid_out_with_placeholders_until_a_picture_comes() {
    let cameras = vec![camera("front"), camera("yard")];
    let inputs = inputs(cameras, None);
    let activity = Arc::new(SharedActivity::default());
    let mut view = compositor(ViewKind::Stitched, &inputs, &activity);
    let canvas = view.compose(Instant::now()).clone();
    assert_eq!((canvas.width(), canvas.height()), (320, 180));
    // Two 160 × 180 cells; the gap between them is background.
    assert_eq!(canvas.pixel(0, 0).unwrap().y, Yuv::BACKGROUND.y);
    assert_eq!(canvas.pixel(160, 100).unwrap().y, Yuv::BACKGROUND.y);
    assert_eq!(canvas.pixel(80, 170).unwrap().y, Yuv::PLACEHOLDER.y);
    assert_eq!(canvas.pixel(240, 170).unwrap().y, Yuv::PLACEHOLDER.y);
    // Names and "Connecting..." are drawn.
    assert!(lit(&canvas) > 0);
    // A camera removed from the settings loses its tile at once.
    inputs.cameras.lock().unwrap().pop();
    view.snapshot_at = None;
    assert_eq!(view.refresh(Instant::now()), Refresh::Go);
    view.compose(Instant::now());
    assert_eq!(view.shown().len(), 1);
    // A new picture size restarts the stream.
    inputs.settings.lock().unwrap().width = 640;
    view.snapshot_at = None;
    assert_eq!(view.refresh(Instant::now()), Refresh::Restart);
}

/// Camera names can be left out of the picture. Changing it needs no new
/// stream: the next picture is drawn with or without them, in every kind.
#[test]
fn camera_names_are_drawn_unless_they_are_hidden() {
    for kind in [ViewKind::Stitched, ViewKind::Smart] {
        let inputs = inputs(vec![camera("front"), camera("yard")], None);
        let activity = Arc::new(SharedActivity::default());
        let mut view = compositor(kind, &inputs, &activity);
        let start = Instant::now();
        view.compose(start);
        // Black pictures: only a name can light them.
        for tile in &mut view.tiles {
            tile.show(Canvas::new(64, 36));
        }
        assert!(lit(view.compose(start)) > 0, "{kind:?}: names by default");
        inputs.settings.lock().unwrap().show_names = false;
        view.snapshot_at = None;
        assert_eq!(view.refresh(start), Refresh::Go, "{kind:?}");
        assert_eq!(lit(view.compose(start)), 0, "{kind:?}: nothing written");
        inputs.settings.lock().unwrap().show_names = true;
        view.snapshot_at = None;
        assert_eq!(view.refresh(start), Refresh::Go, "{kind:?}");
        assert!(lit(view.compose(start)) > 0, "{kind:?}: and back");
    }
}

/// Whether this computer has an encoder the views can use.
fn encodes() -> bool {
    gstreamer::init().is_ok() && encoder::available(VideoFormat::Auto)
}

fn serve(views: &Arc<CompositeViews>) -> Server {
    Server::start(
        bind("127.0.0.1:0".parse().unwrap()).unwrap(),
        Arc::clone(views) as Arc<dyn Directory>,
        RestreamAccess::default(),
        Options::default(),
    )
    .unwrap()
}

/// DESCRIBE, SETUP over the connection and PLAY: the session and the SDP.
async fn play(client: &mut Client, server: &Server, path: &str) -> (String, String) {
    let base = uri(server, path);
    let describe = client.request("DESCRIBE", &base, &[]).await;
    assert_eq!(describe.status, 200, "{describe:?}");
    let sdp = String::from_utf8(describe.body.clone()).unwrap();
    let setup = client
        .request(
            "SETUP",
            &format!("{base}/trackID=0"),
            &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")],
        )
        .await;
    assert_eq!(setup.status, 200, "{setup:?}");
    let session = setup.session();
    let play = client
        .request("PLAY", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(play.status, 200);
    (session, sdp)
}

/// `count` RTP packets of the view (channel 0).
async fn packets(client: &mut Client, count: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while out.len() < count {
        let (channel, packet) = client
            .frame(Duration::from_secs(10))
            .await
            .expect("RTP within 10 s");
        if channel == 0 {
            out.push(packet);
        }
    }
    out
}

fn assert_composite_sdp(sdp: &str) {
    assert!(
        sdp.contains("a=rtpmap:96 VP8/90000") || sdp.contains("a=rtpmap:96 H264/90000"),
        "{sdp}"
    );
    if sdp.contains("H264") {
        assert!(sdp.contains("sprop-parameter-sets="), "{sdp}");
    }
    assert!(sdp.contains("a=control:trackID=0"), "{sdp}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_runs_only_while_watched() {
    if !encodes() {
        eprintln!("skipped: no encoder a composite view can use");
        return;
    }
    let inputs = inputs(vec![camera("front"), camera("yard")], None);
    let views = views_of(
        &inputs,
        Arc::new(SharedActivity::default()),
        &[
            stream("stitched", ViewKind::Stitched),
            stream("other", ViewKind::Stitched),
        ],
    );
    let server = serve(&views);
    // Nothing at all before a player asks.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(views.counters().idle());
    assert_eq!(views.running(), 0);
    assert_eq!(
        views.counters().own_decoder_starts.load(Ordering::SeqCst),
        0
    );
    let stitched = views.view("stitched").unwrap();
    assert_eq!(stitched.encoder(), None);
    assert_eq!(stitched.state(), ViewState::Ready);

    let mut client = Client::connect(&server).await;
    let (session, sdp) = play(&mut client, &server, "/views/stitched").await;
    assert_composite_sdp(&sdp);
    assert!(sdp.contains("s=Stitched View"), "{sdp}");
    let rtp = packets(&mut client, 5).await;
    let (_, pt, _, _, ssrc) = depacketize::header(&rtp[0]);
    assert_eq!(pt, 96);
    assert!(
        rtp.iter().all(|p| depacketize::header(p).4 == ssrc),
        "one SSRC"
    );
    assert_eq!(views.running(), 1, "only the watched view runs");
    assert_eq!(views.clients(), 1);
    let counters = Arc::clone(views.counters());
    until("two tiles and one encoder", || {
        counters.tiles.load(Ordering::SeqCst) == 2
            && counters.encoders.load(Ordering::SeqCst) == 1
            && counters.views.load(Ordering::SeqCst) == 1
    })
    .await;
    assert!(stitched.encoder().is_some(), "the status names the encoder");
    assert_eq!(stitched.state(), ViewState::Running);
    assert_eq!(views.view("other").unwrap().state(), ViewState::Ready);

    let base = uri(&server, "/views/stitched");
    let teardown = client
        .request("TEARDOWN", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(teardown.status, 200);
    until("the view stopped", || {
        counters.idle() && views.running() == 0
    })
    .await;
    assert_eq!(stitched.encoder(), None);
    // A player coming back starts it again.
    let mut again = Client::connect(&server).await;
    let (_, sdp) = play(&mut again, &server, "/views/stitched").await;
    assert_composite_sdp(&sdp);
    assert!(!packets(&mut again, 1).await.is_empty());
    drop(again);
    until("the view stopped again", || {
        counters.idle() && views.running() == 0
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_motion_view_shows_an_idle_slate_then_follows_the_events() {
    use crate::events::{EventHub, NewEvent};
    use tokio_util::sync::CancellationToken;
    if !encodes() {
        eprintln!("skipped: no encoder a composite view can use");
        return;
    }
    let yard = camera("yard");
    let inputs = inputs(vec![camera("front"), yard.clone()], None);
    let activity = Arc::new(SharedActivity::default());
    let db = crate::db::connection::open_in_memory().unwrap();
    let hub = EventHub::new(Arc::new(std::sync::Mutex::new(db)));
    let stop = CancellationToken::new();
    tokio::spawn(crate::restream::activity::follow(
        hub.subscribe(),
        Arc::clone(&activity),
        stop.clone(),
    ));
    let views = views_of(
        &inputs,
        Arc::clone(&activity),
        &[stream("motion", ViewKind::Motion)],
    );
    let server = serve(&views);
    let mut client = Client::connect(&server).await;
    let (_, sdp) = play(&mut client, &server, "/views/motion").await;
    assert_composite_sdp(&sdp);
    assert!(sdp.contains("s=Motion View"), "{sdp}");
    // The idle slate streams with no camera opened at all.
    assert!(!packets(&mut client, 3).await.is_empty());
    let counters = Arc::clone(views.counters());
    assert_eq!(counters.tiles.load(Ordering::SeqCst), 0);
    assert_eq!(inputs.opened.load(Ordering::SeqCst), 0);
    // An object is not motion.
    let object = hub.start(NewEvent::new(
        Some(yard.id.clone()),
        EventKind::Object,
        EventSource::Plugin,
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(counters.tiles.load(Ordering::SeqCst), 0);
    hub.end(object.id);
    // Motion brings the camera in...
    let motion = hub.start(NewEvent::new(
        Some(yard.id.clone()),
        EventKind::Motion,
        EventSource::Builtin,
    ));
    until("the camera with motion is shown", || {
        counters.tiles.load(Ordering::SeqCst) == 1
    })
    .await;
    // ...and its end, after the window (1 s), takes it out again.
    hub.end(motion.id);
    until("the camera without motion is hidden", || {
        counters.tiles.load(Ordering::SeqCst) == 0
    })
    .await;
    // The stream went on all along.
    assert!(!packets(&mut client, 3).await.is_empty());
    drop(client);
    until("the view stopped", || {
        counters.idle() && views.running() == 0
    })
    .await;
    stop.cancel();
}

/// Whether this computer can make and decode the test cameras' H.264.
fn media_available() -> bool {
    gstreamer::init().is_ok()
        && [
            "videotestsrc",
            "x264enc",
            "h264parse",
            "matroskamux",
            "matroskademux",
            "decodebin",
            "videoconvert",
            "videoscale",
            "videorate",
        ]
        .iter()
        .all(|name| gstreamer::ElementFactory::find(name).is_some())
        && ["avdec_h264", "openh264dec"]
            .iter()
            .any(|name| gstreamer::ElementFactory::find(name).is_some())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stitched_view_decodes_cameras_from_their_shared_connections() {
    if !encodes() || !media_available() {
        eprintln!("skipped: this computer cannot make, decode or encode the test video");
        return;
    }
    let first = crate::streams::testing::CameraFile::new(750);
    let second = crate::streams::testing::CameraFile::new(750);
    let hubs = StreamHubs::default();
    let inputs = inputs(
        vec![first.camera.clone(), second.camera.clone()],
        Some(hubs.clone()),
    );
    let views = views_of(
        &inputs,
        Arc::new(SharedActivity::default()),
        &[
            stream("stitched", ViewKind::Stitched),
            stream("other", ViewKind::Stitched),
        ],
    );
    let server = serve(&views);
    assert_eq!(hubs.open_count(), 0, "nothing opened before a player asks");
    let mut client = Client::connect(&server).await;
    let (session, sdp) = play(&mut client, &server, "/views/stitched").await;
    assert_composite_sdp(&sdp);
    let counters = Arc::clone(views.counters());
    // No desktop decodes these cameras: after the grace, each tile decodes
    // its camera from the one shared connection.
    until("both tiles decode", || {
        counters.own_decoders.load(Ordering::SeqCst) == 2
    })
    .await;
    assert_eq!(hubs.open_count(), 2, "one connection per camera");
    assert_eq!(inputs.opened.load(Ordering::SeqCst), 2);
    assert!(!packets(&mut client, 20).await.is_empty());
    let base = uri(&server, "/views/stitched");
    client
        .request("TEARDOWN", &base, &[("Session", session.as_str())])
        .await;
    until("the view stopped", || {
        counters.idle() && views.running() == 0
    })
    .await;
    // The tiles' subscriptions are gone (the camera connections linger as
    // they do for any viewer).
    let subscribers = || -> usize {
        hubs.summary()
            .iter()
            .filter(|(id, _)| *id == first.camera.id || *id == second.camera.id)
            .map(|(_, count)| *count)
            .sum()
    };
    until("the tiles unsubscribed", || subscribers() == 0).await;
}

#[test]
fn tile_decoders_start_one_at_a_time() {
    let inputs = inputs(vec![camera("a"), camera("b"), camera("c")], None);
    let activity = Arc::new(SharedActivity::default());
    let mut view = compositor(ViewKind::Stitched, &inputs, &activity);
    let start = Instant::now();
    view.compose(start);
    let due = start + tiles::SHARED_GRACE;
    view.compose(due);
    view.compose(due);
    assert_eq!(inputs.opened.load(Ordering::SeqCst), 1);
    view.compose(due + DECODER_START_EVERY);
    assert_eq!(inputs.opened.load(Ordering::SeqCst), 2);
}

/// H.265 to the player: encoded, described with its parameter sets and sent.
/// The encoder is a stand-in only tests use; the views take hardware ones.
#[test]
fn an_h265_view_is_described_and_sent_as_h265() {
    let stand_in = crate::streams::transcode::Encoder {
        factory: "x265enc",
        label: "Test",
    };
    let ready = gstreamer::init().is_ok()
        && ["x265enc", "h265parse"]
            .iter()
            .all(|name| gstreamer::ElementFactory::find(name).is_some());
    if !ready {
        eprintln!("skipped: no H.265 test encoder");
        return;
    }
    let choice = Choice::HardwareH265(stand_in);
    let mut pipeline = EncoderPipeline::start(choice, 320, 180, 10).unwrap();
    let fanout = Fanout::with_linger(Duration::from_secs(5));
    assert!(fanout.start());
    let mut output = Output::new(Arc::clone(&fanout), choice);
    let mut picture = vec![16u8; 320 * 180];
    picture.extend(vec![128u8; 320 * 180 / 2]);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut index = 0usize;
    while !output.described && Instant::now() < deadline {
        picture[index % (320 * 180)] = 235;
        index += 97;
        pipeline.push(&picture);
        for frame in pipeline.pull() {
            let sent = output.description(&frame.data);
            if frame.keyframe {
                let Codec::H265 { parameter_sets } = &sent.tracks[0].codec else {
                    panic!("not H.265: {:?}", sent.tracks[0].codec);
                };
                let mut kinds: Vec<u8> = parameter_sets
                    .iter()
                    .map(|set| (set[0] >> 1) & 0x3f)
                    .collect();
                kinds.sort_unstable();
                assert_eq!(kinds, [32, 33, 34], "VPS, SPS and PPS");
            }
            output.send(&frame);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(output.described, "no H.265 keyframe within 15 s");
}

#[test]
fn another_video_format_starts_the_view_again() {
    let inputs = inputs(vec![camera("front")], None);
    let activity = Arc::new(SharedActivity::default());
    let mut compositor = inputs.compositor(ViewKind::Stitched, &activity, Geometry::default());
    let now = Instant::now();
    let mut first = inputs.snapshot().unwrap();
    compositor.geometry = Geometry::of(&first.settings);
    first.settings.codec = VideoFormat::Vp8;
    compositor.accept(first, now);
    assert_eq!(compositor.format(), VideoFormat::Vp8);
    assert_eq!(
        compositor.refresh(now + SNAPSHOT_EVERY),
        Refresh::Restart,
        "the settings say automatic now"
    );
}

/// Two streams of one kind at once: changing or removing one never touches
/// the other's players.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_stream_changes_or_goes_and_the_other_plays_on() {
    if !encodes() {
        eprintln!("skipped: no encoder a composite view can use");
        return;
    }
    let cameras = vec![camera("front"), camera("yard"), camera("gate")];
    let inputs = inputs(cameras.clone(), None);
    let one = CombinedStream {
        view: CompositeConfig {
            cameras: Some(vec![cameras[0].id.clone()]),
            ..settings()
        },
        ..stream("one", ViewKind::Stitched)
    };
    let two = stream("two", ViewKind::Stitched);
    let activity = Arc::new(SharedActivity::default());
    let views = views_of(&inputs, activity, &[one.clone(), two.clone()]);
    let server = serve(&views);
    let mut first = Client::connect(&server).await;
    play(&mut first, &server, "/views/one").await;
    let mut second = Client::connect(&server).await;
    play(&mut second, &server, "/views/two").await;
    let counters = Arc::clone(views.counters());
    let tiles = |n: usize| counters.tiles.load(Ordering::SeqCst) == n;
    until("one camera and three", || tiles(4)).await;

    // Other cameras reach the running stream; its player stays.
    let kept = views.view("one").unwrap();
    let mut wider = one.clone();
    wider.view.cameras = Some(vec![cameras[0].id.clone(), cameras[1].id.clone()]);
    assert!(views.sync(&[wider.clone(), two.clone()]).is_empty());
    until("two cameras and three", || tiles(5)).await;
    assert!(Arc::ptr_eq(&kept, &views.view("one").unwrap()));
    assert!(!packets(&mut first, 3).await.is_empty());

    // Another login starts it anew: whoever watched must ask again.
    let mut private = wider.clone();
    private.access.mode = crate::restream::streams::LoginMode::None;
    assert_eq!(views.sync(&[private, two.clone()]).len(), 1);
    assert!(first.closed_within(Duration::from_secs(5)).await);
    assert_eq!(kept.fanout().clients(), 0);
    assert!(
        kept.describe().await.is_err(),
        "nothing new from the old one"
    );

    // Gone: its address leads nowhere, and the other plays on.
    assert!(views.sync(std::slice::from_ref(&two)).is_empty());
    let mut late = Client::connect(&server).await;
    let missing = late
        .request("DESCRIBE", &uri(&server, "/views/one"), &[])
        .await;
    assert_eq!(missing.status, 404);
    until("only the other's cameras", || tiles(3)).await;
    assert!(!packets(&mut second, 3).await.is_empty());
    assert_eq!(views.clients(), 1);
}

#[test]
fn a_stream_loads_before_it_is_ready_and_again_for_another_format() {
    let inputs = inputs(vec![camera("front")], None) as Arc<dyn ViewInputs>;
    let views = CompositeViews::new(inputs, Arc::new(SharedActivity::default()));
    let mut one = stream("one", ViewKind::Smart);
    let to_load = views.sync(std::slice::from_ref(&one));
    let view = views.view("one").unwrap();
    assert_eq!(view.state(), ViewState::Loading);
    to_load.iter().for_each(|view| view.load());
    assert_ne!(view.state(), ViewState::Loading);
    one.view.fps = 5;
    if encodes() {
        assert!(views.sync(std::slice::from_ref(&one)).is_empty());
        one.view.codec = VideoFormat::Vp8;
        assert_eq!(views.sync(std::slice::from_ref(&one)).len(), 1);
        assert_eq!(view.state(), ViewState::Loading);
    }
}

/// Which picture of a [`crate::streams::testing::CameraFile::one_keyframe`]
/// camera a tile shows, from where its ball is: comparing the pictures
/// themselves says that two differ, not by how much time. The path crosses
/// itself, so of the places as near, the one closest to `about` is meant.
fn ball_moment(tile: &Tile, about: f64) -> f64 {
    let picture = tile.picture().expect("a picture");
    let (mut sum, mut across, mut down) = (0f64, 0f64, 0f64);
    for y in (0..480).step_by(4) {
        for x in (0..640).step_by(4) {
            let light = f64::from(picture.pixel(x, y).unwrap().y.saturating_sub(40));
            sum += light;
            across += light * f64::from(x) / 2.0;
            down += light * f64::from(y) / 2.0;
        }
    }
    let (across, down) = (across / sum, down / sum);
    // `videotestsrc`'s path of a ball of radius 20 in 320 × 240.
    let place = |turn: f64, room: f64| 20.0 + 0.5 * (1.0 + turn.sin()) * (room - 40.0);
    let turn = std::f64::consts::TAU / 200.0;
    let away = |frame: f64| {
        (place(turn * frame, 320.0) - across)
            .hypot(place(turn * std::f64::consts::SQRT_2 * frame, 240.0) - down)
    };
    let nearest = (0..750)
        .map(|n| away(f64::from(n)))
        .fold(f64::MAX, f64::min);
    (0..750)
        .map(f64::from)
        .filter(|n| away(*n) <= nearest + 2.0)
        .min_by(|a, b| (a - about).abs().total_cmp(&(b - about).abs()))
        .unwrap()
}

/// A camera shown large: its small stream at once, then its main stream,
/// without a gap and never a picture of the past, though the main stream's
/// last keyframe is seconds back; then the small one again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_shown_large_changes_to_its_main_stream_unseen() {
    use crate::restream::config::EnlargedStream;
    use crate::streams::testing::CameraFile;
    if !media_available() {
        eprintln!("skipped: x264enc is not installed");
        return;
    }
    let main = CameraFile::one_keyframe_sized(750, 1280, 960);
    let sub = CameraFile::one_keyframe_sized(750, 320, 240);
    let mut camera = main.camera.clone();
    camera.sub_url = Some(sub.camera.url.clone());
    let hubs = StreamHubs::default();
    let recorder = SubscriberPolicy::recorder;
    let _main_open = hubs.subscribe(&camera, recorder(), None).unwrap();
    let mut small = camera.clone();
    small.url = sub.camera.url.clone();
    let _sub_open = hubs.subscribe(&small, recorder(), None).unwrap();
    let inputs = inputs(vec![camera.clone()], Some(hubs));
    let counters = Arc::new(Counters::default());
    let tile = |at| {
        let inputs = Arc::clone(&inputs) as Arc<dyn ViewInputs>;
        Tile::new(camera.clone(), inputs, Arc::clone(&counters), 25, at)
    };
    let cell = Rect::new(0, 0, 640, 480);
    let start = Instant::now();
    // `usual` shows the small stream all along, to compare with.
    let (mut shown, mut usual) = (tile(start), tile(start));
    let tick = |ms| tokio::time::sleep(Duration::from_millis(ms));
    // More than a second after its only keyframe, the small stream moves too.
    while start.elapsed() < Duration::from_secs(5) {
        let now = Instant::now();
        shown.poll(cell, None, now, true);
        usual.poll(cell, None, now, true);
        tick(20).await;
    }
    let before = usual.picture().unwrap().bytes().to_vec();
    tick(400).await;
    usual.poll(cell, None, Instant::now(), true);
    assert!(usual.picture().unwrap().bytes() != before, "it goes on");
    // Set to the main stream while large.
    let large = Some(EnlargedStream::Main);
    let asked = Instant::now();
    let (mut changed, mut seen) = (None, Vec::new());
    while asked.elapsed() < Duration::from_secs(6) {
        let now = Instant::now();
        shown.poll(cell, large, now, true);
        usual.poll(cell, None, now, true);
        if shown.on_main() && changed.is_none() {
            changed = Some(asked.elapsed());
        }
        assert!(
            changed.is_none() || shown.on_main(),
            "it stays on the main stream"
        );
        // Pictures played since the cameras started, 25 a second.
        let about = start.elapsed().as_secs_f64() * 25.0;
        let moments = (ball_moment(&shown, about), ball_moment(&usual, about));
        seen.push((asked.elapsed(), moments.0, moments.1));
        tick(20).await;
    }
    let changed = changed.expect("the main stream is shown");
    let apart = |(_, a, b): &(Duration, f64, f64)| (a - b) * 40.0;
    let most = seen.iter().map(apart).fold(f64::MIN, f64::max);
    let least = seen.iter().map(apart).fold(f64::MAX, f64::min);
    let back = seen
        .windows(2)
        .map(|w| w[0].1 - w[1].1)
        .fold(0f64, f64::max)
        * 40.0;
    eprintln!("on the main stream after {changed:?}, {least:.0} to {most:.0} ms from the small one, {back:.0} ms back");
    for (at, a, b) in seen.iter().step_by(12) {
        eprintln!("  {at:.2?}: shown {a}, small {b}");
    }
    assert!(changed < Duration::from_secs(4), "{changed:?}");
    assert!(
        least > -200.0 && most < 200.0,
        "a picture of another moment"
    );
    assert!(back <= 80.0, "time goes back at the change: {back} ms");
    assert_eq!(counters.own_decoders.load(Ordering::SeqCst), 3);
    // Set to the small stream, or small again: no main stream.
    for not_main in [Some(EnlargedStream::Sub), None] {
        shown.poll(cell, not_main, Instant::now(), true);
        assert!(!shown.on_main() && shown.picture().is_some());
        assert_eq!(counters.own_decoders.load(Ordering::SeqCst), 2);
        shown.poll(cell, large, Instant::now(), true);
    }
}

/// Diagnostics: a stream names the combined streams showing it, also while
/// they take the pictures the video wall decodes already.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_stream_names_the_combined_streams_showing_it() {
    use crate::restream::config::EnlargedStream;
    use crate::streams::diagnostics::with_combined;
    use crate::streams::testing::CameraFile;
    if !media_available() {
        eprintln!("skipped: x264enc is not installed");
        return;
    }
    let main = CameraFile::one_keyframe_sized(750, 1280, 960);
    let sub = CameraFile::one_keyframe_sized(750, 320, 240);
    let mut camera = main.camera.clone();
    camera.sub_url = Some(sub.camera.url.clone());
    let hubs = StreamHubs::default();
    let mut small = camera.clone();
    small.url = sub.camera.url.clone();
    let _recorded = hubs.subscribe(&small, SubscriberPolicy::recorder(), None);
    let inputs = inputs(vec![camera.clone()], Some(hubs.clone()));
    {
        let mut settings = inputs.settings.lock().unwrap();
        (settings.width, settings.height) = (1280, 720);
        settings.enlarged = EnlargedStream::Main;
        settings.inactivity_secs = 60;
    }
    let activity = Arc::new(SharedActivity::default());
    let mut view = compositor(ViewKind::Smart, &inputs, &activity);
    let counters = Arc::clone(&view.counters);
    // What each row says: the stream, `restreamed`, `relayed`, who shows it.
    let said = |stream: &str| {
        let mut rows = hubs.diagnostics(std::slice::from_ref(&camera));
        with_combined(&mut rows, &counters.uses());
        let row = rows.into_iter().find(|row| row.stream == stream).unwrap();
        let combined: Vec<_> = row.combined.iter().map(|c| (c.kind, c.pictures)).collect();
        (row.restreamed, row.relayed, combined)
    };
    let mut watch = |what: &str, publish: Option<&decoded::Publisher>, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "never: {what}");
            view.compose(Instant::now());
            if let Some(publisher) = publish {
                publisher.publish(&grey(320, 240));
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    };
    assert_eq!(said("sub"), (false, false, vec![]));
    let own = (true, false, vec![("smart", "own")]);
    watch("it decodes the small stream", None, &|| said("sub") == own);
    assert_eq!(said("main"), (false, false, vec![]));
    // An RTSP player on the camera's own address too.
    let player = hubs.subscribe(&small, SubscriberPolicy::restream(), None);
    assert_eq!(said("sub"), (true, true, vec![("smart", "own")]));
    drop(player);

    // The video wall opens and decodes the small stream.
    let channel = hubs.decoded_candidates(&small).pop().unwrap();
    let wall = decoded::Publisher::new(channel, &gstreamer::Pipeline::new());
    let shared = (false, false, vec![("smart", "shared")]);
    watch("it takes the wall's pictures", Some(&wall), &|| {
        said("sub") == shared
    });
    assert_eq!(said("main"), (false, false, vec![]));

    // Shown large: the main stream as well.
    activity.observe(&notice(1, &camera.id, EventKind::Motion, EventPhase::Start));
    watch("it decodes the main stream too", Some(&wall), &|| {
        said("main") == own && said("sub") == shared
    });

    drop(view);
    assert!(counters.uses().is_empty(), "gone with the drawing");
}

/// A grey picture.
fn grey(width: usize, height: usize) -> gstreamer::Sample {
    gstreamer::init().unwrap();
    let caps = format!("video/x-raw,format=NV12,width={width},height={height},framerate=25/1");
    gstreamer::Sample::builder()
        .buffer(&gstreamer::Buffer::from_slice(vec![
            128u8;
            width * height * 3 / 2
        ]))
        .caps(&caps.parse().unwrap())
        .build()
}
