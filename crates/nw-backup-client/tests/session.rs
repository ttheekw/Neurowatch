//! Whole sessions against a small stand-in ingest on TLS over TCP: hello
//! (protocol 2) and welcome, a track opened, units sent in a chunk and
//! confirmed, a camera without a plan held back, a refused session
//! explained, and goodbye. Sealed tracks: what reaches the ingest is only
//! sealed pieces, numbered one after another, that open with the customer's
//! secret; an ingest that does not take them gets nothing and the status
//! says it needs an update; without a valid key the track is not opened.
//! The real ingest's own tests (in its repository) cover the rest.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented
)] // test code

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::SigningKey;
use nw_backup_client::{
    tls_config, AssignFuture, Assigner, Assignment, Backup, Config, SealKeyPolicy, SealedTrack,
    SealedTrackSpec, Status, NEEDS_UPDATE, NO_KEY,
};
use nw_backup_protocol::frame::{self, flags, Frame, MediaKind, MediaUnit, SealedPiece};
use nw_backup_protocol::messages::{
    self, Ack, ClientMessage, Codec, RefusalCode, Refused, ServerMessage, TrackFormat, TrackKind,
    TrackOpened, TrackRefusal, TrackRefused, Welcome,
};
use nw_backup_protocol::object_key::sealed_object_key;
use nw_backup_protocol::ranges::SeqRange;
use nw_backup_protocol::seal::open_object;
use nw_backup_protocol::ticket::hex;
use nw_backup_protocol::{ALPN, PROTOCOL_VERSION_SEALED};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const SECRET: [u8; 32] = [0x5a; 32];
/// Where the stand-in keeps the camera's objects.
const PREFIX: &str = "backup/org/cam-1/";

struct Fixed(Assignment);

impl Assigner for Fixed {
    fn assign(&self) -> AssignFuture<'_> {
        let answer = Ok(self.0.clone());
        Box::pin(async move { answer })
    }
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn public_of(secret: &[u8; 32]) -> [u8; 32] {
    MontgomeryPoint::mul_base_clamped(*secret).to_bytes()
}

/// A ticket for `cam-1` only, naming `seal_key` for it (the stand-in does
/// not check its signature).
fn ticket_with(seal_key: Option<String>) -> String {
    let mut camera = serde_json::json!({
        "camera_id": "cam-1", "retention_s": 3600,
        "limits": {"max_long_side": 1920, "max_short_side": 1080,
                   "max_fps": 30.0, "max_bitrate_bps": 4000000}
    });
    if let Some(key) = seal_key {
        camera["seal_key"] = key.into();
    }
    let claims = serde_json::json!({
        "v": 1, "id": "t-session", "org_id": "org", "node_id": "node",
        "node_key": "00".repeat(32), "audience": "localhost",
        "issued_at_ms": now_ms(), "expires_at_ms": now_ms() + 15 * 60 * 1000,
        "cameras": [camera]
    });
    format!(
        "{}.{}",
        base64url(claims.to_string().as_bytes()),
        "00".repeat(64)
    )
}

fn ticket() -> String {
    ticket_with(Some(hex(&public_of(&SECRET))))
}

fn h264() -> TrackFormat {
    TrackFormat {
        codec: Codec::H264,
        width: Some(1920),
        height: Some(1080),
        sample_rate: None,
        channels: None,
        codec_data: None,
        sealed: None,
    }
}

fn unit(seq: u64) -> MediaUnit {
    MediaUnit {
        media: MediaKind::Video,
        flags: if seq == 1 { flags::KEYFRAME } else { 0 },
        track: 0,
        seq,
        // Now: older units than the plan's window would be given up as a gap.
        time_us: now_ms() * 1000 + seq as i64 * 40_000,
        pts_ns: Some(seq * 40_000_000),
        dts_ns: None,
        data: vec![0, 0, 0, 1, 0x65, seq as u8],
    }
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// H.264 parameter sets (High, 1080p).
const H264_SPS: &str = "67640028acd940780227e5c044000003000400000300503c60c658";
const H264_PPS: &str = "68ebe3cb22c0";

/// Picture `n` of a 25-a-second camera stream that starts at `start_us`
/// (arrival times), a keyframe every second.
fn picture(n: u64, start_us: i64) -> MediaUnit {
    let keyframe = n.is_multiple_of(25);
    let mut slice = vec![if keyframe { 0x65 } else { 0x41 }, 0x88];
    slice.extend((0..300).map(|i| (n as u8 ^ i as u8) | 1));
    let mut data = Vec::new();
    if keyframe {
        for nal in [unhex(H264_SPS), unhex(H264_PPS)] {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(&nal);
        }
    }
    data.extend_from_slice(&[0, 0, 0, 1]);
    data.extend_from_slice(&slice);
    MediaUnit {
        media: MediaKind::Video,
        flags: if keyframe { flags::KEYFRAME } else { 0 },
        track: 0,
        seq: 0,
        time_us: start_us + n as i64 * 40_000,
        pts_ns: Some(5_000_000_000 + n * 40_000_000),
        dts_ns: Some(5_000_000_000 + n * 40_000_000),
        data,
    }
}

fn spec() -> SealedTrackSpec {
    SealedTrackSpec {
        chunk_bytes: 2048,
        ..SealedTrackSpec::new(Codec::H264, 1920, 1080, 25.0, false)
    }
}

async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> Option<Frame> {
    let mut prefix = [0u8; frame::PREFIX_BYTES];
    input.read_exact(&mut prefix).await.ok()?;
    let mut body = vec![0u8; frame::body_length(prefix).ok()?];
    input.read_exact(&mut body).await.ok()?;
    frame::decode_body(&body).ok()
}

async fn send(output: &mut (impl AsyncWrite + Unpin), message: &ServerMessage) {
    let mut bytes = Vec::new();
    frame::encode_message(&mut bytes, &messages::encode(message)).unwrap();
    output.write_all(&bytes).await.unwrap();
    output.flush().await.unwrap();
}

/// What the stand-in saw: control messages by name (and some whole), and
/// the media units.
#[derive(Debug)]
enum Seen {
    Message(String),
    Control(ClientMessage),
    Unit(MediaUnit),
}

/// How the stand-in behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Takes every track; confirms plain units 1–3 once it has 3.
    Plain,
    /// Refuses every session (busy).
    Refuse,
    /// Takes sealed tracks (protocol 2): names their object prefix and
    /// confirms what it holds, from 1 on without a hole.
    Sealed,
    /// An ingest before protocol 2: refuses the hello.
    Old,
    /// Welcomes the session but refuses sealed tracks as of a kind it does
    /// not know.
    NoSealedTracks,
}

/// A stand-in ingest on a free port: TLS with a throwaway certificate for
/// `localhost`.
async fn ingest(mode: Mode) -> (u16, Vec<u8>, mpsc::UnboundedReceiver<Seen>) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = certified.cert.der().to_vec();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into());
    let mut server = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.clone().into()], key)
    .unwrap();
    server.alpn_protocols = vec![ALPN.to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen, events) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(tls) = acceptor.accept(stream).await else {
                continue;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let (mut input, mut output) = tokio::io::split(tls);
                let mut received = 0u64;
                let mut held = BTreeSet::new();
                while let Some(frame) = read_frame(&mut input).await {
                    let message = match frame {
                        Frame::Media(unit) => {
                            received = received.max(unit.seq);
                            held.insert(unit.seq);
                            let track = unit.track;
                            let _ = seen.send(Seen::Unit(unit));
                            let upto = (1..).take_while(|seq| held.contains(seq)).last();
                            let durable = match (mode, upto) {
                                (Mode::Sealed, Some(upto)) => Some(SeqRange(1, upto)),
                                (Mode::Plain, _) if received == 3 => Some(SeqRange(1, 3)),
                                _ => None,
                            };
                            if let Some(range) = durable {
                                let ack = Ack {
                                    track,
                                    durable: vec![range],
                                };
                                send(&mut output, &ServerMessage::Ack(ack)).await;
                            }
                            continue;
                        }
                        Frame::Message(json) => messages::decode::<ClientMessage>(&json).unwrap(),
                    };
                    let name = serde_json::to_value(&message).unwrap()["type"]
                        .as_str()
                        .unwrap_or("?")
                        .to_owned();
                    let _ = seen.send(Seen::Message(name));
                    let whole = matches!(
                        message,
                        ClientMessage::Hello(_)
                            | ClientMessage::OpenTrack(_)
                            | ClientMessage::Gap(_)
                    );
                    if whole {
                        let _ = seen.send(Seen::Control(message.clone()));
                    }
                    match message {
                        ClientMessage::Hello(_) if matches!(mode, Mode::Refuse | Mode::Old) => {
                            let refused = Refused {
                                code: if mode == Mode::Old {
                                    RefusalCode::UnsupportedProtocol
                                } else {
                                    RefusalCode::Busy
                                },
                                message: "not now".into(),
                                retry_after_ms: None,
                            };
                            send(&mut output, &ServerMessage::Refused(refused)).await;
                            return;
                        }
                        ClientMessage::Hello(_) => {
                            let welcome = Welcome {
                                session_id: "s-1".into(),
                                server_time_ms: 1_790_000_000_000,
                                ack_interval_ms: 100,
                                max_tracks: 8,
                                instance_proof: None,
                            };
                            send(&mut output, &ServerMessage::Welcome(welcome)).await;
                        }
                        ClientMessage::OpenTrack(open)
                            if mode == Mode::NoSealedTracks && open.kind != TrackKind::Video =>
                        {
                            let refused = TrackRefused {
                                track: open.track,
                                code: TrackRefusal::UnsupportedCodec,
                                message: "unsupported kind".into(),
                                retry_after_ms: None,
                            };
                            send(&mut output, &ServerMessage::TrackRefused(refused)).await;
                        }
                        ClientMessage::OpenTrack(open) => {
                            let opened = TrackOpened {
                                track: open.track,
                                durable: vec![],
                                object_prefix: (open.kind == TrackKind::Sealed)
                                    .then(|| PREFIX.to_owned()),
                            };
                            send(&mut output, &ServerMessage::TrackOpened(opened)).await;
                        }
                        ClientMessage::Ping(ping) => {
                            send(&mut output, &ServerMessage::Pong(ping)).await
                        }
                        ClientMessage::Bye => return,
                        _ => {}
                    }
                }
            });
        }
    });
    (port, cert, events)
}

fn config(ca: &[u8]) -> Config {
    Config {
        node_key: SigningKey::from_bytes(&[7; 32]),
        recorder: "test".into(),
        tls: tls_config(Some(ca)).unwrap(),
        seal_keys: SealKeyPolicy::portal_ticket(),
        outage_dir: None,
        memory_bytes_per_track: 1 << 20,
        disk_bytes_per_track: 0,
    }
}

fn assignment_with(port: u16, ticket: String) -> Arc<Fixed> {
    Arc::new(Fixed(Assignment {
        ticket,
        server_name: "localhost".into(),
        quic: None,
        tcp: Some(format!("127.0.0.1:{port}")),
        instance_key: None,
    }))
}

fn assignment(port: u16) -> Arc<Fixed> {
    assignment_with(port, ticket())
}

async fn until(backup: &Backup, test: impl Fn(&Status) -> bool) -> Status {
    for _ in 0..400 {
        let status = backup.status();
        if test(&status) {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never reached: {:?}", backup.status());
}

/// Everything the stand-in saw until the goodbye (or a quiet second).
async fn seen_until_bye(
    seen: &mut mpsc::UnboundedReceiver<Seen>,
) -> (Vec<String>, Vec<ClientMessage>, Vec<MediaUnit>) {
    let (mut names, mut controls, mut units) = (Vec::new(), Vec::new(), Vec::new());
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(1), seen.recv()).await {
        match event {
            Seen::Message(name) => {
                let done = name == "bye";
                names.push(name);
                if done {
                    break;
                }
            }
            Seen::Control(message) => controls.push(message),
            Seen::Unit(unit) => units.push(unit),
        }
    }
    (names, controls, units)
}

/// Pushes the camera's pictures `range` in real time (a picture every
/// `pace`), as a recorder receives them.
async fn camera(track: &SealedTrack, range: std::ops::Range<u64>, start_us: i64, pace: Duration) {
    for n in range {
        track.push(picture(n, start_us));
        tokio::time::sleep(pace).await;
    }
}

#[tokio::test]
async fn a_session_sends_a_cameras_units_until_they_are_confirmed() {
    let (port, ca, mut seen) = ingest(Mode::Plain).await;
    let backup = Backup::start(config(&ca), assignment(port));
    let track = backup.track("cam-1", TrackKind::Video, h264());
    let unplanned = backup.track("cam-2", TrackKind::Video, h264());
    for seq in 1..=3 {
        track.push(unit(seq));
    }
    let connected = until(&backup, |s| s.state == "connected").await;
    assert_eq!(connected.ingest.as_deref(), Some("localhost"));
    assert_eq!(connected.transport, Some("tcp"));
    // Confirmed: nothing left waiting.
    let status = until(&backup, |s| {
        s.tracks
            .iter()
            .any(|t| t.camera_id == "cam-1" && t.unconfirmed_units == 0)
    })
    .await;
    assert_eq!(status.problem, None);
    // A camera the ticket does not name is held back, and says why.
    let _ = until(&backup, |_| unplanned.refusal().is_some()).await;
    assert_eq!(
        unplanned.refusal().as_deref(),
        Some("This camera has no backup plan.")
    );
    backup.stop().await;

    let (names, controls, units) = seen_until_bye(&mut seen).await;
    assert_eq!(
        names.first().map(String::as_str),
        Some("hello"),
        "{names:?}"
    );
    let Some(ClientMessage::Hello(hello)) = controls.first() else {
        panic!("no hello: {controls:?}");
    };
    assert_eq!(
        hello.protocol, PROTOCOL_VERSION_SEALED,
        "sessions speak protocol 2"
    );
    assert!(names.iter().any(|n| n == "open_track"), "{names:?}");
    assert!(
        names.iter().any(|n| n == "chunk"),
        "units follow a chunk header: {names:?}"
    );
    assert_eq!(names.last().map(String::as_str), Some("bye"), "{names:?}");
    assert_eq!(units.iter().map(|u| u.seq).collect::<Vec<_>>(), [1, 2, 3]);
    assert!(units[0].keyframe(), "a run starts at a keyframe");
}

#[tokio::test]
async fn a_refused_session_says_why_and_tries_again_later() {
    let (port, ca, _seen) = ingest(Mode::Refuse).await;
    let backup = Backup::start(config(&ca), assignment(port));
    let status = until(&backup, |s| s.state == "retrying").await;
    let problem = status.problem.unwrap();
    assert!(
        !problem.is_empty() && problem != "The backup server did not answer.",
        "{problem}"
    );
    backup.stop().await;
}

#[tokio::test]
async fn a_sealed_track_sends_only_sealed_objects_the_customer_can_open() {
    let (port, ca, mut seen) = ingest(Mode::Sealed).await;
    let backup = Backup::start(config(&ca), assignment(port));
    let track = backup.sealed_track("cam-1", spec());
    until(&backup, |s| s.state == "connected").await;
    // Four seconds before a minute (within the plan's window): the minute's
    // keyframe ends an object.
    let minute_us = now_ms() * 1000 / 60_000_000 * 60_000_000;
    let start_us = minute_us - 4_000_000;
    camera(&track, 0..140, start_us, Duration::from_millis(15)).await;
    // Everything sent is confirmed.
    until(&backup, |s| {
        s.tracks
            .iter()
            .any(|t| t.kind == TrackKind::Sealed && t.unconfirmed_units == 0)
    })
    .await;
    assert_eq!(track.refusal(), None);
    backup.stop().await;

    let (names, controls, mut units) = seen_until_bye(&mut seen).await;
    assert!(names.iter().any(|n| n == "chunk"), "{names:?}");
    let open = controls
        .iter()
        .find_map(|m| match m {
            ClientMessage::OpenTrack(open) => Some(open.clone()),
            _ => None,
        })
        .expect("the track was opened");
    assert_eq!(open.kind, TrackKind::Sealed);
    let sealed = open.format.sealed.expect("a sealed format");
    assert_eq!(
        (sealed.fps, sealed.sound, sealed.chunk_bytes),
        (25.0, false, 2048)
    );
    // Nothing but sealed pieces, numbered from 1 without a hole.
    assert!(units.iter().all(|u| u.media == MediaKind::Sealed));
    units.sort_by_key(|u| u.seq);
    units.dedup_by_key(|u| u.seq);
    for (i, unit) in units.iter().enumerate() {
        assert_eq!(unit.seq, i as u64 + 1);
    }
    // Put the objects together: each piece in its place.
    let mut objects: BTreeMap<u32, (String, u64, Vec<u8>, bool)> = BTreeMap::new();
    for unit in &units {
        match SealedPiece::from_unit(unit).unwrap() {
            SealedPiece::Start {
                object,
                object_key,
                header,
            } => {
                objects.insert(object, (object_key, unit.seq, header.to_vec(), false));
            }
            SealedPiece::Chunk {
                object,
                index,
                ciphertext,
                ..
            } => {
                let (_, first, bytes, _) = objects.get_mut(&object).unwrap();
                assert_eq!(unit.seq, *first + 1 + u64::from(index));
                bytes.extend_from_slice(&ciphertext);
            }
            SealedPiece::Manifest { object, manifest } => {
                let (name, first, _, ended) = objects.get_mut(&object).unwrap();
                assert_eq!(unit.seq, *first + 1 + manifest.chunks);
                assert_eq!(
                    *name,
                    sealed_object_key(PREFIX, manifest.start_us, open.epoch, object)
                );
                *ended = true;
            }
        }
    }
    let ended: Vec<_> = objects.values().filter(|o| o.3).collect();
    assert!(!ended.is_empty(), "an object ended at the minute");
    for (name, _, bytes, _) in ended {
        assert!(name.starts_with(PREFIX), "{name}");
        assert_eq!(
            &bytes[16..48],
            &public_of(&SECRET),
            "sealed to the ticket's key"
        );
        let plain = open_object(&SECRET, name, bytes).unwrap();
        assert_eq!(&plain[4..8], b"ftyp");
    }
}

#[tokio::test]
async fn an_ingest_before_protocol_2_gets_nothing_and_the_status_says_it_needs_an_update() {
    let (port, ca, mut seen) = ingest(Mode::Old).await;
    let backup = Backup::start(config(&ca), assignment(port));
    let track = backup.sealed_track("cam-1", spec());
    let status = until(&backup, |s| s.state == "retrying").await;
    assert_eq!(status.problem.as_deref(), Some(NEEDS_UPDATE));
    track.push(picture(0, now_ms() * 1000));
    // It is not asked again soon.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    backup.stop().await;
    let (names, _, units) = seen_until_bye(&mut seen).await;
    assert_eq!(names, ["hello"]);
    assert!(units.is_empty());
}

#[tokio::test]
async fn an_ingest_that_refuses_sealed_tracks_gets_nothing_and_the_status_says_it_needs_an_update()
{
    let (port, ca, mut seen) = ingest(Mode::NoSealedTracks).await;
    let backup = Backup::start(config(&ca), assignment(port));
    let track = backup.sealed_track("cam-1", spec());
    let start_us = now_ms() * 1000;
    let pushing = async {
        for n in 0..50 {
            track.push(picture(n, start_us));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let (status, ()) = tokio::join!(
        until(&backup, |s| {
            s.state == "retrying" && s.problem.as_deref() == Some(NEEDS_UPDATE)
        }),
        pushing
    );
    assert_eq!(status.ingest, None);
    backup.stop().await;
    let (names, _, units) = seen_until_bye(&mut seen).await;
    assert!(units.is_empty(), "never sent unsealed, nor sealed");
    assert!(!names.iter().any(|n| n == "chunk"), "{names:?}");
    assert_eq!(names.last().map(String::as_str), Some("bye"), "{names:?}");
    assert_eq!(names.iter().filter(|n| *n == "hello").count(), 1);
}

#[tokio::test]
async fn without_a_valid_key_the_sealed_track_is_not_opened_and_says_why() {
    for seal_key in [None, Some("00".repeat(32)), Some("not a key".into())] {
        let (port, ca, mut seen) = ingest(Mode::Sealed).await;
        let backup = Backup::start(config(&ca), assignment_with(port, ticket_with(seal_key)));
        let track = backup.sealed_track("cam-1", spec());
        until(&backup, |s| s.state == "connected").await;
        camera(&track, 0..30, now_ms() * 1000, Duration::from_millis(5)).await;
        let status = until(&backup, |_| track.refusal().is_some()).await;
        assert_eq!(track.refusal().as_deref(), Some(NO_KEY));
        assert_eq!(status.tracks[0].refused.as_deref(), Some(NO_KEY));
        assert_eq!(status.tracks[0].unconfirmed_units, 0, "nothing sealed");
        backup.stop().await;
        let (names, _, units) = seen_until_bye(&mut seen).await;
        assert!(!names.iter().any(|n| n == "open_track"), "{names:?}");
        assert!(units.is_empty());
    }
}
