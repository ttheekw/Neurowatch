use super::*;
use crate::{
    fmp4::tests::{video_unit, AAC_48K_STEREO},
    AssignFuture, Assigner, Backup, Config,
};
use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::SigningKey;
use nw_backup_protocol::{
    frame::flags,
    limits::Limits,
    ranges::SeqRange,
    seal::{open_object, OpenError, HEADER_BYTES},
    ticket::{hex, CameraGrant, TICKET_VERSION},
};
use std::collections::BTreeMap;

const SECRET: [u8; 32] = [0x11; 32];
const OTHER_SECRET: [u8; 32] = [0x22; 32];
const PREFIX: &str = "backup/org-1/cam-1/";
/// A UTC minute boundary, µs.
const MINUTE0_US: i64 = 29_952_000 * 60_000_000;
/// The test stream starts two seconds before it: object 0 holds those two
/// seconds, object 1 starts at the minute.
const START_US: i64 = MINUTE0_US - 2_000_000;
const MS: u64 = 1_000_000;
const PTS0: u64 = 5_000 * MS;

fn public_of(secret: &[u8; 32]) -> [u8; 32] {
    MontgomeryPoint::mul_base_clamped(*secret).to_bytes()
}

/// A ticket naming `cam-1` with `seal_key`.
fn ticket(seal_key: Option<String>) -> Ticket {
    Ticket {
        v: TICKET_VERSION,
        id: "t-1".into(),
        org_id: "org-1".into(),
        node_id: "node-1".into(),
        node_key: "00".repeat(32),
        audience: "localhost".into(),
        issued_at_ms: 0,
        expires_at_ms: 1,
        cameras: vec![CameraGrant {
            camera_id: "cam-1".into(),
            retention_s: 3600,
            sound: true,
            limits: Limits::P1080_10,
            hot_s: 0,
            move_every_s: 0,
            stream: None,
            seal_key,
            priced: None,
            require_sealed: false,
            mode: nw_backup_protocol::ticket::BackupMode::Continuous,
            pre_roll_s: None,
            post_roll_s: None,
            trip_name: None,
            trip_ends_at_ms: None,
        }],
    }
}

fn ticket_for(secret: &[u8; 32]) -> Ticket {
    ticket(Some(hex(&public_of(secret))))
}

fn key_of(secret: &[u8; 32]) -> CustomerSealKey {
    key_in(&ticket_for(secret), "cam-1", SealKeyPolicy::portal_ticket()).unwrap()
}

/// Picture `n` of a 25-a-second stream from [`START_US`], a keyframe every
/// second.
fn picture(n: u64) -> MediaUnit {
    let keyframe = n.is_multiple_of(25);
    let mut slice = vec![if keyframe { 0x65 } else { 0x41 }, 0x88];
    slice.extend((0..300).map(|i| (n as u8 ^ i as u8) | 1));
    MediaUnit {
        media: MediaKind::Video,
        flags: if keyframe { flags::KEYFRAME } else { 0 },
        track: 0,
        seq: 0,
        time_us: START_US + n as i64 * 40_000,
        pts_ns: Some(PTS0 + n * 40 * MS),
        dts_ns: Some(PTS0 + n * 40 * MS),
        data: video_unit(&slice, keyframe),
    }
}

/// Sound frame `k` (1024 samples at 48 kHz) from [`START_US`].
fn sound(k: u64) -> MediaUnit {
    let mut data = (k as u32).to_be_bytes().to_vec();
    data.extend_from_slice(&[0x21; 8]);
    MediaUnit {
        media: MediaKind::Audio,
        flags: flags::KEYFRAME,
        track: 0,
        seq: 0,
        time_us: START_US + (k as i64 * 1024 * 1_000_000) / 48_000,
        pts_ns: None,
        dts_ns: None,
        data,
    }
}

struct Offline;

impl Assigner for Offline {
    fn assign(&self) -> AssignFuture<'_> {
        Box::pin(async { Err("offline".into()) })
    }
}

fn backup(outage_dir: Option<std::path::PathBuf>) -> Backup {
    Backup::start(
        Config {
            node_key: SigningKey::from_bytes(&[7; 32]),
            recorder: "test".into(),
            tls: crate::tls_config(None).unwrap(),
            seal_keys: SealKeyPolicy::portal_ticket(),
            disk_bytes_per_track: if outage_dir.is_some() { 1 << 30 } else { 0 },
            outage_dir,
            memory_bytes_per_track: 1 << 26,
        },
        Arc::new(Offline),
    )
}

/// Small chunks, so a second of the test stream makes several.
const CHUNK_BYTES: u32 = 2048;

fn spec(sound: bool) -> SealedTrackSpec {
    SealedTrackSpec {
        chunk_bytes: CHUNK_BYTES,
        ..SealedTrackSpec::new(Codec::H264, 1920, 1080, 25.0, sound)
    }
}

/// A backup that knows the camera's object prefix and has a ticket naming
/// `secret`'s key, and the camera's sealed track.
fn ready(secret: &[u8; 32]) -> (Backup, SealedTrack) {
    let backup = backup(None);
    lock(&backup.shared.prefixes).insert("cam-1".into(), PREFIX.into());
    learn_keys(&backup.shared, &ticket_for(secret));
    let track = backup.sealed_track("cam-1", spec(false));
    (backup, track)
}

fn push_pictures(track: &SealedTrack, range: std::ops::Range<u64>) {
    for n in range {
        track.push(picture(n));
    }
}

/// Every unit the track holds, with its piece, oldest first.
fn pieces(track: &SealedTrack) -> Vec<(u64, i64, SealedPiece)> {
    let mut outbox = lock(&track.state.outbox);
    // Not connected: everything is backlog.
    outbox.disconnected();
    let mut out = Vec::new();
    while let Some((unit, _)) = outbox.next_backlog().unwrap() {
        outbox.mark_sent(unit.seq);
        out.push((
            unit.seq,
            unit.time_us,
            SealedPiece::from_unit(&unit).unwrap(),
        ));
    }
    outbox.disconnected();
    out
}

/// One object put together from its pieces: its name, its bytes, and its
/// manifest if it ended.
struct Object {
    name: String,
    start_seq: u64,
    start_time_us: i64,
    bytes: Vec<u8>,
    manifest: Option<SealedManifest>,
}

fn objects(pieces: &[(u64, i64, SealedPiece)]) -> BTreeMap<u32, Object> {
    let mut out: BTreeMap<u32, Object> = BTreeMap::new();
    for (seq, time_us, piece) in pieces {
        match piece {
            SealedPiece::Start {
                object,
                object_key,
                header,
            } => {
                out.insert(
                    *object,
                    Object {
                        name: object_key.clone(),
                        start_seq: *seq,
                        start_time_us: *time_us,
                        bytes: header.to_vec(),
                        manifest: None,
                    },
                );
            }
            SealedPiece::Chunk {
                object,
                index,
                ciphertext,
                ..
            } => {
                let found = out.get_mut(object).expect("a chunk after its start");
                assert_eq!(
                    *seq,
                    found.start_seq + 1 + u64::from(*index),
                    "numbered in order"
                );
                found.bytes.extend_from_slice(ciphertext);
            }
            SealedPiece::Manifest { object, manifest } => {
                let found = out.get_mut(object).expect("a manifest after its start");
                assert_eq!(
                    *seq,
                    found.start_seq + 1 + manifest.chunks,
                    "numbered in order"
                );
                found.manifest = Some(manifest.clone());
            }
        }
    }
    out
}

fn header_key(object: &Object) -> [u8; 32] {
    object.bytes[16..48].try_into().unwrap()
}

fn opened(prefix: Option<&str>, durable: Vec<SeqRange>) -> TrackOpened {
    TrackOpened {
        track: 1,
        durable,
        object_prefix: prefix.map(str::to_owned),
    }
}

/// What the session does when a sealed track opens with `secret`'s key.
fn open_track(
    backup: &Backup,
    track: &SealedTrack,
    secret: &[u8; 32],
    durable: Vec<SeqRange>,
) -> Result<(), &'static str> {
    *lock(&track.state.opened_key) = Some(key_of(secret));
    on_opened(&backup.shared, &track.state, &opened(Some(PREFIX), durable))
}

/// What the session does when it ends.
fn disconnect(track: &SealedTrack) {
    lock(&track.state.outbox).disconnected();
    *lock(&track.state.opened_key) = None;
    if let Some(seal) = &track.state.seal {
        lock(seal).disconnected();
    }
}

#[tokio::test]
async fn sealed_pieces_are_numbered_one_after_another_and_open_with_the_customers_secret() {
    let (backup, track) = ready(&SECRET);
    push_pictures(&track, 0..100);
    backup.stop().await;
    let all = pieces(&track);
    assert_eq!(all.first().map(|p| p.0), Some(1));
    // No unit number skipped: objects follow each other too.
    for (i, (seq, _, _)) in all.iter().enumerate() {
        assert_eq!(*seq, i as u64 + 1);
    }
    let objects = objects(&all);
    assert_eq!(objects.len(), 2, "one object per minute");
    for (number, object) in &objects {
        assert!(object.name.starts_with(PREFIX), "{}", object.name);
        assert!(object.name.ends_with(&format!("-o{number}.mp4")));
        assert_eq!(header_key(object), public_of(&SECRET));
        let manifest = object.manifest.as_ref().expect("finished at stop");
        assert!(manifest.complete);
        let plain = open_object(&SECRET, &object.name, &object.bytes).unwrap();
        assert_eq!(&plain[4..8], b"ftyp");
        assert_eq!(
            open_object(&OTHER_SECRET, &object.name, &object.bytes),
            Err(OpenError::WrongKey)
        );
    }
    // The second object starts at the minute's first keyframe.
    assert_eq!(objects[&1].manifest.as_ref().unwrap().start_us, MINUTE0_US);
    assert_eq!(objects[&0].manifest.as_ref().unwrap().frames, 50);
    assert_eq!(objects[&1].manifest.as_ref().unwrap().frames, 50);
}

#[tokio::test]
async fn without_a_valid_key_nothing_is_sealed_or_kept() {
    let low_order = "00".repeat(32);
    for (seal_key, error) in [
        (None, SealKeyError::Missing),
        (Some(String::new()), SealKeyError::Missing),
        (Some("zz".repeat(32)), SealKeyError::Malformed),
        (
            Some(hex(&public_of(&SECRET))[..20].to_owned()),
            SealKeyError::Malformed,
        ),
        (Some(low_order), SealKeyError::LowOrder),
    ] {
        let claims = ticket(seal_key);
        assert_eq!(
            key_in(&claims, "cam-1", SealKeyPolicy::portal_ticket()),
            Err(error.clone())
        );
        let backup = backup(None);
        lock(&backup.shared.prefixes).insert("cam-1".into(), PREFIX.into());
        learn_keys(&backup.shared, &claims);
        let track = backup.sealed_track("cam-1", spec(false));
        push_pictures(&track, 0..60);
        assert_eq!(lock(&track.state.outbox).counts().units, 0, "{error:?}");
        assert_eq!(track.refusal().as_deref(), Some(NO_KEY));
        let status = backup.status();
        assert_eq!(status.tracks[0].refused.as_deref(), Some(NO_KEY));
        // Nothing to finish at stop either.
        backup.stop().await;
        assert_eq!(lock(&track.state.outbox).counts().units, 0);
    }
    // No ticket for another camera's key either.
    assert_eq!(
        key_in(
            &ticket_for(&SECRET),
            "cam-2",
            SealKeyPolicy::portal_ticket()
        ),
        Err(SealKeyError::Missing)
    );
}

#[tokio::test]
async fn a_key_withdrawn_mid_object_ends_it_and_nothing_more_is_sealed() {
    let (backup, track) = ready(&SECRET);
    push_pictures(&track, 0..30);
    learn_keys(&backup.shared, &ticket(None));
    push_pictures(&track, 30..60);
    assert_eq!(track.refusal().as_deref(), Some(NO_KEY));
    let made = objects(&pieces(&track));
    assert_eq!(made.len(), 1);
    let object = &made[&0];
    let manifest = object.manifest.as_ref().expect("ended when the key went");
    assert!(manifest.complete);
    assert_eq!(manifest.frames, 30, "nothing sealed after the key went");
    assert!(open_object(&SECRET, &object.name, &object.bytes).is_ok());
    // The key back: sealing starts again from the current picture group.
    learn_keys(&backup.shared, &ticket_for(&SECRET));
    assert_eq!(track.refusal(), None);
    push_pictures(&track, 60..61);
    let made = objects(&pieces(&track));
    assert_eq!(made[&1].start_time_us, picture(50).time_us);
    backup.stop().await;
}

#[tokio::test]
async fn a_key_change_ends_the_object_at_the_next_keyframe_and_says_so() {
    let (backup, track) = ready(&SECRET);
    push_pictures(&track, 0..10);
    learn_keys(&backup.shared, &ticket_for(&OTHER_SECRET));
    // Mid picture group: the open object goes on under the old key until
    // the keyframe at 25 (the minute is at 50).
    push_pictures(&track, 10..40);
    backup.stop().await;
    let made = objects(&pieces(&track));
    assert_eq!(made.len(), 2);
    let (old, new) = (&made[&0], &made[&1]);
    assert_eq!(header_key(old), public_of(&SECRET));
    assert_eq!(header_key(new), public_of(&OTHER_SECRET));
    assert_eq!(old.manifest.as_ref().unwrap().frames, 25);
    assert_eq!(new.manifest.as_ref().unwrap().start_us, picture(25).time_us);
    assert!(open_object(&SECRET, &old.name, &old.bytes).is_ok());
    assert!(open_object(&OTHER_SECRET, &new.name, &new.bytes).is_ok());
    let expected = format!(
        "Backup key changed ({} -> {}).",
        key_of(&SECRET).fingerprint(),
        key_of(&OTHER_SECRET).fingerprint()
    );
    assert_eq!(track.notice().as_deref(), Some(expected.as_str()));
    assert_eq!(
        backup.status().tracks[0].notice.as_deref(),
        Some(expected.as_str())
    );
}

#[tokio::test]
async fn while_open_a_track_seals_to_the_key_it_opened_with_and_a_new_one_needs_a_new_session() {
    let (backup, track) = ready(&SECRET);
    open_track(&backup, &track, &SECRET, vec![]).unwrap();
    push_pictures(&track, 0..30);
    learn_keys(&backup.shared, &ticket_for(&OTHER_SECRET));
    // The ingest checks objects against the key the track opened with.
    assert!(key_moved(&track.state, &ticket_for(&OTHER_SECRET)));
    assert!(!key_moved(&track.state, &ticket_for(&SECRET)));
    assert!(
        !key_moved(&track.state, &ticket(None)),
        "no key: fail closed instead"
    );
    // Past the keyframe at 25: still the key it opened with.
    push_pictures(&track, 30..45);
    let made = objects(&pieces(&track));
    assert_eq!(made.len(), 1, "still the key it opened with");
    assert_eq!(header_key(&made[&0]), public_of(&SECRET));
    // Once the session ends, the next keyframe starts an object under the new key.
    disconnect(&track);
    push_pictures(&track, 45..60);
    let made = objects(&pieces(&track));
    assert_eq!(made.len(), 2);
    assert_eq!(header_key(&made[&1]), public_of(&OTHER_SECRET));
    assert_eq!(made[&1].start_time_us, picture(50).time_us);
    backup.stop().await;
}

#[tokio::test]
async fn stopping_finishes_the_open_object_and_seals_nothing_after() {
    let (backup, track) = ready(&SECRET);
    push_pictures(&track, 0..30);
    let before = pieces(&track);
    assert!(
        !before
            .iter()
            .any(|(_, _, piece)| matches!(piece, SealedPiece::Manifest { .. })),
        "open before the stop"
    );
    backup.stop().await;
    let after = pieces(&track);
    let Some((_, _, SealedPiece::Manifest { manifest, .. })) = after.last() else {
        panic!("the object was not finished");
    };
    assert!(manifest.complete);
    assert_eq!(manifest.frames, 30);
    let count = after.len();
    push_pictures(&track, 30..60);
    assert_eq!(pieces(&track).len(), count, "nothing after the stop");
}

#[tokio::test]
async fn an_event_clip_ends_its_object_at_once_and_the_next_clip_starts_at_a_keyframe() {
    let (backup, track) = ready(&SECRET);
    push_pictures(&track, 0..30);
    track.end_clip();
    let first = pieces(&track);
    let Some((_, _, SealedPiece::Manifest { manifest, .. })) = first.last() else {
        panic!("the clip's object was not finished");
    };
    assert!(manifest.complete, "finished properly, not cut short");
    assert_eq!(manifest.frames, 30);
    let count = first.len();
    // Ending again, or pictures before the next clip's keyframe: nothing.
    track.end_clip();
    push_pictures(&track, 30..40);
    assert_eq!(pieces(&track).len(), count, "no object without a keyframe");
    // The next clip: a new object from its first keyframe.
    push_pictures(&track, 75..90);
    track.end_clip();
    let all = pieces(&track);
    let made = objects(&all);
    assert_eq!(made.len(), 2);
    assert_eq!(made[&1].start_time_us, picture(75).time_us);
    assert_eq!(made[&1].manifest.as_ref().unwrap().frames, 15);
    assert!(made[&1].manifest.as_ref().unwrap().complete);
    for object in made.values() {
        assert!(open_object(&SECRET, &object.name, &object.bytes).is_ok());
    }
    // The time between: reported as left out, with no unit numbers.
    track.left_out(picture(29).time_us, picture(75).time_us);
    let left = lock(&track.state.outbox).take_left_out();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].reason, GapReason::BetweenEvents);
    assert!(lock(&track.state.outbox).take_given_up().is_empty());
    backup.stop().await;
}

#[tokio::test]
async fn dropping_a_track_finishes_its_object_and_leaves_it_to_be_sent() {
    let (backup, track) = ready(&SECRET);
    push_pictures(&track, 0..30);
    let state = Arc::clone(&track.state);
    drop(track);
    assert!(state.leftover());
    assert!(lock(&backup.shared.tracks).contains_key(&state.number));
    let status = backup.status();
    assert!(status.tracks[0].leftover);
    assert!(lock(&state.outbox).counts().units > 0);
    backup.stop().await;
}

#[tokio::test]
async fn when_not_even_a_picture_group_fits_the_next_keyframe_starts_again() {
    // Room for a chunk and a half, no outage folder: an object of a whole
    // picture group (about 7.5 kB) never fits.
    let backup = Backup::start(
        Config {
            node_key: SigningKey::from_bytes(&[7; 32]),
            recorder: "test".into(),
            tls: crate::tls_config(None).unwrap(),
            seal_keys: SealKeyPolicy::portal_ticket(),
            outage_dir: None,
            memory_bytes_per_track: 4096,
            disk_bytes_per_track: 0,
        },
        Arc::new(Offline),
    );
    lock(&backup.shared.prefixes).insert("cam-1".into(), PREFIX.into());
    learn_keys(&backup.shared, &ticket_for(&SECRET));
    let track = backup.sealed_track("cam-1", spec(false));
    push_pictures(&track, 0..50);
    assert!(
        !lock(&track.state.outbox).take_given_up().is_empty(),
        "objects were given up"
    );
    // The keyframe at 50 starts a new object: its number says how many were
    // started. Each picture group is tried again a few times at most, not
    // once for every picture after it stopped fitting.
    push_pictures(&track, 50..51);
    let started = track.state.seal.as_ref().and_then(|seal| {
        lock(seal)
            .sealer
            .as_ref()
            .and_then(MinuteSealer::open_object)
    });
    assert!(
        started.is_some_and(|n| n <= 8),
        "{started:?} objects started for two picture groups"
    );
    backup.stop().await;
}

#[tokio::test]
async fn nothing_is_sealed_before_an_ingest_names_the_place_then_the_picture_group_is() {
    let backup = backup(None);
    learn_keys(&backup.shared, &ticket_for(&SECRET));
    let track = backup.sealed_track("cam-1", spec(false));
    push_pictures(&track, 0..30);
    assert_eq!(lock(&track.state.outbox).counts().units, 0);
    open_track(&backup, &track, &SECRET, vec![]).unwrap();
    push_pictures(&track, 30..31);
    let objects = objects(&pieces(&track));
    assert_eq!(objects[&0].start_time_us, picture(25).time_us);
    assert!(objects[&0].name.starts_with(PREFIX));
    assert_eq!(
        lock(&backup.shared.prefixes)
            .get("cam-1")
            .map(String::as_str),
        Some(PREFIX)
    );
    backup.stop().await;
}

#[tokio::test]
async fn a_move_gives_up_the_partly_confirmed_object_and_starts_again_from_the_picture_group() {
    let (backup, track) = ready(&SECRET);
    open_track(&backup, &track, &SECRET, vec![]).unwrap();
    push_pictures(&track, 0..40);
    let first = pieces(&track);
    let last_seq = first.last().unwrap().0;
    assert!(last_seq >= 3);
    // The first ingest confirmed the start and a chunk, then the recorder
    // moved to another ingest that holds nothing of the track.
    lock(&track.state.outbox).confirmed(&SeqRanges::from_wire(&[SeqRange(1, 2)]));
    disconnect(&track);
    open_track(&backup, &track, &SECRET, vec![]).unwrap();
    let gaps = lock(&track.state.outbox).take_given_up();
    assert_eq!(gaps.len(), 1);
    assert_eq!(
        gaps[0].seqs,
        SeqRange(3, last_seq),
        "the rest of the object"
    );
    assert_eq!(gaps[0].reason, GapReason::Unknown);
    // A new object, from the picture group's keyframe, numbered after.
    push_pictures(&track, 40..50);
    backup.stop().await;
    let after = pieces(&track);
    assert_eq!(after.first().map(|p| p.0), Some(last_seq + 1));
    let objects = objects(&after);
    assert_eq!(objects.len(), 1);
    let object = &objects[&1];
    assert_eq!(object.start_time_us, picture(25).time_us);
    assert_eq!(object.manifest.as_ref().unwrap().frames, 25);
    assert!(open_object(&SECRET, &object.name, &object.bytes).is_ok());
}

#[tokio::test]
async fn reconnecting_to_the_ingest_that_holds_the_object_gives_up_nothing() {
    let (backup, track) = ready(&SECRET);
    open_track(&backup, &track, &SECRET, vec![]).unwrap();
    push_pictures(&track, 0..40);
    lock(&track.state.outbox).confirmed(&SeqRanges::from_wire(&[SeqRange(1, 2)]));
    disconnect(&track);
    open_track(&backup, &track, &SECRET, vec![SeqRange(1, 2)]).unwrap();
    assert!(lock(&track.state.outbox).take_given_up().is_empty());
    push_pictures(&track, 40..50);
    backup.stop().await;
    // Object 0 goes on (its start was confirmed; the rest is here).
    let rest = pieces(&track);
    assert_eq!(rest.first().map(|p| p.0), Some(3));
    assert!(rest.iter().all(|(_, _, piece)| piece.object() == 0));
    assert!(matches!(
        rest.last(),
        Some((_, _, SealedPiece::Manifest { .. }))
    ));
}

#[tokio::test]
async fn objects_sealed_during_an_outage_to_a_replaced_key_are_given_up_when_the_track_opens() {
    let (backup, track) = ready(&SECRET);
    // An outage: sealed to the ticket's key, nothing sent. Object 0 ends at
    // the minute, object 1 is open.
    push_pictures(&track, 0..60);
    let held = pieces(&track);
    let last_seq = held.last().unwrap().0;
    assert_eq!(objects(&held).len(), 2);
    // Meanwhile the customer replaced the key; the track opens with the new one.
    learn_keys(&backup.shared, &ticket_for(&OTHER_SECRET));
    open_track(&backup, &track, &OTHER_SECRET, vec![]).unwrap();
    let gaps = lock(&track.state.outbox).take_given_up();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].seqs, SeqRange(1, last_seq), "both objects, whole");
    // The open object starts again from its picture group, under the new key.
    backup.stop().await;
    let after = pieces(&track);
    assert_eq!(after.first().map(|p| p.0), Some(last_seq + 1));
    let objects = objects(&after);
    assert_eq!(objects.keys().copied().collect::<Vec<_>>(), [2]);
    assert_eq!(header_key(&objects[&2]), public_of(&OTHER_SECRET));
    assert_eq!(objects[&2].start_time_us, picture(50).time_us);
    assert!(track.notice().is_some_and(|n| n.contains("->")));
}

#[tokio::test]
async fn an_object_whose_start_was_confirmed_is_not_given_up_for_a_new_key() {
    let (backup, track) = ready(&SECRET);
    open_track(&backup, &track, &SECRET, vec![]).unwrap();
    push_pictures(&track, 0..30);
    lock(&track.state.outbox).confirmed(&SeqRanges::from_wire(&[SeqRange(1, 1)]));
    disconnect(&track);
    // The same ingest, a new key: only starts are checked against it, and
    // this object's start is stored already.
    open_track(&backup, &track, &OTHER_SECRET, vec![SeqRange(1, 1)]).unwrap();
    assert!(lock(&track.state.outbox).take_given_up().is_empty());
    backup.stop().await;
}

#[tokio::test]
async fn objects_named_for_another_place_are_given_up_and_the_new_place_is_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let backup = backup(Some(dir.path().to_owned()));
    lock(&backup.shared.prefixes).insert("cam-1".into(), PREFIX.into());
    learn_keys(&backup.shared, &ticket_for(&SECRET));
    let track = backup.sealed_track("cam-1", spec(false));
    push_pictures(&track, 0..30);
    let last_seq = pieces(&track).last().unwrap().0;
    *lock(&track.state.opened_key) = Some(key_of(&SECRET));
    let elsewhere = "backup/org-2/cam-1/";
    on_opened(
        &backup.shared,
        &track.state,
        &opened(Some(elsewhere), vec![]),
    )
    .unwrap();
    let gaps = lock(&track.state.outbox).take_given_up();
    assert_eq!(gaps[0].seqs, SeqRange(1, last_seq));
    assert_eq!(
        read_prefixes(Some(dir.path()))
            .get("cam-1")
            .map(String::as_str),
        Some(elsewhere)
    );
    push_pictures(&track, 30..31);
    let objects = objects(&pieces(&track));
    assert!(objects[&1].name.starts_with(elsewhere));
    backup.stop().await;
}

#[tokio::test]
async fn a_track_opened_without_a_usable_place_or_key_is_not_used() {
    let (backup, track) = ready(&SECRET);
    *lock(&track.state.opened_key) = Some(key_of(&SECRET));
    assert_eq!(
        on_opened(&backup.shared, &track.state, &opened(None, vec![])),
        Err(NEEDS_UPDATE)
    );
    assert_eq!(
        on_opened(&backup.shared, &track.state, &opened(Some("../x/"), vec![])),
        Err(BAD_PREFIX)
    );
    *lock(&track.state.opened_key) = None;
    assert_eq!(
        on_opened(&backup.shared, &track.state, &opened(Some(PREFIX), vec![])),
        Err(NO_KEY)
    );
    backup.stop().await;
}

#[test]
fn object_prefixes_are_checked() {
    for good in [PREFIX, "a/", "backup/o.1/c_2-x~/"] {
        assert!(usable_prefix(good), "{good}");
    }
    let long = format!("{}/", "a".repeat(MAX_PREFIX_BYTES));
    for bad in [
        "",
        "/",
        "/backup/o/c/",
        "backup/o/c",
        "backup//c/",
        "backup/../c/",
        "backup/./c/",
        "backup/o c/",
        "backup/o%2f/",
        "backup\\o/",
        long.as_str(),
    ] {
        assert!(!usable_prefix(bad), "{bad:?}");
    }
}

#[test]
fn prefixes_on_disk_that_are_not_usable_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(PREFIXES_FILE),
        r#"{"cam-1":"backup/o/c/","cam-2":"../../etc/"}"#,
    )
    .unwrap();
    let prefixes = read_prefixes(Some(dir.path()));
    assert_eq!(prefixes.len(), 1);
    assert_eq!(prefixes["cam-1"], "backup/o/c/");
    assert!(read_prefixes(None).is_empty());
}

#[test]
fn only_refusals_of_an_ingest_without_sealed_tracks_mean_it_needs_an_update() {
    assert!(refusal_needs_update(TrackRefusal::UnsupportedCodec));
    assert!(refusal_needs_update(TrackRefusal::Unknown));
    for code in [
        TrackRefusal::NotInPlan,
        TrackRefusal::OverResolution,
        TrackRefusal::OverFrameRate,
        TrackRefusal::OverBitrate,
        TrackRefusal::BadTrack,
        TrackRefusal::NeedsUpdate,
    ] {
        assert!(!refusal_needs_update(code), "{code:?}");
    }
}

#[test]
fn a_sealed_track_declares_its_size_rate_and_sound() {
    let format = spec(true).format();
    assert_eq!(format.codec, Codec::H264);
    assert_eq!((format.width, format.height), (Some(1920), Some(1080)));
    let sealed = format.sealed.unwrap();
    assert_eq!(sealed.scheme, SealedScheme::Nwseal2Fmp4);
    assert_eq!(sealed.chunk_bytes, CHUNK_BYTES);
    assert_eq!(
        SealedTrackSpec::new(Codec::H265, 1, 1, 1.0, false).chunk_bytes,
        DEFAULT_CHUNK_BYTES
    );
    assert_eq!(sealed.fps, 25.0);
    assert!(sealed.sound);
    let mut odd = spec(false);
    odd.fps = f64::NAN;
    assert_eq!(odd.format().sealed.unwrap().fps, 1.0);
    assert!(!odd.format().sealed.unwrap().sound);
}

#[tokio::test]
async fn sound_goes_into_the_objects_only_when_the_track_declared_it() {
    let aac = AudioConfig::from_audio_specific_config(&AAC_48K_STEREO).unwrap();
    for declared in [true, false] {
        let backup = backup(None);
        lock(&backup.shared.prefixes).insert("cam-1".into(), PREFIX.into());
        learn_keys(&backup.shared, &ticket_for(&SECRET));
        let track = backup.sealed_track("cam-1", spec(declared));
        track.set_sound(Some(aac.clone()));
        let mut k = 0;
        for n in 0..40 {
            track.push(picture(n));
            while sound(k).time_us <= picture(n).time_us {
                track.push(sound(k));
                k += 1;
            }
        }
        backup.stop().await;
        let objects = objects(&pieces(&track));
        let manifest = objects[&0].manifest.as_ref().unwrap();
        assert_eq!(manifest.sound, declared);
    }
}

#[tokio::test]
async fn a_new_size_or_rate_is_declared_the_next_time_the_track_opens() {
    let (backup, track) = ready(&SECRET);
    track.set_fps(12.5);
    track.set_size(1280, 720);
    let format = lock(&track.state.format).clone();
    assert_eq!((format.width, format.height), (Some(1280), Some(720)));
    assert_eq!(format.sealed.unwrap().fps, 12.5);
    backup.stop().await;
}

#[test]
fn a_sealed_part_becomes_the_piece_the_protocol_carries() {
    let header = [3u8; HEADER_BYTES];
    let piece = piece_of(SealedPart::Start {
        object: 4,
        object_key: "k".into(),
        header,
    })
    .unwrap();
    assert_eq!(
        piece,
        SealedPiece::Start {
            object: 4,
            object_key: "k".into(),
            header
        }
    );
    assert_eq!(
        piece_of(SealedPart::Chunk {
            object: 4,
            index: u64::from(u32::MAX) + 1,
            last: false,
            bytes: vec![]
        }),
        None,
        "an index the protocol cannot carry"
    );
}
