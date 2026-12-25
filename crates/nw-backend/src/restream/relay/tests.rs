//! The relay's packetizing on hand-made units (no camera, no plugins), and
//! a camera stream restreamed end to end from its shared connection
//! (skipped where this computer cannot make test video).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use nw_core::camera::CameraConfig;
use tokio::sync::broadcast;

use super::*;
use crate::restream::config::RestreamAccess;
use crate::restream::rtp::depacketize;
use crate::restream::server::{bind, Options, Server};
use crate::restream::source::BatchKind;
use crate::streams::StreamHubs;

const SPS: [u8; 4] = [0x67, 0x42, 0x00, 0x1e];
const PPS: [u8; 3] = [0x68, 0xce, 0x3c];
const AUD: [u8; 2] = [0x09, 0xf0];
const IDR: [u8; 3] = [0x65, 0x88, 0x84];
const SLICE: [u8; 3] = [0x41, 0x9a, 0x02];

fn avcc() -> Vec<u8> {
    let mut data = vec![1, 0x42, 0x00, 0x1e, 0xff, 0xe1, 0, SPS.len() as u8];
    data.extend_from_slice(&SPS);
    data.extend_from_slice(&[1, 0, PPS.len() as u8]);
    data.extend_from_slice(&PPS);
    data
}

fn h264_caps() -> gstreamer::Caps {
    gstreamer::init().unwrap();
    gstreamer::Caps::builder("video/x-h264")
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("width", 640i32)
        .field("height", 360i32)
        .field("codec_data", gstreamer::Buffer::from_slice(avcc()))
        .build()
}

const VPS5: [u8; 3] = [0x40, 0x01, 0x0c];
const SPS5: [u8; 3] = [0x42, 0x01, 0x01];
const PPS5: [u8; 3] = [0x44, 0x01, 0xc0];

fn h265_caps() -> gstreamer::Caps {
    gstreamer::init().unwrap();
    let mut hvcc = vec![1; 21];
    hvcc.push(0x0f);
    hvcc.push(3);
    for (kind, nal) in [(32u8, &VPS5), (33, &SPS5), (34, &PPS5)] {
        hvcc.extend_from_slice(&[0x80 | kind, 0, 1, 0, nal.len() as u8]);
        hvcc.extend_from_slice(nal);
    }
    gstreamer::Caps::builder("video/x-h265")
        .field("stream-format", "hvc1")
        .field("alignment", "au")
        .field("codec_data", gstreamer::Buffer::from_slice(hvcc))
        .build()
}

fn aac_caps() -> gstreamer::Caps {
    gstreamer::init().unwrap();
    gstreamer::Caps::builder("audio/mpeg")
        .field("mpegversion", 4i32)
        .field("stream-format", "raw")
        .field("rate", 16_000i32)
        .field("channels", 1i32)
        .field(
            "codec_data",
            gstreamer::Buffer::from_slice(vec![0x14u8, 0x08]),
        )
        .build()
}

fn prefixed(nals: &[&[u8]]) -> Vec<u8> {
    nals.iter()
        .flat_map(|nal| {
            let mut unit = (nal.len() as u32).to_be_bytes().to_vec();
            unit.extend_from_slice(nal);
            unit
        })
        .collect()
}

fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
    nals.iter()
        .flat_map(|nal| [&[0u8, 0, 0, 1][..], *nal].concat())
        .collect()
}

fn unit(media: Media, caps: &gstreamer::Caps, data: &[u8], key: bool, ms: u64) -> SharedUnit {
    let mut buffer = gstreamer::Buffer::from_slice(data.to_vec());
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.set_pts(gstreamer::ClockTime::from_mseconds(ms));
        if !key {
            buffer.set_flags(gstreamer::BufferFlags::DELTA_UNIT);
        }
    }
    SharedUnit {
        media,
        buffer,
        caps: caps.clone(),
        arrived_us: 1_700_000_000_000_000 + (ms as i64) * 1000,
        frame: None,
    }
}

fn delivered(unit: SharedUnit) -> Delivery<SharedUnit> {
    Delivery::Unit {
        unit,
        after_gap: false,
    }
}

/// The RTP batches a client received so far.
fn rtp(receiver: &mut broadcast::Receiver<Arc<Batch>>) -> Vec<Arc<Batch>> {
    let mut batches = Vec::new();
    while let Ok(batch) = receiver.try_recv() {
        if batch.kind == BatchKind::Rtp {
            batches.push(batch);
        }
    }
    batches
}

#[test]
fn h264_units_are_described_and_forwarded_without_reencoding() {
    let caps = h264_caps();
    let fanout = Fanout::new();
    let mut client = fanout.attach();
    let mut relay = Relay::new(Arc::clone(&fanout));
    let now = Instant::now();
    // A picture before the first keyframe is of no use.
    let early = prefixed(&[&AUD, &SLICE]);
    assert_eq!(
        relay.on_delivery(delivered(unit(Media::Video, &caps, &early, false, 0)), now),
        Step::Go
    );
    let key = prefixed(&[&AUD, &IDR]);
    relay.on_delivery(delivered(unit(Media::Video, &caps, &key, true, 40)), now);
    assert!(fanout.description().is_none(), "waits to learn about sound");
    relay.poll(now, Some(false));
    let description = fanout
        .description()
        .expect("described: the camera has no sound");
    assert_eq!(description.tracks.len(), 1);
    assert_eq!(
        description.tracks[0].codec,
        Codec::H264 {
            parameter_sets: vec![SPS.to_vec(), PPS.to_vec()]
        }
    );
    assert_eq!(description.tracks[0].payload_type, 96);
    let delta = prefixed(&[&AUD, &SLICE]);
    relay.on_delivery(delivered(unit(Media::Video, &caps, &delta, false, 80)), now);

    let batches = rtp(&mut client.receiver);
    assert_eq!(batches.len(), 2);
    let annexb = AnnexB::from_caps(&caps).unwrap();
    assert!(batches[0].keyframe && !batches[1].keyframe);
    assert_eq!(
        depacketize::h264(&batches[0].packets),
        annexb.convert(&key, true).unwrap(),
        "the camera's own bytes, with its parameter sets before the keyframe"
    );
    assert_eq!(
        depacketize::h264(&batches[1].packets),
        annexb.convert(&delta, false).unwrap()
    );
    let (_, _, _, first_ts, ssrc) = depacketize::header(&batches[0].packets[0]);
    let (_, _, _, second_ts, _) = depacketize::header(&batches[1].packets[0]);
    assert_eq!(second_ts.wrapping_sub(first_ts), 3600, "40 ms at 90 kHz");
    assert_eq!(ssrc, description.tracks[0].ssrc);
    // A player starting now gets the keyframe first.
    assert!(fanout.gop()[0].keyframe);
}

#[test]
fn aac_sound_gets_a_track_of_its_own() {
    let (video, audio) = (h264_caps(), aac_caps());
    let fanout = Fanout::new();
    let mut client = fanout.attach();
    let mut relay = Relay::new(Arc::clone(&fanout));
    let now = Instant::now();
    relay.on_delivery(
        delivered(unit(Media::Audio, &audio, &[0x21; 50], false, 0)),
        now,
    );
    let key = prefixed(&[&IDR]);
    relay.on_delivery(delivered(unit(Media::Video, &video, &key, true, 0)), now);
    relay.poll(now, None);
    let description = fanout
        .description()
        .expect("described once the sound is known");
    assert_eq!(description.tracks.len(), 2);
    assert_eq!(
        description.tracks[1].codec,
        Codec::Aac {
            config: vec![0x14, 0x08],
            rate: 16_000,
            channels: 1
        }
    );
    assert_eq!(description.tracks[1].payload_type, 97);
    let sdp = crate::restream::sdp::build(&description, "cam", 1);
    assert!(sdp.contains("MPEG4-GENERIC/16000/1"), "{sdp}");
    relay.on_delivery(
        delivered(unit(Media::Audio, &audio, &[0x21; 100], false, 64)),
        now,
    );
    let batches = rtp(&mut client.receiver);
    let sound: Vec<&Arc<Batch>> = batches.iter().filter(|b| b.track == 1).collect();
    assert_eq!(sound.len(), 1);
    let packet = &sound[0].packets[0];
    assert_eq!(depacketize::header(packet).1, 97);
    assert_eq!(&packet[12..14], &[0x00, 0x10]);
    assert_eq!(
        (u16::from(packet[14]) << 5) | (u16::from(packet[15]) >> 3),
        100
    );
    assert_eq!(&packet[16..], &[0x21; 100][..]);
}

#[test]
fn g711_sound_gets_its_static_payload_type() {
    gstreamer::init().unwrap();
    let mulaw = gstreamer::Caps::builder("audio/x-mulaw")
        .field("rate", 8000i32)
        .field("channels", 1i32)
        .build();
    let format = audio_format(&mulaw, &[0xff; 160]).unwrap();
    assert_eq!(
        format.codec,
        Codec::Pcmu {
            rate: 8000,
            channels: 1
        }
    );
    assert_eq!(audio_payload_type(&format.codec), 0);
    let alaw = gstreamer::Caps::builder("audio/x-alaw")
        .field("rate", 16_000i32)
        .field("channels", 1i32)
        .build();
    let format = audio_format(&alaw, &[0xd5; 160]).unwrap();
    assert_eq!(audio_payload_type(&format.codec), 97, "not 8 kHz: dynamic");
    let opus = gstreamer::Caps::builder("audio/x-opus").build();
    assert_eq!(audio_format(&opus, &[1, 2, 3]), None, "only AAC and G.711");
}

#[test]
fn adts_frames_lose_their_headers_and_give_the_config() {
    // AAC-LC, 16 kHz, mono; 10 bytes of frame after a 7-byte header.
    let frame = |fill: u8| {
        let mut bytes = vec![0xff, 0xf1, 0x60, 0x40, 0x02, 0x3f, 0xfc];
        bytes.extend_from_slice(&[fill; 10]);
        bytes
    };
    let (config, rate, channels) = adts_config(&frame(1)).unwrap();
    assert_eq!((config, rate, channels), (vec![0x14, 0x08], 16_000, 1));
    let two = [frame(1), frame(2)].concat();
    assert_eq!(adts_frames(&two), vec![&[1u8; 10][..], &[2u8; 10][..]]);
    assert_eq!(
        adts_frames(&two[..20]),
        vec![&[1u8; 10][..]],
        "a cut frame is left out"
    );
    assert!(adts_frames(&[0xff, 0xf1]).is_empty());
    assert!(adts_config(&[0, 1, 2, 3, 4, 5, 6]).is_none());
    gstreamer::init().unwrap();
    let caps = gstreamer::Caps::builder("audio/mpeg")
        .field("mpegversion", 4i32)
        .field("stream-format", "adts")
        .build();
    let format = audio_format(&caps, &frame(1)).unwrap();
    assert!(format.adts);
    assert_eq!(config_rate(&[0x14, 0x08]), Some(16_000));
}

#[test]
fn without_word_of_sound_the_stream_is_described_after_two_seconds() {
    let caps = h264_caps();
    let fanout = Fanout::new();
    let mut relay = Relay::new(Arc::clone(&fanout));
    let now = Instant::now();
    relay.on_delivery(
        delivered(unit(Media::Video, &caps, &prefixed(&[&IDR]), true, 0)),
        now,
    );
    relay.poll(now, None);
    relay.poll(now + Duration::from_secs(1), None);
    assert!(fanout.description().is_none());
    relay.poll(now + Duration::from_millis(2100), None);
    assert_eq!(fanout.description().unwrap().tracks.len(), 1);
}

#[test]
fn annex_b_cameras_give_their_parameter_sets_from_the_keyframe() {
    gstreamer::init().unwrap();
    let caps = gstreamer::Caps::builder("video/x-h264")
        .field("stream-format", "byte-stream")
        .field("alignment", "au")
        .build();
    let fanout = Fanout::new();
    let mut relay = Relay::new(Arc::clone(&fanout));
    let now = Instant::now();
    let key = annex_b(&[&AUD, &SPS, &PPS, &IDR]);
    relay.on_delivery(delivered(unit(Media::Video, &caps, &key, true, 0)), now);
    relay.poll(now, Some(false));
    assert_eq!(
        fanout.description().unwrap().tracks[0].codec,
        Codec::H264 {
            parameter_sets: vec![SPS.to_vec(), PPS.to_vec()]
        }
    );
}

#[test]
fn h265_is_described_with_each_parameter_set_and_reassembles() {
    let caps = h265_caps();
    let fanout = Fanout::new();
    let mut client = fanout.attach();
    let mut relay = Relay::new(Arc::clone(&fanout));
    let now = Instant::now();
    let mut idr = vec![0x26, 0x01];
    idr.extend((0..4000u32).map(|i| (i % 200) as u8 | 1));
    let key = prefixed(&[&idr]);
    relay.on_delivery(delivered(unit(Media::Video, &caps, &key, true, 0)), now);
    relay.poll(now, Some(false));
    assert_eq!(
        fanout.description().unwrap().tracks[0].codec,
        Codec::H265 {
            parameter_sets: vec![VPS5.to_vec(), SPS5.to_vec(), PPS5.to_vec()]
        }
    );
    let batches = rtp(&mut client.receiver);
    let annexb = AnnexB::from_caps(&caps).unwrap();
    assert_eq!(
        depacketize::h265(&batches[0].packets),
        annexb.convert(&key, true).unwrap()
    );
}

#[test]
fn another_codec_ends_the_stream_and_other_video_is_refused() {
    let fanout = Fanout::new();
    let mut relay = Relay::new(Arc::clone(&fanout));
    let now = Instant::now();
    relay.on_delivery(
        delivered(unit(
            Media::Video,
            &h264_caps(),
            &prefixed(&[&IDR]),
            true,
            0,
        )),
        now,
    );
    relay.poll(now, Some(false));
    assert!(fanout.description().is_some());
    let h265 = unit(
        Media::Video,
        &h265_caps(),
        &prefixed(&[&[0x26, 0x01, 0xaf]]),
        true,
        40,
    );
    assert_eq!(relay.on_delivery(delivered(h265), now), Step::Stop(None));

    gstreamer::init().unwrap();
    let jpeg = gstreamer::Caps::builder("image/jpeg").build();
    let mut relay = Relay::new(Fanout::new());
    let step = relay.on_delivery(
        delivered(unit(Media::Video, &jpeg, &[0xff, 0xd8], true, 0)),
        now,
    );
    assert!(
        matches!(step, Step::Stop(Some(ref why)) if why.contains("not H.264")),
        "{step:?}"
    );
}

#[test]
fn timestamps_go_on_across_a_connection_loss() {
    let caps = h264_caps();
    let fanout = Fanout::new();
    let mut client = fanout.attach();
    let mut relay = Relay::new(Arc::clone(&fanout));
    let now = Instant::now();
    let key = prefixed(&[&IDR]);
    relay.on_delivery(delivered(unit(Media::Video, &caps, &key, true, 5000)), now);
    relay.poll(now, Some(false));
    relay.on_delivery(
        Delivery::Discontinuity {
            reason: "camera closed the stream".into(),
        },
        now,
    );
    // The new connection's times start at zero.
    relay.on_delivery(delivered(unit(Media::Video, &caps, &key, true, 0)), now);
    let batches = rtp(&mut client.receiver);
    let first = depacketize::header(&batches[0].packets[0]).3;
    let second = depacketize::header(&batches[1].packets[0]).3;
    assert_eq!(second.wrapping_sub(first), 3600);
}

#[test]
fn sender_reports_follow_the_sent_frames() {
    let caps = h264_caps();
    let fanout = Fanout::new();
    let mut client = fanout.attach();
    let mut relay = Relay::new(Arc::clone(&fanout));
    let now = Instant::now();
    relay.on_delivery(
        delivered(unit(Media::Video, &caps, &prefixed(&[&IDR]), true, 0)),
        now,
    );
    relay.poll(now, Some(false));
    relay.poll(now, Some(false));
    let mut reports = 0;
    while let Ok(batch) = client.receiver.try_recv() {
        if batch.kind == BatchKind::Rtcp {
            reports += 1;
            assert_eq!(batch.packets[0][1], 200, "a sender report");
        }
    }
    assert_eq!(reports, 1, "not more than one per {REPORT_EVERY:?}");
}

/// Cameras that change while a relay runs.
struct ChangingCameras {
    cameras: Mutex<Vec<CameraConfig>>,
}

impl CameraSource for ChangingCameras {
    fn cameras(&self) -> BoxFuture<'_, Vec<CameraConfig>> {
        Box::pin(async move { self.cameras.lock().unwrap().clone() })
    }
    fn open<'a>(
        &'a self,
        _camera_id: &'a str,
        _stream: &'static str,
    ) -> BoxFuture<'a, Result<Subscription, String>> {
        Box::pin(async move { Err("no camera connections in this test".to_owned()) })
    }
}

#[tokio::test(start_paused = true)]
async fn a_removed_or_changed_camera_ends_its_running_relay() {
    let camera = CameraConfig::new("Gate", "rtsp://192.0.2.9/main");
    let source = Arc::new(ChangingCameras {
        cameras: Mutex::new(vec![camera.clone()]),
    });
    let changes: [fn(&mut Vec<CameraConfig>); 2] = [
        |cameras| cameras.clear(),
        |cameras| cameras[0].url = "rtsp://192.0.2.9/other".into(),
    ];
    for change in changes {
        *source.cameras.lock().unwrap() = vec![camera.clone()];
        let fanout = Fanout::new();
        assert!(fanout.start());
        let cancel = Arc::new(AtomicBool::new(false));
        let watch = Watch {
            cameras: Arc::clone(&source) as Arc<dyn CameraSource>,
            fanout: Arc::clone(&fanout),
            cancel: Arc::clone(&cancel),
            camera_id: camera.id.clone(),
            stream: nw_core::camera::MAIN_STREAM,
            opened_as: fingerprint(&[camera.clone()], &camera.id, "main").unwrap(),
        };
        let watching = tokio::spawn(watch.run());
        tokio::time::sleep(WATCH_EVERY * 2).await;
        assert!(!cancel.load(Ordering::SeqCst), "unchanged: goes on");
        change(&mut source.cameras.lock().unwrap());
        tokio::time::sleep(WATCH_EVERY * 2).await;
        assert!(cancel.load(Ordering::SeqCst), "removed or changed: ends");
        watching.await.unwrap();
    }
}

#[tokio::test]
async fn a_camera_that_cannot_be_opened_answers_with_its_error() {
    let camera = CameraConfig::new("Gate", "rtsp://192.0.2.9/main");
    let source = Arc::new(ChangingCameras {
        cameras: Mutex::new(vec![camera.clone()]),
    });
    let relays = CameraRelays::new(source);
    let found = relays
        .find("/cameras/gate")
        .await
        .expect("the camera's path");
    assert_eq!(found.key, "/cameras/gate");
    assert_eq!(found.name, "Gate");
    assert_eq!(
        found.source.describe().await.unwrap_err(),
        "no camera connections in this test"
    );
    assert_eq!(relays.running(), 0, "nothing left running");
    assert!(relays.find("/cameras/attic").await.is_none());
    assert!(
        relays.find("/views/stitched").await.is_none(),
        "views are not relays"
    );
    let found = relays
        .find(&format!("/cameras/{}", camera.id))
        .await
        .unwrap();
    assert_eq!(
        found.key, "/cameras/gate",
        "the id alias is the same stream"
    );
}

/// Cameras read from their shared connections, as the application does.
struct HubCameras {
    hubs: StreamHubs,
    cameras: Vec<CameraConfig>,
}

impl CameraSource for HubCameras {
    fn cameras(&self) -> BoxFuture<'_, Vec<CameraConfig>> {
        Box::pin(async move { self.cameras.clone() })
    }
    fn open<'a>(
        &'a self,
        camera_id: &'a str,
        stream: &'static str,
    ) -> BoxFuture<'a, Result<Subscription, String>> {
        Box::pin(async move {
            let camera = self
                .cameras
                .iter()
                .find(|camera| camera.id == camera_id)
                .ok_or("Camera not found")?;
            let mut source = camera.clone();
            source.url = camera.stream_url(stream).ok_or("no such stream")?;
            self.hubs
                .subscribe(&source, SubscriberPolicy::restream(), None)
        })
    }
}

/// Whether this computer can make the test camera's H.264 video.
fn media_available() -> bool {
    gstreamer::init().is_ok()
        && [
            "videotestsrc",
            "x264enc",
            "h264parse",
            "matroskamux",
            "matroskademux",
        ]
        .iter()
        .all(|name| gstreamer::ElementFactory::find(name).is_some())
}

/// Access units from RTP packets on channel 0, split at the marker.
fn access_units(packets: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut units = Vec::new();
    let mut current: Vec<Vec<u8>> = Vec::new();
    for packet in packets {
        current.push(packet.clone());
        if depacketize::header(packet).0 {
            units.push(depacketize::h264(&current));
            current.clear();
        }
    }
    units
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_is_restreamed_from_its_shared_connection_without_reencoding() {
    use crate::restream::tests::{until, uri, Client};
    if !media_available() {
        eprintln!("skipped: this computer cannot make H.264 test video");
        return;
    }
    let fixture = crate::streams::testing::CameraFile::new(750);
    let camera = fixture.camera.clone();
    let hubs = StreamHubs::default();
    let relays = Arc::new(CameraRelays::with_lingers(
        Arc::new(HubCameras {
            hubs: hubs.clone(),
            cameras: vec![camera.clone()],
        }),
        Duration::from_millis(300),
        Duration::from_millis(300),
    ));
    let server = Server::start(
        bind("127.0.0.1:0".parse().unwrap()).unwrap(),
        Arc::clone(&relays) as Arc<dyn Directory>,
        RestreamAccess::default(),
        Options::default(),
    )
    .unwrap();
    assert_eq!(
        hubs.open_count(),
        0,
        "nothing is opened before a player asks"
    );

    // Every unit of the camera's stream as Annex-B, seen by a subscriber
    // of its own.
    let checker = hubs
        .subscribe(&camera, SubscriberPolicy::recorder(), None)
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let collector = {
        let stop = Arc::clone(&stop);
        tokio::task::spawn_blocking(move || {
            let mut seen = HashSet::new();
            let mut converter: Option<(gstreamer::Caps, AnnexB)> = None;
            while !stop.load(Ordering::SeqCst) {
                let Some(Delivery::Unit { unit, .. }) = checker.recv(Duration::from_millis(100))
                else {
                    continue;
                };
                if unit.media != Media::Video {
                    continue;
                }
                if converter
                    .as_ref()
                    .is_none_or(|(caps, _)| *caps != unit.caps)
                {
                    converter = Some((unit.caps.clone(), AnnexB::from_caps(&unit.caps).unwrap()));
                }
                let data = unit.buffer.map_readable().unwrap().to_vec();
                let (_, annexb) = converter.as_ref().unwrap();
                seen.insert(annexb.convert(&data, unit.keyframe()).unwrap());
            }
            drop(checker);
            seen
        })
    };

    let base = uri(&server, "/cameras/test-camera");
    let mut first = Client::connect(&server).await;
    let describe = first.request("DESCRIBE", &base, &[]).await;
    assert_eq!(describe.status, 200);
    let sdp = String::from_utf8(describe.body.clone()).unwrap();
    assert!(sdp.contains("a=rtpmap:96 H264/90000"), "{sdp}");
    assert!(sdp.contains("sprop-parameter-sets="), "{sdp}");
    let mut sessions = Vec::new();
    let mut second = Client::connect(&server).await;
    for client in [&mut first, &mut second] {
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
        sessions.push(session);
    }

    // Two players, one relay, one camera connection.
    assert_eq!(relays.running(), 1);
    assert_eq!(relays.clients(), 2);
    assert_eq!(hubs.open_count(), 1);
    let subscribers: usize = hubs
        .summary()
        .iter()
        .filter(|(id, _)| *id == camera.id)
        .map(|(_, count)| count)
        .sum();
    assert_eq!(subscribers, 2, "the relay and the checker");

    let mut packets = Vec::new();
    while access_units(&packets).len() < 30 {
        let (channel, packet) = first
            .frame(Duration::from_secs(10))
            .await
            .expect("RTP within 10 s");
        if channel == 0 {
            packets.push(packet);
        }
    }
    assert!(second.frame(Duration::from_secs(10)).await.is_some());
    stop.store(true, Ordering::SeqCst);
    let seen = collector.await.unwrap();
    let units = access_units(&packets);
    assert!(
        nal_units(&units[0]).iter().any(|nal| nal[0] & 0x1f == 7),
        "the first picture carries its SPS"
    );
    for (index, au) in units.iter().enumerate() {
        assert!(
            seen.contains(au),
            "access unit {index} ({} bytes) is not the camera's own",
            au.len()
        );
    }

    for (client, session) in [&mut first, &mut second].into_iter().zip(&sessions) {
        let teardown = client
            .request("TEARDOWN", &base, &[("Session", session.as_str())])
            .await;
        assert_eq!(teardown.status, 200);
    }
    until("the relay stopped", || relays.running() == 0).await;
    until("the relay left the camera connection", || {
        hubs.summary()
            .iter()
            .filter(|(id, _)| *id == camera.id)
            .all(|(_, count)| *count == 0)
    })
    .await;
}

#[tokio::test]
async fn an_unrecorded_usb_camera_is_refused_without_opening_it() {
    let mut camera = CameraConfig::new("USB", "/dev/video99");
    camera.id = "usb".into();
    let mut config = crate::config::AppConfig::default();
    config.cameras = vec![camera];
    let path = std::env::temp_dir().join(format!("nw-relay-{}.json", uuid::Uuid::new_v4()));
    let state = Arc::new(tokio::sync::RwLock::new(
        crate::app_state::AppState::with_database(
            config,
            path,
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        ),
    ));
    let cameras = AppCameras::new(state);
    let error = cameras.open("usb", "main").await.err().expect("refused");
    assert!(error.contains("being recorded"), "{error}");
}
