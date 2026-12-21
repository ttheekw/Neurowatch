use super::*;
use crate::config::{AppConfig, ExportsConfig};
use nw_core::camera::{CameraConfig, WatermarkMode};
use serde_json::json;

fn watermark() -> Watermark {
    Watermark {
        camera_name: "Front Door".into(),
        site_name: "Warehouse".into(),
        user: "alice".into(),
        // 2026-12-09 10:00:00 UTC.
        made_ms: 1_796_810_400_000,
        made: Made::Export,
        position: Position::TopRight,
        opacity: 100,
    }
}

fn utc(_: time::OffsetDateTime) -> Option<time::UtcOffset> {
    Some(time::UtcOffset::UTC)
}

fn nine_hours_ahead(_: time::OffsetDateTime) -> Option<time::UtcOffset> {
    time::UtcOffset::from_hms(9, 0, 0).ok()
}

fn half_hours_behind(_: time::OffsetDateTime) -> Option<time::UtcOffset> {
    time::UtcOffset::from_hms(-3, -30, 0).ok()
}

// --- settings ---------------------------------------------------------------

#[test]
fn an_older_config_reads_with_the_watermark_off_and_writes_back_unchanged() {
    // Written before the watermark existed: no `watermark` anywhere.
    let old = json!({"keep_days": 30});
    let exports: ExportsConfig = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(exports.watermark, WatermarkConfig::default());
    assert!(!exports.watermark.enabled);
    assert_eq!(
        serde_json::to_value(&exports).unwrap(),
        old,
        "written as read"
    );

    let mut whole = serde_json::to_value(AppConfig::default()).unwrap();
    assert!(
        whole.get("exports").is_none(),
        "a default config has no exports section: {whole}"
    );
    whole["exports"] = json!({"keep_days": 7});
    let config: AppConfig = serde_json::from_value(whole.clone()).unwrap();
    assert_eq!(serde_json::to_value(&config).unwrap(), whole);
}

#[test]
fn the_watermark_setting_round_trips_and_defaults_its_missing_fields() {
    let on: WatermarkConfig = serde_json::from_value(json!({"enabled": true})).unwrap();
    assert_eq!(
        on,
        WatermarkConfig {
            enabled: true,
            position: Position::TopRight,
            opacity: DEFAULT_OPACITY,
        }
    );
    let set = WatermarkConfig {
        enabled: true,
        position: Position::BottomLeft,
        opacity: 40,
    };
    let text = serde_json::to_value(&set).unwrap();
    assert_eq!(
        text,
        json!({"enabled": true, "position": "bottom-left", "opacity": 40})
    );
    assert_eq!(
        serde_json::from_value::<WatermarkConfig>(text).unwrap(),
        set
    );
    assert!(serde_json::from_value::<WatermarkConfig>(json!({"position": "middle"})).is_err());
    for position in Position::ALL {
        assert_eq!(Position::from_id(position.id()), Some(position));
        assert_eq!(
            serde_json::to_value(position).unwrap(),
            json!(position.id())
        );
    }
}

#[test]
fn config_set_changes_only_what_it_names_and_refuses_bad_values() {
    let current = WatermarkConfig::default();
    let next = WatermarkConfig::changed(&current, &json!({"enabled": true})).unwrap();
    assert!(next.enabled && next.position == current.position && next.opacity == 80);
    let next = WatermarkConfig::changed(&next, &json!({"position": "bottom-right", "opacity": 10}))
        .unwrap();
    assert_eq!(next.position, Position::BottomRight);
    assert_eq!(next.opacity, 10);
    assert!(next.enabled, "kept");
    for (bad, words) in [
        (json!({"enabled": "yes"}), "true or false"),
        (json!({"position": "centre"}), "top-left"),
        (json!({"opacity": 9}), "10 to 100"),
        (json!({"opacity": 101}), "10 to 100"),
        (json!({"opacity": 50.5}), "10 to 100"),
        (json!({"colour": "red"}), "unknown watermark setting"),
        (json!(true), "must be an object"),
    ] {
        let error = WatermarkConfig::changed(&current, &bad)
            .unwrap_err()
            .to_string();
        assert!(error.contains(words), "{bad}: {error}");
    }
    // Through the exports section, as `config.set` sends it.
    let exports = ExportsConfig::default();
    let next = ExportsConfig::changed(
        &exports,
        &json!({"watermark": {"enabled": true, "position": "top-left"}}),
    )
    .unwrap();
    assert!(next.watermark.enabled);
    assert_eq!(next.keep_days, 0);
    assert!(ExportsConfig::changed(&exports, &json!({"watermark": {"opacity": 0}})).is_err());
    assert_eq!(
        ExportsConfig::changed(&exports, &json!({"keep_days": 3}))
            .unwrap()
            .watermark,
        WatermarkConfig::default(),
        "a client that does not know the watermark leaves it alone"
    );
}

#[test]
fn a_camera_follows_the_recorder_unless_it_chooses_itself() {
    let mut config = AppConfig {
        site_name: "Warehouse".into(),
        ..AppConfig::default()
    };
    for (id, mode) in [
        ("inherit", WatermarkMode::Inherit),
        ("on", WatermarkMode::On),
        ("off", WatermarkMode::Off),
    ] {
        let mut camera = CameraConfig::new(format!("Cam {id}"), "rtsp://example.invalid/s");
        camera.id = id.into();
        camera.watermark = mode;
        config.cameras.push(camera);
    }
    let made = |config: &AppConfig, id: &str| {
        for_camera(config, id, "alice", 5, Made::Export).map(|w| w.camera_name)
    };
    // Off for the recorder (the default).
    assert_eq!(made(&config, "inherit"), None);
    assert_eq!(made(&config, "on").as_deref(), Some("Cam on"));
    assert_eq!(made(&config, "off"), None);
    // On for the recorder.
    config.exports.watermark.enabled = true;
    config.exports.watermark.position = Position::BottomLeft;
    let inherit = for_camera(&config, "inherit", "alice", 5, Made::Snapshot).unwrap();
    assert_eq!(
        inherit,
        Watermark {
            camera_name: "Cam inherit".into(),
            site_name: "Warehouse".into(),
            user: "alice".into(),
            made_ms: 5,
            made: Made::Snapshot,
            position: Position::BottomLeft,
            opacity: DEFAULT_OPACITY,
        }
    );
    assert!(made(&config, "on").is_some());
    assert_eq!(made(&config, "off"), None, "a camera set to off stays off");
    // Recordings of a camera removed since: the recorder's setting, under
    // its id. A camera held over the edition's limit: its own choice.
    assert_eq!(made(&config, "missing").as_deref(), Some("missing"));
    let held = config.cameras.remove(2);
    config.cameras_over_limit.push(held);
    assert_eq!(made(&config, "off"), None, "held over the limit, still off");
    config.exports.watermark.enabled = false;
    assert_eq!(made(&config, "missing"), None);
    config.exports.watermark.enabled = true;
    // A hand-edited opacity out of range is held to the range.
    config.exports.watermark.opacity = 0;
    assert_eq!(
        for_camera(&config, "on", "alice", 5, Made::Export)
            .unwrap()
            .opacity,
        MIN_OPACITY
    );
}

#[test]
fn the_user_is_the_one_the_server_named_else_the_local_user() {
    assert_eq!(user_of(&json!({(USER_PARAM): "alice"})), "alice");
    assert_eq!(user_of(&json!({})), LOCAL_USER);
    assert_eq!(user_of(&json!({(USER_PARAM): "  "})), LOCAL_USER);
    assert_eq!(user_of(&json!({(USER_PARAM): 7})), LOCAL_USER);
}

// --- text -------------------------------------------------------------------

#[test]
fn the_lines_name_the_camera_the_picture_time_the_site_and_who_exported() {
    let mark = watermark();
    // A picture recorded 2 min 5.6 s after the export time.
    let picture_ms = mark.made_ms + 125_600;
    assert_eq!(
        mark.lines_at(picture_ms, utc),
        [
            "Front Door | 2026-12-09 10:02:05 +00:00".to_owned(),
            "Warehouse | exported 2026-12-09 10:00 +00:00 by alice".to_owned(),
        ]
    );
    // Local time, with its offset, so the time is never ambiguous.
    assert_eq!(
        mark.lines_at(picture_ms, nine_hours_ahead)[0],
        "Front Door | 2026-12-09 19:02:05 +09:00"
    );
    assert_eq!(
        mark.lines_at(picture_ms, half_hours_behind)[1],
        "Warehouse | exported 2026-12-09 06:30 -03:30 by alice"
    );
    let snapshot = Watermark {
        made: Made::Snapshot,
        site_name: String::new(),
        ..mark
    };
    assert_eq!(
        snapshot.lines_at(snapshot.made_ms, utc)[1],
        "snapshot 2026-12-09 10:00 +00:00 by alice",
        "no site name: no empty field"
    );
}

#[test]
fn names_are_folded_to_the_font_cut_and_never_empty() {
    assert_eq!(field("Café Süd", "x"), "Cafe Sud");
    assert_eq!(field("門口", "x"), "??");
    assert_eq!(field(" \t\n", "camera"), "camera");
    assert_eq!(field("line\nbreak", "x"), "linebreak");
    let long = "a".repeat(80);
    let cut = field(&long, "x");
    assert_eq!(cut.chars().count(), MAX_FIELD_CHARS);
    assert!(cut.ends_with(".."));
    assert_eq!(shorten("abc", 3), "abc");
    assert_eq!(shorten("abcdef", 5), "abc..");
    let mark = Watermark {
        camera_name: String::new(),
        user: String::new(),
        ..watermark()
    };
    let [first, second] = mark.lines_at(0, utc);
    assert!(first.starts_with("camera | 1970-01-01 00:00:00"), "{first}");
    assert!(second.ends_with(&format!("by {LOCAL_USER}")), "{second}");
}

// --- layout and drawing -------------------------------------------------------

fn lines() -> Vec<String> {
    watermark().lines_at(watermark().made_ms, utc).to_vec()
}

#[test]
fn the_box_sits_in_the_chosen_corner_inside_the_picture() {
    for (width, height) in [(1920, 1080), (1280, 720), (640, 360), (352, 240)] {
        for position in Position::ALL {
            let overlay = layout(&lines(), width, height, position).unwrap();
            assert!(overlay.x + overlay.width <= width, "{width}x{height}");
            assert!(overlay.y + overlay.height <= height, "{width}x{height}");
            assert_eq!(overlay.x % 2, 0);
            assert_eq!(overlay.y % 2, 0);
            let (middle_x, middle_y) = (
                overlay.x + overlay.width / 2,
                overlay.y + overlay.height / 2,
            );
            assert_eq!(middle_x < width / 2, position.left(), "{position:?}");
            assert_eq!(middle_y < height / 2, position.top(), "{position:?}");
            assert!(overlay.text.iter().any(|&t| t), "some text drawn");
            assert!(overlay.text.iter().any(|&t| !t), "some background");
        }
    }
    // Larger pictures get larger text.
    let small = layout(&lines(), 640, 360, Position::TopLeft).unwrap();
    let large = layout(&lines(), 1920, 1080, Position::TopLeft).unwrap();
    assert!(large.height > small.height * 3 / 2);
    // About 1/30 of the height or less.
    assert!(large.height <= 1080 / 10, "{}", large.height);
}

#[test]
fn a_line_too_long_for_the_picture_is_cut_and_a_tiny_picture_is_refused() {
    let long = vec!["x".repeat(300), "short".into()];
    let overlay = layout(&long, 640, 360, Position::TopLeft).unwrap();
    assert!(overlay.width <= 640 - 2 * 8);
    // A small picture: the parts of a line go on lines of their own.
    let small = layout(&lines(), 176, 144, Position::TopLeft).unwrap();
    assert_eq!(small.height, (4 * LINE_HEIGHT - 2 + 2 * PADDING));
    assert!(small.width <= 176 - 2 * 4);
    assert!(layout(&lines(), 40, 30, Position::TopLeft).is_none());
    assert!(layout(&lines(), 640, 12, Position::TopLeft).is_none());
}

/// A real I420 picture from `videotestsrc` in one grey.
fn grey_picture(width: u32, height: u32) -> (gstreamer::Buffer, VideoInfo) {
    gstreamer::init().unwrap();
    let pipeline = crate::pipeline::builder::build(&format!(
        "videotestsrc num-buffers=1 pattern=solid-color foreground-color=0xff808080 ! \
         video/x-raw,format=I420,width={width},height={height} ! appsink name=out sync=false"
    ))
    .unwrap();
    let sink = pipeline
        .by_name("out")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    pipeline.set_state(gstreamer::State::Playing).unwrap();
    let sample = sink
        .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
        .unwrap();
    pipeline.set_state(gstreamer::State::Null).unwrap();
    let info = VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
    (sample.buffer().unwrap().copy(), info)
}

#[test]
fn a_real_picture_gets_the_watermark_in_its_corner_and_nothing_else_changes() {
    // The expected text is read again here: no zone change in between.
    let _zone = crate::local_time::testing::steady_blocking();
    let (mut buffer, info) = grey_picture(640, 360);
    let before = buffer.map_readable().unwrap().to_vec();
    let mut stamper = Stamper::new(watermark());
    stamper
        .stamp(buffer.make_mut(), &info, watermark().made_ms)
        .unwrap();
    let after = buffer.map_readable().unwrap().to_vec();
    let overlay = layout(
        &watermark().lines(watermark().made_ms),
        640,
        360,
        Position::TopRight,
    )
    .unwrap();
    let frame = gstreamer_video::VideoFrame::from_buffer_readable(buffer, &info).unwrap();
    let stride = frame.plane_stride()[0] as usize;
    let luma = frame.plane_data(0).unwrap();
    let base = before[0];
    let inside = |x: u32, y: u32| {
        x >= overlay.x
            && x < overlay.x + overlay.width
            && y >= overlay.y
            && y < overlay.y + overlay.height
    };
    let (mut bright, mut dark, mut outside_changed) = (0, 0, 0);
    for y in 0..360 {
        for x in 0..640 {
            let value = luma[y as usize * stride + x as usize];
            if inside(x, y) {
                if value > base + 60 {
                    bright += 1;
                } else if value < base - 30 {
                    dark += 1;
                }
            } else if value != base {
                outside_changed += 1;
            }
        }
    }
    assert!(bright > 200, "text drawn: {bright}");
    assert!(dark > 1000, "background drawn: {dark}");
    assert_eq!(outside_changed, 0, "the rest of the picture is untouched");
    assert_ne!(before, after);
    // The same picture size and second: the layout is reused.
    assert!(stamper.cached.is_some());
}

#[test]
fn a_picture_it_cannot_draw_on_is_refused() {
    gstreamer::init().unwrap();
    let info = VideoInfo::builder(VideoFormat::Rgb, 640, 360)
        .build()
        .unwrap();
    let mut buffer = gstreamer::Buffer::with_size(info.size()).unwrap();
    assert!(Stamper::new(watermark())
        .stamp(buffer.make_mut(), &info, 0)
        .is_err());
    let info = VideoInfo::builder(VideoFormat::I420, 32, 16)
        .build()
        .unwrap();
    let mut buffer = gstreamer::Buffer::with_size(info.size()).unwrap();
    assert!(
        Stamper::new(watermark())
            .stamp(buffer.make_mut(), &info, 0)
            .is_err(),
        "too small"
    );
}

#[test]
fn a_snapshot_jpeg_comes_back_watermarked_in_its_corner() {
    // The expected text is read again here: no zone change in between.
    let _zone = crate::local_time::testing::steady_blocking();
    let grey = image::RgbImage::from_pixel(640, 360, image::Rgb([90, 140, 90]));
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 75)
        .encode_image(&grey)
        .unwrap();
    let mark = Watermark {
        position: Position::BottomLeft,
        ..watermark()
    };
    let stamped = stamp_jpeg(&jpeg, &mark, mark.made_ms, 128 * 1024).unwrap();
    assert!(stamped.starts_with(&[0xFF, 0xD8]));
    let picture = image::load_from_memory(&stamped).unwrap().to_rgb8();
    assert_eq!(picture.dimensions(), (640, 360));
    let overlay = layout(&mark.lines(mark.made_ms), 640, 360, Position::BottomLeft).unwrap();
    let luminance = |x: u32, y: u32| {
        let p = picture.get_pixel(x, y).0;
        (u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])) / 3
    };
    let mut bright = 0;
    for y in overlay.y..overlay.y + overlay.height {
        for x in overlay.x..overlay.x + overlay.width {
            bright += u32::from(luminance(x, y) > 200);
        }
    }
    assert!(bright > 100, "white text in the corner: {bright}");
    // Far from the corner: as before (JPEG tolerance).
    for (x, y) in [(600, 20), (320, 100), (630, 350)] {
        let p = picture.get_pixel(x, y).0;
        assert!(
            p.iter()
                .zip([90, 140, 90])
                .all(|(a, b)| (i32::from(*a) - b).abs() <= 6),
            "({x},{y}) = {p:?}"
        );
    }
    assert!(stamp_jpeg(b"not a jpeg", &mark, 0, 128 * 1024).is_err());
    assert!(
        stamp_jpeg(&jpeg, &mark, 0, 100).is_err(),
        "never larger than allowed"
    );
}

// --- exports ------------------------------------------------------------------

#[test]
fn pictures_get_their_own_recorded_time_or_the_latest_one_before_plus_the_gap() {
    let walls = Walls::default();
    let ms = gstreamer::ClockTime::from_mseconds;
    walls.note(ms(0), 1_000_000_000);
    walls.note(ms(40), 1_000_040_000);
    walls.note(ms(80), 1_000_080_000);
    assert_eq!(walls.take(ms(0)), Some(1_000_000));
    // A time between two noted ones: the earlier one plus the difference.
    assert_eq!(walls.take(ms(60)), Some(1_000_060));
    assert_eq!(walls.take(ms(80)), Some(1_000_080));
    // Taken: forgotten. Nothing before the first noted time.
    assert_eq!(walls.take(ms(10)), None);
    let empty = Walls::default();
    assert_eq!(empty.take(ms(10)), None);
}

#[test]
fn an_export_passes_only_if_every_picture_was_watermarked() {
    let tally = Tally::default();
    assert!(tally.check().is_err(), "none at all");
    tally.stamped.store(10, Ordering::Relaxed);
    assert_eq!(tally.check(), Ok(10));
    tally.failed.store(1, Ordering::Relaxed);
    assert!(tally
        .check()
        .unwrap_err()
        .contains("could not be watermarked"));
}

#[test]
fn encoders_are_the_hardware_ones_in_order_and_never_a_software_one() {
    let all = |_: &str| true;
    assert_eq!(pick_encoder(all, &[], all).as_deref(), Some("vah264enc"));
    assert_eq!(
        pick_encoder(all, &[], |factory| factory == "nvh264enc").as_deref(),
        Some("nvh264enc"),
        "one that fails its trial is passed over"
    );
    let software = |factory: &str| matches!(factory, "x264enc" | "openh264enc" | "avenc_h264");
    assert_eq!(pick_encoder(software, &[], all), None);
    assert_eq!(pick_encoder(all, &[], |_| false), None);
    assert_eq!(
        encoder_chain("vah264enc"),
        "vah264enc name=export_enc ! h264parse"
    );
    assert_eq!(
        video_chain("h264parse", &encoder_chain("nvh264enc")),
        "h264parse ! decodebin ! videoconvert ! \
         capsfilter name=export_watermark caps=video/x-raw,format=I420 ! videoconvert ! \
         nvh264enc name=export_enc ! h264parse"
    );
}

#[test]
fn further_media_foundation_encoders_come_only_after_every_listed_one_failed() {
    let names = |list: &[&str]| list.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    // GStreamer's names: the first is `mfh264enc` (listed), further ones
    // `mfh264device<N>enc`, found in device order (the CPU encoder last).
    let registered = names(&[
        "mfh264device10enc",
        "x264enc",
        "openh264enc",
        "avenc_h264",
        "mfh264enc",
        "mfh265device1enc",
        "mfh264devicexenc",
        "mfh264device+1enc",
        "mfh264device1enc2",
        "mfh264deviceenc",
        "mfh264device2enc",
        "mfh264device1enc",
        "mfh264device2enc",
    ]);
    let further = further_media_foundation(registered);
    assert_eq!(
        further,
        names(&["mfh264device1enc", "mfh264device2enc", "mfh264device10enc"]),
        "only further Media Foundation H.264 encoders, in device order, once each"
    );

    let all = |_: &str| true;
    // A listed encoder that works always wins: the further ones are not tried.
    let tried = std::cell::RefCell::new(Vec::new());
    let chosen = pick_encoder(all, &further, |factory| {
        tried.borrow_mut().push(factory.to_owned());
        factory == "v4l2h264enc"
    });
    assert_eq!(chosen.as_deref(), Some("v4l2h264enc"));
    assert!(
        tried.borrow().iter().all(|f| !further.contains(f)),
        "{:?}",
        tried.borrow()
    );
    // Every listed one fails: the further ones, in order, first working one.
    tried.borrow_mut().clear();
    let chosen = pick_encoder(all, &further, |factory| {
        tried.borrow_mut().push(factory.to_owned());
        factory == "mfh264device2enc"
    });
    assert_eq!(chosen.as_deref(), Some("mfh264device2enc"));
    let listed: Vec<String> = crate::streams::transcode::ENCODERS
        .iter()
        .map(|e| e.factory.to_owned())
        .collect();
    let mut expected = listed.clone();
    expected.extend(names(&["mfh264device1enc", "mfh264device2enc"]));
    assert_eq!(
        *tried.borrow(),
        expected,
        "listed first, then the further ones"
    );
    // None listed installed (a computer without hardware encoders).
    assert_eq!(
        pick_encoder(|_| false, &further, |f| f == "mfh264device10enc").as_deref(),
        Some("mfh264device10enc")
    );
    // Nothing works: refused.
    assert_eq!(pick_encoder(all, &further, |_| false), None);
    assert_eq!(pick_encoder(|_| false, &[], all), None);

    // The other users of the shared list (privacy masks, USB recording, the
    // browser transcode) never get a further Media Foundation encoder.
    let mut failed = Vec::new();
    while let Some(factory) = crate::streams::privacy::next_encoder(all, &failed) {
        assert!(media_foundation_device(factory).is_none(), "{factory}");
        failed.push(factory);
    }
    assert_eq!(failed, listed);
    assert!(crate::streams::transcode::ENCODERS
        .iter()
        .all(|e| media_foundation_device(e.factory).is_none()));
}

#[test]
fn without_a_working_encoder_a_watermarked_export_is_refused() {
    gstreamer::init().unwrap();
    let installed = crate::streams::transcode::ENCODERS
        .iter()
        .any(|e| gstreamer::ElementFactory::find(e.factory).is_some())
        || !further_media_foundation(
            gstreamer::Registry::get()
                .features(gstreamer::ElementFactory::static_type())
                .into_iter()
                .map(|feature| feature.name().to_string()),
        )
        .is_empty();
    if installed {
        eprintln!("skipping: this computer has a hardware H.264 encoder");
        return;
    }
    let error = Burn::prepare(watermark()).unwrap_err();
    assert_eq!(error, NO_ENCODER);
    assert!(error.contains("nothing was exported"));
}

#[test]
fn encoder_settings_apply_only_what_the_element_has() {
    gstreamer::init().unwrap();
    // `identity` has none of the settings: nothing happens, nothing fails.
    let element = gstreamer::ElementFactory::make("identity").build().unwrap();
    configure_encoder(&element, 1920, 1080);
}

// --- real exports ---------------------------------------------------------------
//
// A whole export of a real recording, with and without the watermark, decoded
// again and compared picture by picture. A test computer has no hardware
// H.264 encoder, so these use FFmpeg's MPEG-4 encoder (`avenc_mpeg4`) in its
// place: only the encoder differs from a real watermarked export. They are
// skipped where `avdec_h264`, `h264parse` or `avenc_mpeg4` is missing.
//
// The recording: `NW_WATERMARK_SOURCE` (a Matroska H.264 file, as the
// recorder writes them) when set, else the 0.2.1 recording kept with the
// tests. `NW_WATERMARK_KEEP` (a folder): the exported files are copied there.

const TEST_ENCODER: &str = "avenc_mpeg4 name=export_enc bitrate=8000000";

fn can_transcode() -> bool {
    gstreamer::init().unwrap();
    let missing: Vec<&str> = [
        "avdec_h264",
        "h264parse",
        "avenc_mpeg4",
        "avdec_mpeg4",
        "mp4mux",
    ]
    .into_iter()
    .filter(|name| gstreamer::ElementFactory::find(name).is_none())
    .collect();
    if !missing.is_empty() {
        eprintln!("skipping: {missing:?} not installed");
    }
    missing.is_empty()
}

/// The recording to export and the time (ms) its file starts.
fn real_recording() -> (String, i64) {
    if let Ok(path) = std::env::var("NW_WATERMARK_SOURCE") {
        return (path, 1_796_122_529_066);
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../../tests/core/fixtures/v0.2.1/rec/cam0/2026-12-01/cam0_1796122529066_0_00000.mkv",
    );
    (path.to_string_lossy().into_owned(), 1_796_122_529_066)
}

/// Every picture of an MP4, as grey levels: (width, height, pictures).
fn decoded(path: &std::path::Path) -> (u32, u32, Vec<Vec<u8>>) {
    let pipeline = crate::pipeline::builder::build(&format!(
        "filesrc location=\"{}\" ! qtdemux ! decodebin ! videoconvert ! \
         video/x-raw,format=GRAY8 ! appsink name=out sync=false",
        crate::pipeline::builder::gst_quote(&path.to_string_lossy())
    ))
    .unwrap();
    let sink = pipeline
        .by_name("out")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    pipeline.set_state(gstreamer::State::Playing).unwrap();
    let (mut width, mut height, mut pictures) = (0, 0, Vec::new());
    while let Some(sample) = sink.try_pull_sample(gstreamer::ClockTime::from_seconds(10)) {
        let info = VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
        let frame = gstreamer_video::VideoFrame::from_buffer_readable(
            sample.buffer_owned().unwrap(),
            &info,
        )
        .unwrap();
        (width, height) = (info.width(), info.height());
        let stride = frame.plane_stride()[0] as usize;
        let data = frame.plane_data(0).unwrap();
        let mut tight = Vec::with_capacity((width * height) as usize);
        for row in 0..height as usize {
            tight.extend_from_slice(&data[row * stride..row * stride + width as usize]);
        }
        pictures.push(tight);
    }
    pipeline.set_state(gstreamer::State::Null).unwrap();
    (width, height, pictures)
}

fn keep(path: &std::path::Path, name: &str) {
    if let Ok(folder) = std::env::var("NW_WATERMARK_KEEP") {
        std::fs::copy(path, std::path::Path::new(&folder).join(name)).unwrap();
    }
}

/// Mean difference of two pictures inside and outside `overlay`, and the
/// largest single difference outside it.
fn differences(a: &[u8], b: &[u8], width: u32, overlay: &Overlay) -> (f64, f64, u8) {
    let (mut inside, mut inside_n, mut outside, mut outside_n, mut worst) =
        (0u64, 0u64, 0u64, 0u64, 0u8);
    for (index, (x, y)) in a.iter().zip(b).enumerate() {
        let (px, py) = (index as u32 % width, index as u32 / width);
        let difference = x.abs_diff(*y);
        if px >= overlay.x
            && px < overlay.x + overlay.width
            && py >= overlay.y
            && py < overlay.y + overlay.height
        {
            inside += u64::from(difference);
            inside_n += 1;
        } else {
            outside += u64::from(difference);
            outside_n += 1;
            worst = worst.max(difference);
        }
    }
    (
        inside as f64 / inside_n.max(1) as f64,
        outside as f64 / outside_n.max(1) as f64,
        worst,
    )
}

#[test]
fn a_real_recording_exports_with_the_watermark_in_every_picture_and_nothing_else_changed() {
    // The expected text is read again here: no zone change in between.
    let _zone = crate::local_time::testing::steady_blocking();
    if !can_transcode() {
        return;
    }
    let (source, start_ms) = real_recording();
    let segment = crate::playback::session::PlaybackSegment {
        path: source,
        start_ts: start_ms,
        end_ts: start_ms + 60_000,
    };
    let (from, to) = (start_ms + 2_000, start_ms + 6_000);
    let out = |name: &str| {
        std::env::temp_dir().join(format!(
            "nw-wm-{name}-{}.mp4",
            uuid::Uuid::new_v4().simple()
        ))
    };
    let (plain_path, marked_path) = (out("plain"), out("marked"));
    let never = std::sync::atomic::AtomicBool::new(false);
    let plain = crate::export::remux::remux_with(
        std::slice::from_ref(&segment),
        from,
        to,
        &plain_path,
        None,
        &never,
        &mut |_| {},
    )
    .unwrap();
    let mark = Watermark {
        position: Position::BottomRight,
        ..watermark()
    };
    let burn = Burn::with_encoder(mark.clone(), TEST_ENCODER);
    let marked = crate::export::remux::remux_with(
        std::slice::from_ref(&segment),
        from,
        to,
        &marked_path,
        Some(&burn),
        &never,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(marked.frames, plain.frames);
    assert_eq!(marked.first_ms, plain.first_ms);
    keep(&plain_path, "plain.mp4");
    keep(&marked_path, "watermarked.mp4");

    let (width, height, plain_pictures) = decoded(&plain_path);
    let (marked_width, marked_height, marked_pictures) = decoded(&marked_path);
    assert_eq!((marked_width, marked_height), (width, height));
    assert_eq!(marked_pictures.len(), plain_pictures.len());
    assert_eq!(plain_pictures.len() as u64, plain.frames);
    let overlay = layout(
        &mark.lines(plain.first_ms),
        width,
        height,
        Position::BottomRight,
    )
    .unwrap();
    let (mut least_inside, mut most_outside, mut worst_outside) = (f64::MAX, 0.0_f64, 0u8);
    for (a, b) in plain_pictures.iter().zip(&marked_pictures) {
        let (inside, outside, worst) = differences(a, b, width, &overlay);
        least_inside = least_inside.min(inside);
        most_outside = most_outside.max(outside);
        worst_outside = worst_outside.max(worst);
    }
    println!(
        "{width}x{height}, {} pictures; box {}x{} at ({}, {}); mean difference inside the box: \
         at least {least_inside:.1}; outside: at most {most_outside:.2} (largest single {worst_outside})",
        plain_pictures.len(),
        overlay.width,
        overlay.height,
        overlay.x,
        overlay.y
    );
    assert!(
        least_inside > 20.0,
        "every picture is watermarked: {least_inside}"
    );
    assert!(
        most_outside < 3.0,
        "the rest is the recording: {most_outside}"
    );
    for path in [plain_path, marked_path] {
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_real_timelapse_is_watermarked_too() {
    // The expected text is read again here: no zone change in between.
    let _zone = crate::local_time::testing::steady_blocking();
    if !can_transcode() {
        return;
    }
    let (source, start_ms) = real_recording();
    let segment = crate::playback::session::PlaybackSegment {
        path: source,
        start_ts: start_ms,
        end_ts: start_ms + 60_000,
    };
    let options = crate::export::TimelapseOptions {
        interval_sec: 2,
        fps: 5,
    };
    let output = std::env::temp_dir().join(format!(
        "nw-wm-timelapse-{}.mp4",
        uuid::Uuid::new_v4().simple()
    ));
    let lapse = |output: &std::path::Path, burn: Option<&Burn>| {
        crate::export::remux::remux_timelapse_with(
            std::slice::from_ref(&segment),
            start_ms,
            start_ms + 20_000,
            output,
            options,
            burn,
            &std::sync::atomic::AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap()
    };
    // The same timelapse without the watermark picks the pictures to compare with.
    let plain = output.with_extension("plain.mp4");
    let expected = lapse(&plain, None).frames;
    keep(&plain, "plain-timelapse.mp4");
    std::fs::remove_file(&plain).unwrap();
    assert!(expected > 1, "the recording gives a timelapse: {expected}");
    let burn = Burn::with_encoder(watermark(), TEST_ENCODER);
    let summary = lapse(&output, Some(&burn));
    assert_eq!(summary.frames, expected);
    keep(&output, "watermarked-timelapse.mp4");
    let (width, height, pictures) = decoded(&output);
    assert_eq!(pictures.len() as u64, expected);
    let overlay = layout(
        &watermark().lines(summary.first_ms),
        width,
        height,
        Position::TopRight,
    )
    .unwrap();
    for picture in &pictures {
        let bright = (overlay.y..overlay.y + overlay.height)
            .flat_map(|y| (overlay.x..overlay.x + overlay.width).map(move |x| (x, y)))
            .filter(|(x, y)| picture[(y * width + x) as usize] > 200)
            .count();
        assert!(bright > 20, "text in every picture: {bright}");
    }
    std::fs::remove_file(output).unwrap();
}

#[test]
fn an_export_whose_encoder_fails_leaves_no_unwatermarked_clip() {
    if !can_transcode() {
        return;
    }
    let (source, start_ms) = real_recording();
    let segment = crate::playback::session::PlaybackSegment {
        path: source,
        start_ts: start_ms,
        end_ts: start_ms + 60_000,
    };
    let output = std::env::temp_dir().join(format!(
        "nw-wm-broken-{}.mp4",
        uuid::Uuid::new_v4().simple()
    ));
    // An "encoder" that turns pictures into nothing an MP4 can hold.
    let burn = Burn::with_encoder(watermark(), "jpegenc name=export_enc ! image/png");
    let result = crate::export::remux::remux_with(
        std::slice::from_ref(&segment),
        start_ms,
        start_ms + 2_000,
        &output,
        Some(&burn),
        &std::sync::atomic::AtomicBool::new(false),
        &mut |_| {},
    );
    assert!(result.is_err(), "{result:?}");
    let _ = std::fs::remove_file(output);
}

/// The watermark is drawn before the export is signed: the manifest's
/// checksum is that of the watermarked clip, the manifest says what the
/// watermark names, and one changed byte of the clip is found.
#[test]
fn a_signed_watermarked_export_verifies_and_one_changed_byte_is_found() {
    // The expected text is read again here: no zone change in between.
    let _zone = crate::local_time::testing::steady_blocking();
    use crate::export::signing::{self, SignatureStatus, Verdict};
    use std::sync::atomic::{AtomicBool, AtomicU32};
    if !can_transcode() {
        return;
    }
    let (source, start_ms) = real_recording();
    let segment = crate::playback::session::PlaybackSegment {
        path: source,
        start_ts: start_ms,
        end_ts: start_ms + 60_000,
    };
    let dir = std::env::temp_dir().join(format!("nw-wm-signed-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("Front_Door.mp4");
    let key_path = dir.join("export-signing.key");
    let job = crate::export::Job {
        id: "job".into(),
        camera_id: "cam0".into(),
        start_ms: start_ms + 2_000,
        end_ms: start_ms + 5_000,
        path: path.clone(),
        created_ms: 0,
        timelapse: None,
        burn: Some(Burn::with_encoder(watermark(), TEST_ENCODER)),
        cancel: AtomicBool::new(false),
        progress: AtomicU32::new(0),
        state: Mutex::new(crate::export::JobState::Running),
        history: None,
        drawing_result: Mutex::new(None),
        signing: Some(crate::export::Signing {
            key: Some(key_path.clone()),
            recorder_name: "Warehouse".into(),
            camera_name: "Front Door".into(),
        }),
    };
    crate::export::run(&job, std::slice::from_ref(&segment));
    let status = job.status();
    assert_eq!(status.state, "done", "{:?}", status.error);
    assert!(status.watermarked);
    assert!(
        matches!(status.signature, Some(SignatureStatus::Signed { .. })),
        "{:?}",
        status.signature
    );
    keep(&path, "signed-watermarked.mp4");
    for file in [
        path.clone(),
        signing::manifest_path(&path),
        dir.join("Front_Door.manifest.sig"),
    ] {
        // Under their own names, so the export can be checked as it is.
        keep(&file, file.file_name().unwrap().to_str().unwrap());
    }

    // The signed file is the watermarked one: text in every picture.
    let (width, height, pictures) = decoded(&path);
    assert!(!pictures.is_empty());
    let overlay = layout(
        &watermark().lines(status.first_ms.unwrap()),
        width,
        height,
        Position::TopRight,
    )
    .unwrap();
    for picture in &pictures {
        let bright = (overlay.y..overlay.y + overlay.height)
            .flat_map(|y| (overlay.x..overlay.x + overlay.width).map(move |x| (x, y)))
            .filter(|(x, y)| picture[(y * width + x) as usize] > 200)
            .count();
        assert!(bright > 20, "text in every picture: {bright}");
    }

    let key = signing::load_key(&key_path)
        .unwrap()
        .unwrap()
        .verifying_key();
    let checked = signing::verify(&path, Some(&key));
    assert_eq!(checked.status, Verdict::Valid, "{}", checked.detail);
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(signing::manifest_path(&path)).unwrap()).unwrap();
    assert_eq!(
        manifest["watermark"],
        json!({"opacity": 100, "position": "top-right", "user": "alice"})
    );
    assert!(
        signing::describe(&checked).contains("Watermark: drawn into the pictures, naming alice")
    );

    let mut bytes = std::fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    std::fs::write(&path, bytes).unwrap();
    let changed = signing::verify(&path, Some(&key));
    assert_eq!(changed.status, Verdict::Modified, "{}", changed.detail);
    assert!(changed
        .files
        .iter()
        .any(|file| file.name == "Front_Door.mp4" && file.state == "changed"));
    std::fs::remove_dir_all(dir).unwrap();
}

/// An export without the watermark has no `watermark` in its manifest and
/// says nothing of one: exports made as before stay as before.
#[test]
fn an_unwatermarked_manifest_has_no_watermark_field() {
    let dir = std::env::temp_dir().join(format!("nw-wm-plain-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let clip = dir.join("clip.mp4");
    std::fs::write(&clip, b"clip").unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
    let mut facts = crate::export::signing::ExportFacts {
        camera_id: "cam".into(),
        camera_name: "Gate".into(),
        recorder_name: "Site".into(),
        timelapse: None,
        requested_start_ms: 1_000,
        requested_end_ms: 2_000,
        first_ms: 1_000,
        last_ms: 1_960,
        exported_at_ms: 3_000,
        watermark: None,
    };
    let plain =
        crate::export::signing::manifest(&key.verifying_key(), &facts, std::slice::from_ref(&clip))
            .unwrap();
    assert!(plain.get("watermark").is_none(), "{plain}");
    facts.watermark = Some(crate::export::signing::WatermarkFacts {
        user: "local user".into(),
        position: "bottom-left".into(),
        opacity: 40,
    });
    let marked =
        crate::export::signing::manifest(&key.verifying_key(), &facts, std::slice::from_ref(&clip))
            .unwrap();
    assert_eq!(
        marked["watermark"],
        json!({"opacity": 40, "position": "bottom-left", "user": "local user"})
    );
    let mut without = marked.clone();
    without.as_object_mut().unwrap().remove("watermark");
    assert_eq!(without, plain, "nothing else differs");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Odd picture sizes (a camera's own odd stream, a crop) are drawn inside
/// every plane, the rest of the picture is left as it was, and the decoder's
/// picture is only read: the watermark goes into a copy.
#[test]
fn odd_sized_pictures_are_watermarked_in_a_copy_and_only_in_the_box() {
    // The expected text is read again here: no zone change in between.
    let _zone = crate::local_time::testing::steady_blocking();
    for (width, height) in [(321, 241), (1279, 719), (1920, 1081), (642, 362)] {
        let (buffer, info) = grey_picture(width, height);
        let original = buffer.map_readable().unwrap().to_vec();
        let mut stamper = Stamper::new(watermark());
        let stamped = stamper
            .stamped_copy(&buffer, &info, watermark().made_ms)
            .unwrap();
        assert_eq!(
            buffer.map_readable().unwrap().as_slice(),
            original.as_slice(),
            "{width}x{height}: the decoder's picture is untouched"
        );
        let overlay = layout(
            &watermark().lines(watermark().made_ms),
            width,
            height,
            Position::TopRight,
        )
        .unwrap();
        assert!(overlay.x + overlay.width <= width && overlay.y + overlay.height <= height);
        let before = gstreamer_video::VideoFrame::from_buffer_readable(buffer, &info).unwrap();
        let after = gstreamer_video::VideoFrame::from_buffer_readable(stamped, &info).unwrap();
        let mut changed_inside = 0;
        for plane in 0..3u32 {
            let (scale_x, scale_y) = if plane == 0 { (1, 1) } else { (2, 2) };
            let stride = before.plane_stride()[plane as usize] as usize;
            let (a, b) = (
                before.plane_data(plane).unwrap(),
                after.plane_data(plane).unwrap(),
            );
            let plane_width = width.div_ceil(scale_x);
            let plane_height = height.div_ceil(scale_y);
            for y in 0..plane_height {
                for x in 0..plane_width {
                    let at = y as usize * stride + x as usize;
                    let inside = x * scale_x + scale_x > overlay.x
                        && x * scale_x < overlay.x + overlay.width
                        && y * scale_y + scale_y > overlay.y
                        && y * scale_y < overlay.y + overlay.height;
                    if inside {
                        changed_inside += usize::from(a[at] != b[at]);
                    } else {
                        assert_eq!(a[at], b[at], "{width}x{height} plane {plane} at {x},{y}");
                    }
                }
            }
        }
        assert!(changed_inside > 1000, "{width}x{height}: {changed_inside}");
    }
}

/// A list of pictures reaching the watermark probe is dropped and counted,
/// never passed on; single pictures after it are watermarked. (In an export
/// the capsfilter before the probe passes pictures one by one; the probe is
/// put on the source's own pad here, where a list arrives as a list.)
#[test]
fn a_list_of_pictures_is_never_passed_on_unwatermarked() {
    use gstreamer_app::{AppSink, AppSrc};
    gstreamer::init().unwrap();
    let pipeline = crate::pipeline::builder::build(&format!(
        "appsrc name=src format=time caps=video/x-raw,format=I420,width=640,height=360,framerate=25/1 ! \
         capsfilter name={POINT} caps=video/x-raw,format=I420 ! appsink name=out sync=false"
    ))
    .unwrap();
    let walls = Arc::new(Walls::default());
    let tally = Arc::new(Tally::default());
    let pad = pipeline.by_name("src").unwrap().static_pad("src").unwrap();
    install(&pad, watermark(), Arc::clone(&walls), Arc::clone(&tally));
    let src = pipeline
        .by_name("src")
        .unwrap()
        .downcast::<AppSrc>()
        .unwrap();
    let sink = pipeline
        .by_name("out")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    pipeline.set_state(gstreamer::State::Playing).unwrap();
    let picture = |at: u64| {
        let (mut buffer, _) = grey_picture(640, 360);
        buffer
            .make_mut()
            .set_pts(gstreamer::ClockTime::from_mseconds(at));
        walls.note(
            gstreamer::ClockTime::from_mseconds(at),
            watermark().made_ms * 1000,
        );
        buffer
    };
    let mut list = gstreamer::BufferList::new();
    list.get_mut().unwrap().add(picture(0));
    let _ = src.push_buffer_list(list);
    src.push_buffer(picture(40)).unwrap();
    src.end_of_stream().unwrap();
    let mut passed = Vec::new();
    while let Some(sample) = sink.try_pull_sample(gstreamer::ClockTime::from_seconds(5)) {
        passed.push(sample.buffer().unwrap().pts());
    }
    pipeline.set_state(gstreamer::State::Null).unwrap();
    assert_eq!(passed, [Some(gstreamer::ClockTime::from_mseconds(40))]);
    assert_eq!(tally.failed.load(Ordering::Relaxed), 1);
    assert_eq!(tally.stamped.load(Ordering::Relaxed), 1);
    assert!(tally.check().is_err(), "the export fails");
}

/// The watermark's times follow the recorder's time zone setting.
#[test]
fn the_watermark_follows_the_time_zone_setting() {
    let _zone = crate::local_time::testing::change_blocking();
    let mark = watermark();
    crate::local_time::set_zone(Some("Asia/Tokyo")).unwrap();
    assert_eq!(
        mark.lines(mark.made_ms),
        [
            "Front Door | 2026-12-09 19:00:00 +09:00".to_owned(),
            "Warehouse | exported 2026-12-09 19:00 +09:00 by alice".to_owned(),
        ]
    );
    crate::local_time::set_zone(Some("Australia/Lord_Howe")).unwrap();
    assert_eq!(
        mark.lines(mark.made_ms)[0],
        "Front Door | 2026-12-09 21:00:00 +11:00"
    );
    // In its winter: half an hour less.
    assert_eq!(
        mark.lines(mark.made_ms - 182 * 86_400_000)[0],
        "Front Door | 2026-06-10 20:30:00 +10:30"
    );
}

/// Each picture shows the offset from UTC in force at its own recorded time:
/// a clip across a daylight saving change shows both.
#[test]
fn each_picture_shows_the_utc_offset_of_its_own_time() {
    // A zone that moves from +01:00 to +02:00 at 2026-03-29 01:00 UTC.
    let change = time::OffsetDateTime::from_unix_timestamp(1_774_746_000).unwrap();
    let zone = move |at: time::OffsetDateTime| {
        time::UtcOffset::from_hms(if at < change { 1 } else { 2 }, 0, 0).ok()
    };
    let mark = Watermark {
        made_ms: (change.unix_timestamp() + 3_600) * 1000,
        ..watermark()
    };
    let before = (change.unix_timestamp() - 1) * 1000;
    let after = change.unix_timestamp() * 1000;
    assert_eq!(
        mark.lines_at(before, zone)[0],
        "Front Door | 2026-03-29 01:59:59 +01:00"
    );
    assert_eq!(
        mark.lines_at(after, zone)[0],
        "Front Door | 2026-03-29 03:00:00 +02:00"
    );
    assert_eq!(
        mark.lines_at(after, zone)[1],
        "Warehouse | exported 2026-03-29 04:00 +02:00 by alice"
    );
    // Without a known zone: UTC, said as +00:00.
    assert!(mark.lines_at(after, |_| None)[0].ends_with("01:00:00 +00:00"));
}
