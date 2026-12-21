use super::*;
use crate::fmp4::tests::{
    all, annexb, be32, boxes, child, kinds, trafs, unhex, video_unit, AAC_48K_STEREO, H264_SPS,
};
use curve25519_dalek::montgomery::MontgomeryPoint;
use nw_backup_protocol::{
    frame::flags,
    limits::Limits,
    seal::{open_object, KeySource, OpenError, SealKeyPolicy, TicketKeys},
    ticket::{hex, CameraGrant, Ticket, TICKET_VERSION},
};

const MS: u64 = 1_000_000;
const SECRET: [u8; 32] = [0x11; 32];
const OTHER_SECRET: [u8; 32] = [0x22; 32];
const PREFIX: &str = "backup/org-1/cam-1/";
const EPOCH: u64 = 0x0123_4567_89ab_cdef;
/// A UTC minute boundary, µs.
const MINUTE0_US: i64 = 29_952_000 * MINUTE_US;
/// Where the camera connection's clock starts.
const PTS0: u64 = 5_000 * MS;
/// 25 pictures a second.
const FRAME_NS: u64 = 40 * MS;
const FRAME_US: i64 = 40_000;
/// 1024 samples at 48 kHz.
const SOUND_FRAME_NS: i128 = 1024 * NS_PER_SECOND / 48_000;

fn public_of(secret: &[u8; 32]) -> [u8; 32] {
    MontgomeryPoint::mul_base_clamped(*secret).to_bytes()
}

/// The key a ticket names for the camera, as a recorder gets it.
fn key_from(secret: &[u8; 32], ticket_id: &str) -> CustomerSealKey {
    let ticket = Ticket {
        v: TICKET_VERSION,
        id: ticket_id.into(),
        org_id: "org-1".into(),
        node_id: "node-1".into(),
        node_key: "00".repeat(32),
        audience: "ingest-1".into(),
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
            seal_key: Some(hex(&public_of(secret))),
            priced: None,
            require_sealed: false,
            mode: nw_backup_protocol::ticket::BackupMode::Continuous,
            pre_roll_s: None,
            post_roll_s: None,
            trip_name: None,
            trip_ends_at_ms: None,
        }],
    };
    TicketKeys {
        ticket: &ticket,
        policy: SealKeyPolicy::portal_ticket(),
    }
    .key_for("cam-1")
    .unwrap()
}

/// Deterministic, never repeating within a test.
fn test_random() -> RandomSource {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    Box::new(move |buf: &mut [u8]| {
        for byte in buf.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
        Ok(())
    })
}

fn aac() -> AudioConfig {
    AudioConfig::from_audio_specific_config(&AAC_48K_STEREO).unwrap()
}

fn sealer_with(chunk_bytes: u32, sound: Option<AudioConfig>) -> MinuteSealer {
    let mut settings = MinuteSettings::new(PREFIX, EPOCH, Codec::H264);
    settings.chunk_bytes = chunk_bytes;
    MinuteSealer::new(settings, key_from(&SECRET, "t-1"), sound, test_random()).unwrap()
}

/// A sealer for video alone.
fn video_sealer() -> MinuteSealer {
    sealer_with(DEFAULT_CHUNK_BYTES, None)
}

/// `n` in four bytes that are never zero (inside a NAL unit).
fn tag(n: u64) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| ((n >> shift) & 0x7f) as u8 | 0x80)
}

fn untag(bytes: &[u8]) -> u64 {
    bytes[..4]
        .iter()
        .fold(0, |n, byte| (n << 7) | u64::from(byte & 0x7f))
}

/// Picture `n` of a 25-a-second stream, `size` bytes of slice data, at
/// `pts`, arriving `at_us`.
fn picture_with(n: u64, keyframe: bool, at_us: i64, pts: u64, size: usize) -> MediaUnit {
    let mut slice = vec![if keyframe { 0x65 } else { 0x41 }, 0x88];
    slice.extend_from_slice(&tag(n));
    slice.extend((0..size).map(|i| (n as u8 ^ i as u8) | 1));
    MediaUnit {
        media: MediaKind::Video,
        flags: if keyframe { flags::KEYFRAME } else { 0 },
        track: 0,
        seq: 0,
        time_us: at_us,
        pts_ns: Some(pts),
        dts_ns: Some(pts),
        data: video_unit(&slice, keyframe),
    }
}

/// Picture `n` captured at `n` × 40 ms, arriving at `first_us` plus that.
fn picture(n: u64, keyframe: bool, first_us: i64) -> MediaUnit {
    picture_with(
        n,
        keyframe,
        first_us + n as i64 * FRAME_US,
        PTS0 + n * FRAME_NS,
        16,
    )
}

/// Sound frame `k` (raw AAC stand-in that says its number), arriving `at_us`.
fn sound(k: u64, at_us: i64) -> MediaUnit {
    let mut data = (k as u32).to_be_bytes().to_vec();
    data.extend_from_slice(&[0x21; 8]);
    MediaUnit {
        media: MediaKind::Audio,
        flags: flags::KEYFRAME,
        track: 0,
        seq: 0,
        time_us: at_us,
        pts_ns: None,
        dts_ns: None,
        data,
    }
}

/// Pictures `range` with a keyframe every `gop` (the first at `n % gop ==
/// phase`).
fn push_pictures(
    sealer: &mut MinuteSealer,
    range: std::ops::Range<u64>,
    gop: u64,
    phase: u64,
    first_us: i64,
) {
    for n in range {
        sealer
            .push(&picture(n, n % gop == phase, first_us))
            .unwrap();
    }
}

#[derive(Debug, Default)]
struct Object {
    key: String,
    header: Vec<u8>,
    chunks: Vec<(bool, Vec<u8>)>,
    manifest: Option<ObjectManifest>,
}

impl Object {
    fn sealed(&self) -> Vec<u8> {
        let mut out = self.header.clone();
        for (_, bytes) in &self.chunks {
            out.extend_from_slice(bytes);
        }
        out
    }

    fn open(&self, secret: &[u8; 32]) -> Result<Vec<u8>, OpenError> {
        open_object(secret, &self.key, &self.sealed())
    }

    fn manifest(&self) -> &ObjectManifest {
        self.manifest.as_ref().unwrap()
    }
}

/// The parts grouped by object, checking their order.
fn objects(parts: Vec<SealedPart>) -> Vec<Object> {
    let mut out: Vec<Object> = Vec::new();
    for part in parts {
        match part {
            SealedPart::Start {
                object,
                object_key,
                header,
            } => {
                assert_eq!(object as usize, out.len(), "objects in order");
                out.push(Object {
                    key: object_key,
                    header: header.to_vec(),
                    ..Object::default()
                });
            }
            SealedPart::Chunk {
                object,
                index,
                last,
                bytes,
            } => {
                let open = &mut out[object as usize];
                assert!(open.manifest.is_none(), "a chunk after the manifest");
                assert!(!open.chunks.iter().any(|(last, _)| *last), "after the last");
                assert_eq!(index as usize, open.chunks.len(), "chunks in order");
                open.chunks.push((last, bytes));
            }
            SealedPart::Manifest { object, manifest } => {
                let open = &mut out[object as usize];
                assert!(open.manifest.is_none());
                assert_eq!(manifest.object_key, open.key);
                assert_eq!(manifest.chunks as usize, open.chunks.len());
                open.manifest = Some(manifest);
            }
        }
    }
    out
}

/// One sample of an MP4 file's fragments.
#[derive(Debug)]
struct Sample {
    track: u32,
    /// Decoding time, in the track's timescale.
    decode: u64,
    /// Presentation less decoding time.
    offset: i32,
    keyframe: bool,
    data: Vec<u8>,
}

/// Every sample in the fragments of `file`, in file order.
fn samples(file: &[u8]) -> Vec<Sample> {
    let mut out = Vec::new();
    for top in boxes(file) {
        if &top.kind != b"moof" {
            continue;
        }
        for (track, base, run) in trafs(top.body) {
            let mut decode = base;
            let mut at = top.at + run.data_offset as usize;
            for sample in run.samples {
                let size = sample.size as usize;
                out.push(Sample {
                    track,
                    decode,
                    offset: sample.offset.unwrap_or(0),
                    // Sound samples are all sync samples (tfhd default).
                    keyframe: sample.flags.is_none_or(|flags| flags & 0x0001_0000 == 0),
                    data: file[at..at + size].to_vec(),
                });
                decode += u64::from(sample.duration);
                at += size;
            }
        }
    }
    out
}

/// The picture numbers of a file's video samples (4-byte length, then the
/// slice header's two bytes, then the tag).
fn picture_numbers(file: &[u8]) -> Vec<u64> {
    samples(file)
        .iter()
        .filter(|s| s.track == 1)
        .map(|s| untag(&s.data[6..]))
        .collect()
}

fn object_key(n: u32, start_us: i64) -> String {
    sealed_object_key(PREFIX, start_us, EPOCH, n)
}

#[test]
fn settings_are_checked() {
    let key = key_from(&SECRET, "t-1");
    let aac_video = MinuteSettings::new(PREFIX, EPOCH, Codec::Aac);
    assert_eq!(
        MinuteSealer::new(aac_video, key.clone(), None, test_random()).unwrap_err(),
        MinuteError::UnsupportedCodec(Codec::Aac)
    );
    let mut tiny = MinuteSettings::new(PREFIX, EPOCH, Codec::H265);
    tiny.chunk_bytes = 4;
    assert_eq!(
        MinuteSealer::new(tiny, key, None, test_random()).unwrap_err(),
        MinuteError::Seal(SealError::ChunkSize)
    );
}

#[test]
fn sealed_units_are_not_camera_media() {
    let mut sealer = video_sealer();
    let sealed = MediaUnit {
        media: MediaKind::Sealed,
        flags: 0,
        track: 1,
        seq: 1,
        time_us: MINUTE0_US,
        pts_ns: None,
        dts_ns: None,
        data: vec![2, 0, 0, 0, 0],
    };
    assert_eq!(sealer.push(&sealed), Err(MinuteError::NotCameraMedia));
    assert!(sealer.take_parts().is_empty());
    assert_eq!(sealer.dropped(), Dropped::default());
}

#[test]
fn a_new_object_starts_at_the_first_keyframe_of_each_minute() {
    let mut sealer = video_sealer();
    // A keyframe every second, at 58, 59, 0 and 1 s past the minute; three
    // pictures before the first one.
    let first_us = MINUTE0_US - 2_120_000;
    push_pictures(&mut sealer, 0..103, 25, 3, first_us);
    sealer.finish().unwrap();
    assert_eq!(sealer.dropped().pictures, 3, "before the first keyframe");

    let objects = objects(sealer.take_parts());
    assert_eq!(objects.len(), 2, "59 s does not start an object; 0 s does");
    // Named by the UTC date and second each starts in (MINUTE0_US is
    // 2026-12-13 00:00:00).
    assert_eq!(
        objects[0].key,
        "backup/org-1/cam-1/2026-12-12/235958Z-0123456789abcdef-o0.mp4"
    );
    assert_eq!(
        objects[1].key,
        "backup/org-1/cam-1/2026-12-13/000000Z-0123456789abcdef-o1.mp4"
    );
    let expected = [(MINUTE0_US - 2_000_000, 3..53), (MINUTE0_US, 53..103)];
    for (number, (object, (start_us, pictures))) in objects.iter().zip(expected).enumerate() {
        assert_eq!(object.key, object_key(number as u32, start_us));
        let manifest = object.manifest();
        assert_eq!(
            *manifest,
            ObjectManifest {
                object_key: object.key.clone(),
                start_us,
                end_us: start_us + 2_000_000,
                frames: 50,
                codec: Codec::H264,
                width: 1920,
                height: 1080,
                sound: false,
                chunks: object.chunks.len() as u64,
                complete: true,
            }
        );
        let file = object.open(&SECRET).unwrap();
        assert_eq!(picture_numbers(&file), pictures.collect::<Vec<_>>());
        let video: Vec<Sample> = samples(&file)
            .into_iter()
            .filter(|s| s.track == 1)
            .collect();
        assert!(video[0].keyframe);
        assert_eq!((video[0].decode, video[0].offset), (0, 0));
    }
}

#[test]
fn fragments_last_at_most_a_second_and_start_at_keyframes() {
    let mut sealer = video_sealer();
    // A keyframe every 2.4 s.
    push_pictures(&mut sealer, 0..150, 60, 0, MINUTE0_US + 1_000_000);
    sealer.finish().unwrap();
    let objects = objects(sealer.take_parts());
    assert_eq!(objects.len(), 1);
    let file = objects[0].open(&SECRET).unwrap();
    let mut runs = Vec::new();
    for moof in all(&file, b"moof") {
        for (track, _, run) in trafs(moof) {
            assert_eq!(track, 1);
            let ticks: u32 = run.samples.iter().map(|s| s.duration).sum();
            assert!(ticks <= 90_000, "a fragment of {ticks} ticks");
            runs.push(run.samples);
        }
    }
    // 1 s, 1 s, 0.4 s up to the keyframe at 2.4 s; the same from it; then
    // what is left at 4.8 s.
    let lengths: Vec<usize> = runs.iter().map(Vec::len).collect();
    assert_eq!(lengths, [25, 25, 10, 25, 25, 10, 25, 5]);
    for run in &runs {
        let keyframes: Vec<bool> = run.iter().map(|s| s.flags == Some(0x0200_0000)).collect();
        // A keyframe only ever starts a fragment.
        assert!(!keyframes[1..].contains(&true));
    }
    assert!(runs[3][0].flags == Some(0x0200_0000) && runs[6][0].flags == Some(0x0200_0000));
}

#[test]
fn a_chunk_open_half_a_second_is_padded_and_sealed_at_a_fragment_end() {
    let mut sealer = video_sealer();
    // Small pictures, a keyframe (so a fragment end) every 0.4 s: chunks fill
    // slowly. The header opens the first chunk at 0 s; at 0.4 s it is too
    // young; at 0.8 s it is padded and sealed. The next fragment opens a
    // chunk at 1.2 s, sealed at 2.0 s; and so on.
    let first_us = MINUTE0_US + 1_000_000;
    let mut sealed_at = Vec::new();
    for n in 0..120 {
        sealer.push(&picture(n, n % 10 == 0, first_us)).unwrap();
        let parts = sealer.take_parts();
        let chunks = parts
            .iter()
            .filter(|part| matches!(part, SealedPart::Chunk { .. }))
            .count();
        if chunks > 0 {
            assert_eq!(chunks, 1);
            sealed_at.push(n);
        }
    }
    assert_eq!(sealed_at, [20, 50, 80, 110]);

    // The same again, keeping the parts, to read the file.
    let mut sealer = video_sealer();
    push_pictures(&mut sealer, 0..120, 10, 0, first_us);
    sealer.finish().unwrap();
    let objects = objects(sealer.take_parts());
    let file = objects[0].open(&SECRET).unwrap();
    let top = boxes(&file);
    let padding: Vec<usize> = top
        .iter()
        .filter(|b| &b.kind == b"free")
        .map(|b| b.at + 8 + b.body.len())
        .collect();
    assert_eq!(padding.len(), 4);
    let chunk = DEFAULT_CHUNK_BYTES as usize;
    assert_eq!(padding, [chunk, 2 * chunk, 3 * chunk, 4 * chunk]);
    // Every chunk but the last is whole.
    let (last, whole) = objects[0].chunks.split_last().unwrap();
    assert!(whole
        .iter()
        .all(|(last, bytes)| !last && bytes.len() == chunk + 16));
    assert!(last.0);
}

#[test]
fn a_fast_stream_is_never_padded() {
    let mut sealer = video_sealer();
    // 3 kB pictures fill a 16 KiB chunk in about 0.2 s.
    let first_us = MINUTE0_US + 1_000_000;
    for n in 0..100 {
        let at = first_us + n as i64 * FRAME_US;
        let unit = picture_with(n, n % 25 == 0, at, PTS0 + n * FRAME_NS, 3000);
        sealer.push(&unit).unwrap();
    }
    sealer.finish().unwrap();
    let objects = objects(sealer.take_parts());
    let file = objects[0].open(&SECRET).unwrap();
    assert!(all(&file, b"free").is_empty());
    assert!(objects[0].chunks.len() > 15);
}

#[test]
fn finishing_seals_the_index_in_the_last_chunk() {
    let mut sealer = video_sealer();
    push_pictures(&mut sealer, 0..60, 25, 0, MINUTE0_US + 1_000_000);
    sealer.finish().unwrap();
    let parts = sealer.take_parts();
    // The last chunk, then the manifest.
    assert!(matches!(
        parts.last(),
        Some(SealedPart::Manifest { manifest, .. }) if manifest.complete
    ));
    assert!(matches!(
        parts.get(parts.len() - 2),
        Some(SealedPart::Chunk { last: true, .. })
    ));
    let objects = objects(parts);
    let file = objects[0].open(&SECRET).unwrap();
    let top = boxes(&file);
    assert_eq!(kinds(&top[..2]), ["ftyp", "moov"]);
    let mfra = top.last().unwrap();
    assert_eq!(&mfra.kind, b"mfra");
    // The index finds the three keyframes, and says how long it is.
    let tfra = child(mfra.body, b"tfra");
    assert_eq!((be32(tfra, 4), be32(tfra, 12)), (1, 3));
    let mfro = child(mfra.body, b"mfro");
    assert_eq!(be32(mfro, 4) as usize, mfra.body.len() + 8);
    // The sealer can go on: the next keyframe starts the next object.
    sealer
        .push(&picture(60, true, MINUTE0_US + 4_000_000))
        .unwrap();
    assert_eq!(sealer.open_object(), Some(1));
}

#[test]
fn a_cut_short_object_opens_as_cut_short_with_whole_boxes() {
    let mut sealer = sealer_with(DEFAULT_CHUNK_BYTES, Some(aac()));
    let first_us = MINUTE0_US + 1_000_000;
    for n in 0..62 {
        sealer.push(&picture(n, n % 25 == 0, first_us)).unwrap();
        // Sound on time, 1024 samples every 21.3 ms.
        let start = n as i64 * FRAME_US;
        for k in (start * 48 / 1024000 + 1)..=((start + FRAME_US) * 48 / 1024000) {
            sealer
                .push(&sound(k as u64, first_us + k * 1024000 / 48))
                .unwrap();
        }
    }
    // Stopped without the end of the minute.
    sealer.cut_short().unwrap();
    let objects = objects(sealer.take_parts());
    assert_eq!(objects.len(), 1);
    let object = &objects[0];
    assert!(object.chunks.iter().all(|(last, _)| !last));
    let manifest = object.manifest();
    assert!(!manifest.complete && manifest.sound);
    // The newest picture was still waiting for its duration.
    assert_eq!(manifest.frames, 61);
    assert_eq!(manifest.end_us, manifest.start_us + 61 * FRAME_US);
    let Err(OpenError::CutShort { opened, chunks }) = object.open(&SECRET) else {
        panic!("not cut short");
    };
    assert_eq!(chunks, manifest.chunks);
    assert!(opened.len().is_multiple_of(DEFAULT_CHUNK_BYTES as usize));
    // `boxes` checks they cover it exactly.
    let top = boxes(&opened);
    assert_eq!(kinds(&top[..2]), ["ftyp", "moov"]);
    assert!(!top.iter().any(|b| &b.kind == b"mfra"));
    assert_eq!(
        picture_numbers(&opened),
        (0..61).collect::<Vec<_>>(),
        "every picture but the newest"
    );
    assert!(samples(&opened).iter().any(|s| s.track == 2));
}

#[test]
fn a_different_key_starts_a_new_object_at_the_next_keyframe() {
    let mut sealer = video_sealer();
    let first_us = MINUTE0_US + 1_000_000;
    push_pictures(&mut sealer, 0..35, 25, 0, first_us);
    // A renewed ticket with the same key changes nothing.
    sealer.set_key(key_from(&SECRET, "t-2"));
    push_pictures(&mut sealer, 35..40, 25, 0, first_us);
    sealer.set_key(key_from(&OTHER_SECRET, "t-3"));
    push_pictures(&mut sealer, 40..60, 25, 0, first_us);
    sealer.finish().unwrap();

    let objects = objects(sealer.take_parts());
    assert_eq!(objects.len(), 2);
    assert_eq!(objects[0].manifest().frames, 50, "the old key until 50");
    assert_eq!(objects[1].key, object_key(1, first_us + 50 * FRAME_US));
    assert_eq!(&objects[0].header[16..48], &public_of(&SECRET));
    assert_eq!(&objects[1].header[16..48], &public_of(&OTHER_SECRET));
    assert_eq!(
        picture_numbers(&objects[0].open(&SECRET).unwrap()),
        (0..50).collect::<Vec<_>>()
    );
    assert_eq!(
        picture_numbers(&objects[1].open(&OTHER_SECRET).unwrap()),
        (50..60).collect::<Vec<_>>()
    );
    assert_eq!(objects[1].open(&SECRET), Err(OpenError::WrongKey));
    assert_eq!(sealer.dropped(), Dropped::default());
}

#[test]
fn a_discontinuity_ends_the_object() {
    let mut sealer = video_sealer();
    let first_us = MINUTE0_US + 1_000_000;
    push_pictures(&mut sealer, 0..30, 25, 0, first_us);
    // The camera connection started again: its clock with it.
    let restarted = |n: u64, keyframe: bool, discontinuity: bool| {
        let mut unit = picture_with(
            n,
            keyframe,
            first_us + n as i64 * FRAME_US,
            (n - 30) * FRAME_NS,
            16,
        );
        if discontinuity {
            unit.flags |= flags::DISCONTINUITY;
        }
        unit
    };
    sealer.push(&restarted(30, false, true)).unwrap();
    assert_eq!(sealer.open_object(), None, "ended at once");
    for n in 31..50 {
        sealer.push(&restarted(n, false, false)).unwrap();
    }
    for n in 50..61 {
        sealer.push(&restarted(n, n == 50, false)).unwrap();
    }
    // A keyframe flagged so starts the next object itself.
    sealer.push(&restarted(61, true, true)).unwrap();
    sealer.push(&restarted(62, false, false)).unwrap();
    sealer.finish().unwrap();
    assert_eq!(sealer.dropped().pictures, 20, "until the next keyframe");

    let objects = objects(sealer.take_parts());
    let numbers: Vec<Vec<u64>> = objects
        .iter()
        .map(|object| {
            assert!(object.manifest().complete);
            picture_numbers(&object.open(&SECRET).unwrap())
        })
        .collect();
    assert_eq!(
        numbers,
        [
            (0..30).collect::<Vec<_>>(),
            (50..61).collect(),
            (61..63).collect()
        ]
    );
}

#[test]
fn new_parameter_sets_start_a_new_object() {
    let mut sealer = video_sealer();
    let first_us = MINUTE0_US + 1_000_000;
    push_pictures(&mut sealer, 0..30, 25, 0, first_us);
    // The camera's encoder settings changed: another PPS.
    let mut slice = vec![0x65, 0x88];
    slice.extend_from_slice(&tag(30));
    let mut unit = picture(30, true, first_us);
    unit.data = annexb(&[&[0x09, 0xf0], &unhex(H264_SPS), &unhex("68ee3c80"), &slice]);
    sealer.push(&unit).unwrap();
    push_pictures(&mut sealer, 31..40, 25, 0, first_us);
    sealer.finish().unwrap();
    let objects = objects(sealer.take_parts());
    assert_eq!(objects.len(), 2);
    assert_eq!(objects[0].manifest().frames, 30);
    assert_eq!(objects[1].manifest().frames, 10);
    assert!(objects.iter().all(|o| o.open(&SECRET).is_ok()));
}

#[test]
fn a_new_sound_format_starts_a_new_object_at_the_next_keyframe() {
    let mut sealer = video_sealer();
    let first_us = MINUTE0_US + 1_000_000;
    push_pictures(&mut sealer, 0..10, 25, 0, first_us);
    sealer.set_sound(Some(aac()));
    // Sound without a track to go in yet.
    sealer.push(&sound(0, first_us + 400_000)).unwrap();
    push_pictures(&mut sealer, 10..30, 25, 0, first_us);
    sealer
        .push(&sound(1, first_us + 25 * FRAME_US + 1000))
        .unwrap();
    sealer.finish().unwrap();
    assert_eq!(sealer.dropped().sound_frames, 1);
    let objects = objects(sealer.take_parts());
    assert_eq!(objects.len(), 2);
    assert!(!objects[0].manifest().sound);
    assert!(objects[1].manifest().sound);
    let file = objects[1].open(&SECRET).unwrap();
    assert_eq!(all(child(&file, b"moov"), b"trak").len(), 2);
}

#[test]
fn a_failing_random_source_seals_nothing_and_the_next_keyframe_tries_again() {
    let settings = MinuteSettings::new(PREFIX, EPOCH, Codec::H264);
    let mut fail = true;
    let mut good = test_random();
    let random: RandomSource = Box::new(move |buf: &mut [u8]| {
        if fail {
            fail = false;
            return Err(SealError::NoRandomness);
        }
        good(buf)
    });
    let mut sealer = MinuteSealer::new(settings, key_from(&SECRET, "t-1"), None, random).unwrap();
    let first_us = MINUTE0_US + 1_000_000;
    assert_eq!(
        sealer.push(&picture(0, true, first_us)),
        Err(MinuteError::Seal(SealError::NoRandomness))
    );
    assert!(sealer.take_parts().is_empty());
    push_pictures(&mut sealer, 1..30, 25, 0, first_us);
    sealer.finish().unwrap();
    let objects = objects(sealer.take_parts());
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].key, object_key(0, first_us + 25 * FRAME_US));
}

// ---------------------------------------------------------------------------
// One timeline for video and sound
// ---------------------------------------------------------------------------

/// How the test camera's units reach the recorder.
struct Network {
    /// Every unit's least delay.
    latency_us: i64,
    /// Up to this much more, at random (twice as much for keyframes).
    jitter_us: i64,
    /// Sound frames come two at a time (the first waits for the second).
    pairs: bool,
    /// Sound captured in this span (seconds from the first picture) is lost.
    lost: Option<(f64, f64)>,
}

/// Six seconds of a camera: 25 pictures a second (a keyframe each second),
/// and AAC frames from 0.3 s before the first picture; every unit in the
/// order it arrives. Sound frame `k` is captured at `k` × 1024 / 48000 s
/// from 0.3 s before the first picture.
fn camera(network: &Network) -> Vec<MediaUnit> {
    let origin_us = MINUTE0_US + 10_000_000;
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut jitter = |most: i64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        if most == 0 {
            0
        } else {
            (state % (most as u64 + 1)) as i64
        }
    };
    let mut units = Vec::new();
    // Each track arrives in order: a late unit holds back the ones after it.
    let mut last_us = i64::MIN;
    for n in 0..150u64 {
        let keyframe = n % 25 == 0;
        let most = if keyframe {
            2 * network.jitter_us
        } else {
            network.jitter_us
        };
        let at = origin_us + n as i64 * FRAME_US + network.latency_us + jitter(most);
        last_us = last_us.max(at);
        units.push(picture_with(n, keyframe, last_us, PTS0 + n * FRAME_NS, 16));
    }
    let mut last_us = i64::MIN;
    for k in 0..300u64 {
        let captured_us = sound_capture_us(k);
        if network
            .lost
            .is_some_and(|(from, to)| (from * 1e6..to * 1e6).contains(&(captured_us as f64)))
        {
            continue;
        }
        let sent_us = if network.pairs && k % 2 == 0 {
            sound_capture_us(k + 1)
        } else {
            captured_us
        };
        let at = origin_us + sent_us + network.latency_us + jitter(network.jitter_us);
        last_us = last_us.max(at);
        units.push(sound(k, last_us));
    }
    // In arrival order (a stable sort keeps each track's own order on ties).
    units.sort_by_key(|unit| unit.time_us);
    units
}

/// When sound frame `k` was captured, µs from the first picture.
fn sound_capture_us(k: u64) -> i64 {
    -300_000 + (k as i64 * 1024 * 1_000_000) / 48_000
}

/// Each sound frame's number and where it is, in ns from the first picture.
fn sound_places(file: &[u8]) -> Vec<(u64, i128)> {
    samples(file)
        .iter()
        .filter(|s| s.track == 2)
        .map(|s| {
            let k = u64::from(be32(&s.data, 0));
            (k, i128::from(s.decode) * NS_PER_SECOND / 48_000)
        })
        .collect()
}

fn seal_camera(network: &Network) -> Vec<u8> {
    let mut sealer = sealer_with(DEFAULT_CHUNK_BYTES, Some(aac()));
    for unit in camera(network) {
        sealer.push(&unit).unwrap();
    }
    sealer.finish().unwrap();
    let objects = objects(sealer.take_parts());
    assert_eq!(objects.len(), 1);
    let file = objects[0].open(&SECRET).unwrap();
    // The video keeps its own clock whatever the network did.
    let video: Vec<(u64, i32)> = samples(&file)
        .iter()
        .filter(|s| s.track == 1)
        .map(|s| (s.decode, s.offset))
        .collect();
    let expected: Vec<(u64, i32)> = (0..150).map(|n| (n * 3600, 0)).collect();
    assert_eq!(video, expected);
    file
}

#[test]
fn sound_on_time_lands_exactly_where_it_was_captured() {
    let file = seal_camera(&Network {
        latency_us: 80_000,
        jitter_us: 0,
        pairs: false,
        lost: None,
    });
    let places = sound_places(&file);
    // From the first frame captured with or after the first picture.
    assert_eq!(places[0].0, 15);
    assert_eq!(places.len(), 300 - 15);
    for (k, at) in places {
        let captured = i128::from(sound_capture_us(k)) * 1000;
        assert!(
            (at - captured).abs() <= 21_000,
            "frame {k}: {at} for {captured}"
        );
    }
}

#[test]
fn sound_stays_within_a_frame_of_the_video_despite_jitter() {
    let file = seal_camera(&Network {
        latency_us: 80_000,
        jitter_us: 30_000,
        pairs: true,
        lost: None,
    });
    let places = sound_places(&file);
    let mut worst: i128 = 0;
    for &(k, at) in &places {
        let captured = i128::from(sound_capture_us(k)) * 1000;
        if captured >= 2 * NS_PER_SECOND {
            worst = worst.max((at - captured).abs());
        }
    }
    assert!(
        worst <= SOUND_FRAME_NS,
        "{worst} ns off once settled (one frame: {SOUND_FRAME_NS})"
    );
    // Back to back: each frame starts where the one before ended or later.
    assert!(places
        .windows(2)
        .all(|w| w[1].1 - w[0].1 >= SOUND_FRAME_NS - 1));
    // Few frames dropped to stay in line.
    let kept = places.iter().filter(|(k, _)| (40..290).contains(k)).count();
    assert!(kept >= 245, "{kept} of 250 frames kept");
}

#[test]
fn sound_after_an_outage_comes_back_at_its_time() {
    let file = seal_camera(&Network {
        latency_us: 80_000,
        jitter_us: 0,
        pairs: false,
        lost: Some((2.0, 3.0)),
    });
    let places = sound_places(&file);
    assert!(places
        .iter()
        .all(|(k, _)| !(2_000_000..3_000_000).contains(&sound_capture_us(*k))));
    for (k, at) in places {
        let captured = i128::from(sound_capture_us(k)) * 1000;
        assert!(
            (at - captured).abs() <= 21_000,
            "frame {k}: {at} for {captured}"
        );
    }
}

#[test]
fn the_sound_clock_ignores_one_late_frame_and_follows_a_lasting_shift() {
    let config = aac();
    let frame = SOUND_FRAME_NS;
    let mut clock = SoundClock::new(&config, 0, 0);
    assert_eq!(clock.take_place(), 0);
    let mut target = frame;
    let mut arrived_us = 21_333;
    // One frame 40 ms late, the next ones on time: nothing moves.
    let late = clock.place(target + 40 * i128::from(MS), arrived_us + 40_000);
    assert_eq!(late, Some(frame));
    for _ in 0..60 {
        target += frame;
        arrived_us += 21_333;
        let place = clock.place(target, arrived_us).unwrap();
        // Places are whole samples; targets here a whole ns per frame less.
        assert!((place - target).abs() <= 1000, "{place} for {target}");
    }
    // From now on every frame arrives 100 ms later than before: once a
    // window has seen it, a gap of 100 ms puts the sound back in line.
    let shift = 100 * i128::from(MS);
    let mut last = 0;
    for _ in 0..120 {
        target += frame;
        arrived_us += 21_333;
        last = clock.place(target + shift, arrived_us).unwrap() - (target + shift);
    }
    assert!(last.abs() <= frame, "{last} ns off");
}
