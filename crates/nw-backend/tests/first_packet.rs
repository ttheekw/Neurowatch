//! A camera that announces a wrong first packet (`RTP-Info`) is recorded
//! from its first picture and sound (`pipeline::first_packet`).
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

use nw_core::camera::{CameraConfig, Transport};

use nw_backend::streams::{Delivery, Media, StreamHubs, SubscriberPolicy};

/// An RTSP camera with a picture and G.711 sound over TCP whose packets
/// start at `first`, announced `ahead` packets further (video, sound).
fn camera(first: [u16; 2], ahead: [u16; 2]) -> CameraConfig {
    const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=cam\r\nt=0 0\r\n\
        m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
        a=fmtp:96 packetization-mode=1\r\na=control:trackID=1\r\n\
        m=audio 0 RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\na=control:trackID=2\r\n";
    // A 128x96 picture: its parameter sets and the start of a slice.
    const NALS: [&[u8]; 3] = [
        &[0x67, 0x42, 0x00, 0x0a, 0xf8, 0x41, 0xa2],
        &[0x68, 0xce, 0x38, 0x80],
        &[0x65, 0x88, 0x84, 0x21, 0xa0, 0x11, 0x22, 0x33, 0x44, 0x80],
    ];
    fn packet(channel: u8, kind: u8, seq: u16, time: u32, body: &[u8]) -> Vec<u8> {
        let mut out = vec![b'$', channel];
        out.extend((12 + body.len() as u16).to_be_bytes());
        out.extend([0x80, kind]);
        out.extend(seq.to_be_bytes());
        out.extend(time.to_be_bytes());
        out.extend([0, 0, 0, channel + 1]);
        out.extend(body);
        out
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut lines = BufReader::new(stream).lines();
                loop {
                    let mut request = Vec::new();
                    loop {
                        match lines.next() {
                            Some(Ok(line)) if line.is_empty() => break,
                            Some(Ok(line)) => request.push(line),
                            _ => return,
                        }
                    }
                    let Some(asked) = request.first().cloned() else {
                        continue;
                    };
                    let method = asked.split(' ').next().unwrap_or("").to_owned();
                    let header = |name: &str| {
                        request
                            .iter()
                            .find_map(|line| line.strip_prefix(name))
                            .unwrap_or("0")
                            .trim()
                            .to_owned()
                    };
                    let base = format!("rtsp://127.0.0.1:{port}/cam");
                    let rest = match method.as_str() {
                        "DESCRIBE" => format!(
                            "Content-Base: {base}/\r\nContent-Type: application/sdp\r\n\
                             Content-Length: {}\r\n\r\n{SDP}",
                            SDP.len()
                        ),
                        "SETUP" => {
                            format!("Session: 7\r\nTransport: {}\r\n\r\n", header("Transport:"))
                        }
                        "OPTIONS" => {
                            "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n\r\n".into()
                        }
                        "PLAY" => format!(
                            "Session: 7\r\nRTP-Info: url={base}/trackID=1;seq={};rtptime=0,\
                             url={base}/trackID=2;seq={};rtptime=0\r\n\r\n",
                            first[0].wrapping_add(ahead[0]),
                            first[1].wrapping_add(ahead[1])
                        ),
                        _ => "Session: 7\r\n\r\n".to_owned(),
                    };
                    let cseq = header("CSeq:");
                    let reply = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{rest}");
                    if writer.write_all(reply.as_bytes()).is_err() {
                        return;
                    }
                    if method != "PLAY" {
                        continue;
                    }
                    let (mut video, mut sound) = (first[0], first[1]);
                    for tick in 0u32.. {
                        let mut out = Vec::new();
                        for (index, nal) in NALS.iter().enumerate() {
                            let last = if index == NALS.len() - 1 { 0x80 } else { 0 };
                            out.extend(packet(0, 96 | last, video, tick * 3600, nal));
                            video = video.wrapping_add(1);
                        }
                        // SETUP gives the second stream channels 2 and 3.
                        out.extend(packet(2, 8, sound, tick * 320, &[0xd5; 320]));
                        sound = sound.wrapping_add(1);
                        if writer.write_all(&out).is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(40));
                    }
                }
            });
        }
    });
    let mut camera = CameraConfig::new("Cam", format!("rtsp://127.0.0.1:{port}/cam"));
    camera.transport = Transport::Tcp;
    camera
}

/// How many pictures and pieces of sound a recording of `camera` gets in
/// its first two seconds.
fn received(camera: &CameraConfig) -> [usize; 2] {
    let _ = gstreamer::init();
    let hubs = StreamHubs::default();
    let recording = hubs
        .subscribe(camera, SubscriberPolicy::recorder(), None)
        .unwrap();
    let mut got = [0, 0];
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        if let Some(Delivery::Unit { unit, .. }) = recording.recv(Duration::from_millis(50)) {
            got[usize::from(unit.media == Media::Audio)] += 1;
        }
    }
    hubs.shutdown();
    got
}

#[test]
fn a_camera_that_announces_a_wrong_first_packet_is_seen_and_heard_at_once() {
    for (first, ahead) in [
        // As announced.
        ([100, 7000], [0, 0]),
        // The sound's, the picture's and both further on than sent.
        ([100, 7000], [0, 20_000]),
        ([100, 7000], [20_000, 0]),
        ([100, 7000], [32_000, 9]),
        // Behind what is sent, and across the end of the count.
        ([100, 7000], [40_000, 65_000]),
        ([65_530, 65_500], [300, 300]),
    ] {
        let [pictures, sounds] = received(&camera(first, ahead));
        assert!(
            pictures > 20 && sounds > 20,
            "first {first:?}, announced {ahead:?} further: {pictures} pictures, {sounds} of sound"
        );
    }
}

/// Some depayloaders drop what comes before the announced number themselves:
/// none may ever be given a number other than its first packet's.
#[test]
fn a_depayloader_is_told_the_number_of_its_first_packet() {
    use gstreamer::prelude::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    let _ = gstreamer::init();
    let (first, ahead) = ([100, 7000], [20_000, 30_000]);
    let camera = camera(first, ahead);
    let pipeline = gstreamer::parse::launch(&format!(
        "rtspsrc name=src location={} protocols=tcp latency=100 \
         src. ! application/x-rtp,media=video ! rtph264depay ! fakesink sync=false \
         src. ! application/x-rtp,media=audio ! parsebin ! fakesink sync=false async=false",
        camera.url
    ))
    .unwrap()
    .downcast::<gstreamer::Pipeline>()
    .unwrap();
    nw_backend::pipeline::first_packet::correct(pipeline.upcast_ref());
    // What each depayloader was told when its first packet came.
    type Told = BTreeMap<String, Option<u32>>;
    let told: Arc<Mutex<Told>> = Arc::default();
    let look = {
        let told = Arc::clone(&told);
        move |element: &gstreamer::Element| {
            let Some(name) = element.factory().map(|f| f.name().to_string()) else {
                return;
            };
            if !name.contains("depay") {
                return;
            }
            let told = Arc::clone(&told);
            let announced = Mutex::new(None);
            let kinds = gstreamer::PadProbeType::EVENT_DOWNSTREAM | gstreamer::PadProbeType::BUFFER;
            let pad = element.static_pad("sink").unwrap();
            pad.add_probe(kinds, move |_, info| {
                if let Some(gstreamer::EventView::Caps(caps)) = info.event().map(|e| e.view()) {
                    *announced.lock().unwrap() = caps
                        .caps()
                        .structure(0)
                        .and_then(|s| s.get("seqnum-base").ok());
                } else if info.buffer().is_some() {
                    let number = *announced.lock().unwrap();
                    told.lock().unwrap().entry(name.clone()).or_insert(number);
                }
                gstreamer::PadProbeReturn::Ok
            });
        }
    };
    for element in pipeline.iterate_recurse().into_iter().flatten() {
        look(&element);
    }
    pipeline.connect_deep_element_added(move |_, _, element| look(element));
    pipeline.set_state(gstreamer::State::Playing).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while told.lock().unwrap().len() < 2 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    pipeline.set_state(gstreamer::State::Null).unwrap();
    let numbers: Vec<_> = told.lock().unwrap().values().copied().collect();
    assert_eq!(numbers.len(), 2, "both streams arrived: {told:?}");
    assert!(
        first.iter().all(|n| numbers.contains(&Some(u32::from(*n)))),
        "sent from {first:?}, told {told:?}"
    );
}
