//! The client without an ingest: what it says when there is no plan, no
//! readable ticket, no server to reach or no valid key, and how it keeps a
//! camera's sealed footage meanwhile (in memory, then in the outage folder
//! across a restart). Unsealed units an earlier version left there are
//! deleted at start, never sent. The sessions themselves are tested against
//! a stand-in (`tests/session.rs`) and the real ingest in its own repository.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented
)] // test code

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ed25519_dalek::SigningKey;
use nw_backup_client::{
    tls_config, AssignFuture, Assigner, Assignment, Backup, Config, SealKeyPolicy, SealedTrackSpec,
    Status, NO_KEY,
};
use nw_backup_protocol::frame::{flags, MediaKind, MediaUnit};
use nw_backup_protocol::messages::{Codec, TrackFormat, TrackKind};
use nw_backup_protocol::ranges::SeqRange;

/// Hands out the same answer every time it is asked.
struct Fixed(Mutex<Result<Assignment, String>>);

impl Assigner for Fixed {
    fn assign(&self) -> AssignFuture<'_> {
        let answer = self.0.lock().unwrap().clone();
        Box::pin(async move { answer })
    }
}

fn config(outage_dir: Option<std::path::PathBuf>) -> Config {
    Config {
        node_key: SigningKey::from_bytes(&[7; 32]),
        recorder: "test".into(),
        tls: tls_config(None).unwrap(),
        seal_keys: SealKeyPolicy::portal_ticket(),
        outage_dir,
        memory_bytes_per_track: 1 << 20,
        disk_bytes_per_track: 4 << 20,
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

/// A ticket the client can read (the ingest would check its signature).
fn ticket() -> String {
    let claims = serde_json::json!({
        "v": 1, "id": "t-offline", "org_id": "org", "node_id": "node",
        "node_key": "00".repeat(32), "audience": "ingest.example.test",
        "issued_at_ms": 0, "expires_at_ms": i64::MAX,
        "cameras": [{"camera_id": "cam-1", "retention_s": 3600,
                     "limits": {"max_long_side": 1920, "max_short_side": 1080,
                                "max_fps": 30.0, "max_bitrate_bps": 4000000}}]
    });
    format!(
        "{}.{}",
        base64url(claims.to_string().as_bytes()),
        "00".repeat(64)
    )
}

fn unit(seq: u64, keyframe: bool) -> MediaUnit {
    MediaUnit {
        media: MediaKind::Video,
        flags: if keyframe { flags::KEYFRAME } else { 0 },
        track: 0,
        seq,
        time_us: 1_790_000_000_000_000 + seq as i64 * 40_000,
        pts_ns: Some(seq * 40_000_000),
        dts_ns: None,
        data: vec![0, 0, 0, 1, 0x65, seq as u8],
    }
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

/// The status once the session has tried and failed at least once.
async fn retrying(backup: &Backup) -> Status {
    for _ in 0..200 {
        let status = backup.status();
        if status.state == "retrying" {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never retried: {:?}", backup.status());
}

/// A port nothing listens on.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[tokio::test]
async fn without_a_plan_it_says_so_and_keeps_trying() {
    let backup = Backup::start(
        config(None),
        Arc::new(Fixed(Mutex::new(Err("no plan for this recorder".into())))),
    );
    let status = retrying(&backup).await;
    assert_eq!(
        status.problem.as_deref(),
        Some("No backup ticket: no plan for this recorder")
    );
    assert_eq!(status.ingest, None);
    backup.stop().await;
}

#[tokio::test]
async fn a_ticket_it_cannot_read_is_reported() {
    let assignment = Assignment {
        ticket: "not a ticket".into(),
        server_name: "ingest.example.test".into(),
        quic: None,
        tcp: None,
        instance_key: None,
    };
    let backup = Backup::start(config(None), Arc::new(Fixed(Mutex::new(Ok(assignment)))));
    let status = retrying(&backup).await;
    assert_eq!(
        status.problem.as_deref(),
        Some("The backup ticket could not be read.")
    );
    backup.stop().await;
}

#[tokio::test]
async fn an_ingest_it_cannot_reach_is_reported_for_both_transports() {
    let port = closed_port();
    let assignment = Assignment {
        ticket: ticket(),
        server_name: "localhost".into(),
        quic: Some(format!("127.0.0.1:{port}")),
        tcp: Some(format!("127.0.0.1:{port}")),
        instance_key: None,
    };
    let backup = Backup::start(config(None), Arc::new(Fixed(Mutex::new(Ok(assignment)))));
    let status = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = retrying(&backup).await;
            if status
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("could not be reached"))
            {
                return status;
            }
        }
    })
    .await
    .expect("the unreachable ingest is reported");
    let problem = status.problem.unwrap();
    assert!(
        problem.contains("QUIC") && problem.contains("TCP"),
        "{problem}"
    );
    backup.stop().await;
}

#[tokio::test]
async fn unsealed_units_an_earlier_version_left_are_deleted_at_start_never_sent() {
    let dir = tempfile::tempdir().unwrap();
    let assigner = || Arc::new(Fixed(Mutex::new(Err("offline".into()))));
    // A track of plain units, as recorders before sealed tracks kept them.
    let backup = Backup::start(config(Some(dir.path().to_path_buf())), assigner());
    let track = backup.track("cam-1", TrackKind::Video, h264());
    assert_eq!(track.camera_id(), "cam-1");
    assert_eq!(track.refusal(), None);
    assert!(!track.over_plan());
    track.push(unit(1, true));
    track.push(unit(2, false));
    track.push(unit(3, false));
    track.set_format(h264());
    let status = retrying(&backup).await;
    let [camera] = status.tracks.as_slice() else {
        panic!("one track: {status:?}");
    };
    assert_eq!(
        (camera.camera_id.as_str(), camera.kind),
        ("cam-1", TrackKind::Video)
    );
    assert_eq!(camera.unconfirmed_units, 3);
    assert!(camera.memory_bytes > 0);
    backup.stop().await;
    assert!(
        std::fs::read_dir(dir.path()).unwrap().count() > 0,
        "the unconfirmed units were kept"
    );
    // The next start deletes them unsent and says what went.
    let again = Backup::start(config(Some(dir.path().to_path_buf())), assigner());
    let [gone] = again.discarded() else {
        panic!("one track deleted: {:?}", again.discarded());
    };
    assert_eq!(gone.camera_id.as_deref(), Some("cam-1"));
    assert_eq!(gone.kind, Some(TrackKind::Video));
    assert_eq!(gone.deleted.units, 3);
    assert_eq!(gone.deleted.seqs, Some(SeqRange(1, 3)));
    assert_eq!(gone.deleted.from_time_us, unit(1, true).time_us);
    assert_eq!(gone.deleted.to_time_us, unit(3, false).time_us);
    let status = retrying(&again).await;
    assert!(status.tracks.is_empty(), "nothing recovered: {status:?}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    again.stop().await;
}

/// The customer's secret, and the ticket naming its public key for `cam-1`
/// (or no key at all).
const SECRET: [u8; 32] = [0x5a; 32];

fn sealed_ticket(seal_key: Option<String>) -> String {
    let mut camera = serde_json::json!({
        "camera_id": "cam-1", "retention_s": 3600,
        "limits": {"max_long_side": 1920, "max_short_side": 1080,
                   "max_fps": 30.0, "max_bitrate_bps": 4000000}
    });
    if let Some(key) = seal_key {
        camera["seal_key"] = key.into();
    }
    let claims = serde_json::json!({
        "v": 1, "id": "t-offline", "org_id": "org", "node_id": "node",
        "node_key": "00".repeat(32), "audience": "localhost",
        "issued_at_ms": 0, "expires_at_ms": i64::MAX,
        "cameras": [camera]
    });
    format!(
        "{}.{}",
        base64url(claims.to_string().as_bytes()),
        "00".repeat(64)
    )
}

/// A portal whose ticket the client reads, for an ingest it cannot reach:
/// the camera's key is known, nothing is sent.
fn unreachable_with(ticket: String) -> Arc<Fixed> {
    Arc::new(Fixed(Mutex::new(Ok(Assignment {
        ticket,
        server_name: "localhost".into(),
        quic: None,
        tcp: Some(format!("127.0.0.1:{}", closed_port())),
        instance_key: None,
    }))))
}

fn public_key_hex() -> String {
    let public = curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(SECRET);
    nw_backup_protocol::ticket::hex(&public.to_bytes())
}

/// H.264 parameter sets (High, 1080p).
const H264_SPS: [u8; 27] = [
    0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00, 0x03,
    0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0x50, 0x3c, 0x60, 0xc6, 0x58,
];
const H264_PPS: [u8; 6] = [0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

/// Picture `n` of a camera stream at 25 a second, a keyframe every second,
/// arriving from `start_us`.
fn picture(n: u64, start_us: i64) -> MediaUnit {
    let keyframe = n.is_multiple_of(25);
    let mut data = Vec::new();
    if keyframe {
        for nal in [&H264_SPS[..], &H264_PPS[..]] {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(nal);
        }
    }
    data.extend_from_slice(&[0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }, 0x88]);
    data.extend((0..300).map(|i| (n as u8 ^ i as u8) | 1));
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

/// Waits until the client has read the ticket (it tried to connect).
async fn ticket_read(backup: &Backup) {
    for _ in 0..400 {
        if backup
            .status()
            .problem
            .is_some_and(|p| p.contains("could not be reached"))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never tried: {:?}", backup.status());
}

#[tokio::test]
async fn sealed_footage_waits_in_the_outage_folder_and_outlives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    // The object prefix an ingest gave this camera before the outage.
    std::fs::write(
        dir.path().join(nw_backup_client::sealed::PREFIXES_FILE),
        r#"{"cam-1":"backup/org/cam-1/"}"#,
    )
    .unwrap();
    let portal = || unreachable_with(sealed_ticket(Some(public_key_hex())));
    let backup = Backup::start(config(Some(dir.path().to_path_buf())), portal());
    ticket_read(&backup).await;
    let track = backup.sealed_track(
        "cam-1",
        SealedTrackSpec::new(Codec::H264, 1920, 1080, 25.0, false),
    );
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    for n in 0..60 {
        track.push(picture(n, now_us));
    }
    assert_eq!(track.refusal(), None);
    let status = backup.status();
    let [camera] = status.tracks.as_slice() else {
        panic!("one track: {status:?}");
    };
    assert_eq!(camera.kind, TrackKind::Sealed);
    assert!(camera.unconfirmed_units > 0, "sealed while offline");
    assert!(!camera.leftover);
    // A clean stop finishes the object and keeps it…
    backup.stop().await;
    let kept = backup.status().tracks[0].unconfirmed_units;
    assert!(kept > camera.unconfirmed_units, "finished at stop");
    // …the files hold no footage in the clear…
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        assert!(
            !bytes.windows(4).any(|w| w == b"mdat" || w == b"ftyp"),
            "nothing unsealed on disk"
        );
    }
    drop(track);
    // …and the next start takes it up again, to send when it can.
    let again = Backup::start(config(Some(dir.path().to_path_buf())), portal());
    assert!(again.discarded().is_empty());
    let status = again.status();
    let [recovered] = status.tracks.as_slice() else {
        panic!("one track: {status:?}");
    };
    assert_eq!(
        (recovered.camera_id.as_str(), recovered.kind),
        ("cam-1", TrackKind::Sealed)
    );
    assert_eq!(recovered.unconfirmed_units, kept);
    assert!(recovered.leftover);
    again.stop().await;
}

#[tokio::test]
async fn without_a_valid_key_nothing_is_sealed_or_kept_and_the_camera_says_why() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(nw_backup_client::sealed::PREFIXES_FILE),
        r#"{"cam-1":"backup/org/cam-1/"}"#,
    )
    .unwrap();
    let backup = Backup::start(
        config(Some(dir.path().to_path_buf())),
        unreachable_with(sealed_ticket(None)),
    );
    ticket_read(&backup).await;
    let track = backup.sealed_track(
        "cam-1",
        SealedTrackSpec::new(Codec::H264, 1920, 1080, 25.0, false),
    );
    for n in 0..60 {
        track.push(picture(n, 1_790_000_000_000_000));
    }
    assert_eq!(track.refusal().as_deref(), Some(NO_KEY));
    let status = backup.status();
    assert_eq!(status.tracks[0].refused.as_deref(), Some(NO_KEY));
    assert_eq!(status.tracks[0].unconfirmed_units, 0);
    backup.stop().await;
    let spills = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".spill")
        })
        .count();
    assert_eq!(spills, 0);
}
