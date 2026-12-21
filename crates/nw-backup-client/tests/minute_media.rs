//! Sealed minutes against real demuxers and decoders. ffmpeg encodes a short
//! camera-like stream (see `media::encode`); its packets go to a
//! `MinuteSealer` as a recorder receives them (Annex-B pictures with their
//! stream times, raw AAC frames with only arrival times, in arrival order).
//! Each sealed object is put together from its header and chunks, opened
//! with the customer's secret, and the MP4 inside must read back in ffmpeg
//! and GStreamer: the source's pictures, at their presentation times, and
//! the sound where it was captured, within one sound frame.
//!
//! H.264 also crosses a minute boundary, so the second object must start at
//! a keyframe and play on its own. Each check is skipped, with a message,
//! where its tool or encoder is missing. Files go to a temporary folder,
//! except what `export_sealed_minutes` writes when `NW_SEALED_EXPORT_DIR` is
//! set.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented
)] // test code

mod media;

use curve25519_dalek::montgomery::MontgomeryPoint;
use media::{
    adts_header_len, audio_specific_config, encode, ffmpeg, gstreamer_reads, number, packet_times,
    packets, path, picture_hashes, probe, relative, tools_for, Packet,
};
use nw_backup_client::{
    fmp4::{AudioConfig, MIN_BOX_BYTES},
    minute::{MinuteSealer, MinuteSettings, ObjectManifest, RandomSource, SealedPart},
};
use nw_backup_protocol::{
    frame::{flags, MediaKind, MediaUnit},
    limits::Limits,
    messages::Codec,
    seal::{open_object, CustomerSealKey, KeySource, SealKeyPolicy, TicketKeys, TAG_BYTES},
    ticket::{hex, CameraGrant, Ticket, TICKET_VERSION},
};

const SECRET: [u8; 32] = [0x5a; 32];
const PREFIX: &str = "backup/org-1/cam-1/";
const MINUTE_US: i64 = 60_000_000;
/// A UTC minute boundary, µs.
const MINUTE0_US: i64 = 29_952_000 * MINUTE_US;
/// Arrival after capture.
const LATENCY_US: i64 = 80_000;

#[test]
fn sealed_h264_minutes_open_and_play() {
    check(Codec::H264, true);
}

#[test]
fn a_sealed_h265_minute_opens_and_plays() {
    check(Codec::H265, false);
}

fn check(codec: Codec, cross_minute: bool) {
    let (encoder, name, tag) = match codec {
        Codec::H264 => ("libx264", "h264", "avc1"),
        _ => ("libx265", "hevc", "hvc1"),
    };
    if !tools_for(encoder) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.ts");
    encode(encoder, &source);
    let packets = packets(&source);
    let first_pts = packets.iter().find(|p| p.video).unwrap().pts;
    let start_us = start_us(cross_minute);
    let sealed = seal(codec, &packets, first_pts, start_us);
    assert_eq!(sealed.objects.len(), if cross_minute { 2 } else { 1 });

    let mut hashes = Vec::new();
    let mut decoded_from = 0;
    for (number_of, object) in sealed.objects.iter().enumerate() {
        let manifest = object.manifest.as_ref().unwrap();
        assert!(manifest.complete && manifest.sound);
        assert_eq!(
            (manifest.codec, manifest.width, manifest.height),
            (codec, 320, 240)
        );
        let sealed_bytes = object.sealed();
        let file = open_object(&SECRET, &object.key, &sealed_bytes).unwrap();
        let output = dir.path().join(format!("object-{number_of}.mp4"));
        std::fs::write(&output, &file).unwrap();
        // The sealed object as it would be stored (test folder only).
        std::fs::write(
            dir.path().join(format!("object-{number_of}.nwseal")),
            &sealed_bytes,
        )
        .unwrap();

        let info = probe(&output, &["-count_packets", "-show_streams"]);
        let streams = info["streams"].as_array().unwrap();
        let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        assert_eq!(video["codec_name"], name);
        assert_eq!(video["codec_tag_string"], tag);
        assert_eq!(
            (number(&video["width"]), number(&video["height"])),
            (320, 240)
        );
        let frames = manifest.frames as usize;
        assert_eq!(number(&video["nb_read_packets"]), frames as i64);
        let sound = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        assert_eq!(sound["codec_name"], "aac");
        assert_eq!(
            number(&sound["nb_read_packets"]),
            sealed.sound[number_of].len() as i64
        );

        // Pictures at their presentation times, relative to the first.
        let pictures = &sealed.pictures[decoded_from..decoded_from + frames];
        let video_times = packet_times(&output, "v:0");
        assert_eq!(relative(&video_times), relative(pictures));
        decoded_from += frames;

        // Sound within one frame (1024 samples) of where it was captured,
        // relative to the object's first picture.
        let first_picture = video_times[0] as f64 / 90_000.0;
        let key_pts = pictures[0];
        let sound_times = packet_times(&output, "a:0");
        for (out, source_pts) in sound_times.iter().zip(&sealed.sound[number_of]) {
            let placed = *out as f64 / 48_000.0 - first_picture;
            let captured = (source_pts - key_pts) as f64 / 90_000.0;
            assert!(
                (placed - captured).abs() <= 1024.0 / 48_000.0,
                "sound captured at {captured:.4} s is at {placed:.4} s"
            );
        }

        hashes.extend(picture_hashes(&output));
        ffmpeg(&["-xerror", "-i", path(&output), "-f", "null", "-"]);
        gstreamer_reads(&output);
    }
    assert_eq!(decoded_from, sealed.pictures.len(), "every picture once");
    // Decoded, the objects hold the source's pictures.
    assert_eq!(hashes, picture_hashes(&source));
}

/// When the source's first picture arrives, µs. The source has a keyframe
/// every second; crossing a minute, the minute ends half way between the
/// second and third.
fn start_us(cross_minute: bool) -> i64 {
    if cross_minute {
        MINUTE0_US - 1_500_000
    } else {
        MINUTE0_US + 5_000_000
    }
}

/// The folder `export_sealed_minutes` writes into; unset, it does nothing.
const EXPORT_DIR: &str = "NW_SEALED_EXPORT_DIR";

/// Writes sealed objects for checks outside this crate (a browser opener,
/// for one) into the folder `NW_SEALED_EXPORT_DIR` names, with each object's
/// opened MP4 and a `manifest.json` (object keys, the test secret, codecs,
/// pictures, durations):
///
/// - `h264-<n>`: H.264 with B-frames and AAC crossing a minute boundary (two
///   objects), at the default chunk size;
/// - `h265-<n>`: H.265 with B-frames and AAC (one object), likewise;
/// - `<codec>-empty-last-<n>`: the same footage (less any packets in
///   `trimmed_source_packets`) under another epoch, at a chunk size that
///   makes at least one object's plaintext a whole number of chunks, so its
///   last chunk is empty (16 sealed bytes, the tag alone).
///   `last_chunk_empty` in the manifest says which.
///
/// The objects are exactly what `MinuteSealer` produced (header, then every
/// chunk in order). A codec whose encoder is missing is skipped, with a
/// message. Without the variable the test returns at once.
#[test]
fn export_sealed_minutes() {
    let Some(out) = std::env::var_os(EXPORT_DIR) else {
        return;
    };
    let out = std::path::PathBuf::from(out);
    std::fs::create_dir_all(&out).unwrap();

    let mut entries = Vec::new();
    for (codec, label, encoder, cross_minute) in [
        (Codec::H264, "h264", "libx264", true),
        (Codec::H265, "h265", "libx265", false),
    ] {
        if !tools_for(encoder) {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.ts");
        encode(encoder, &source);
        let packets = packets(&source);
        let first_pts = packets.iter().find(|p| p.video).unwrap().pts;
        let start_us = start_us(cross_minute);

        let settings = MinuteSettings::new(PREFIX, 0x0123_4567_89ab_cdef, codec);
        let sealed = seal_with(settings.clone(), &packets, first_pts, start_us);
        assert_eq!(sealed.objects.len(), if cross_minute { 2 } else { 1 });
        for (n, object) in sealed.objects.iter().enumerate() {
            entries.push(export_object(
                &out,
                &format!("{label}-{n}"),
                label,
                object,
                settings.chunk_bytes,
                0,
            ));
        }

        // Another epoch, so these objects have their own keys.
        let mut settings = settings;
        settings.epoch = 0x0123_4567_89ab_ce00;
        let Some((chunk_bytes, trimmed, sealed)) =
            seal_with_empty_last_chunk(&settings, &packets, first_pts, start_us)
        else {
            panic!("no chunk size gave a {label} object an empty last chunk");
        };
        for (n, object) in sealed.objects.iter().enumerate() {
            entries.push(export_object(
                &out,
                &format!("{label}-empty-last-{n}"),
                label,
                object,
                chunk_bytes,
                trimmed,
            ));
        }
    }

    let manifest = serde_json::json!({
        "format": "NWSEAL2",
        "secret_hex": hex(&SECRET),
        "seal_public_key_hex": hex(&MontgomeryPoint::mul_base_clamped(SECRET).to_bytes()),
        "objects": entries,
    });
    std::fs::write(
        out.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    eprintln!("sealed objects written to {}", out.display());
}

/// Writes `<name>.nwseal` (the sealed object) and `<name>.mp4` (opened)
/// after checking the chunks against the opener; the object's manifest entry.
fn export_object(
    out: &std::path::Path,
    name: &str,
    codec: &str,
    object: &Object,
    chunk_bytes: u32,
    trimmed_packets: usize,
) -> serde_json::Value {
    let manifest = object.manifest.as_ref().unwrap();
    assert!(manifest.complete && manifest.sound);
    assert_eq!(manifest.chunks as usize, object.chunks.len());
    let sealed_bytes = object.sealed();
    let opened = open_object(&SECRET, &object.key, &sealed_bytes).unwrap();

    // Every chunk but the last is full; the last holds the rest, possibly
    // nothing.
    let chunk = chunk_bytes as usize;
    let (last, full) = object.chunks.split_last().unwrap();
    assert!(full.iter().all(|sealed| sealed.len() == chunk + TAG_BYTES));
    assert!(last.len() >= TAG_BYTES && last.len() < chunk + TAG_BYTES);
    assert_eq!(opened.len(), full.len() * chunk + last.len() - TAG_BYTES);
    let last_chunk_empty = last.len() == TAG_BYTES;
    assert_eq!(last_chunk_empty, opened.len().is_multiple_of(chunk));

    let sealed_file = format!("{name}.nwseal");
    let opened_file = format!("{name}.mp4");
    std::fs::write(out.join(&sealed_file), &sealed_bytes).unwrap();
    let mp4 = out.join(&opened_file);
    std::fs::write(&mp4, &opened).unwrap();

    // What ffmpeg reads in the opened file; it must decode without errors.
    let info = probe(&mp4, &["-count_packets", "-show_streams", "-show_format"]);
    let streams = info["streams"].as_array().unwrap();
    let packets_of = |kind: &str| {
        streams
            .iter()
            .find(|s| s["codec_type"] == kind)
            .map_or(0, |s| number(&s["nb_read_packets"]))
    };
    let video_packets = packets_of("video");
    assert_eq!(video_packets, manifest.frames as i64);
    ffmpeg(&["-xerror", "-i", path(&mp4), "-f", "null", "-"]);

    serde_json::json!({
        "file": sealed_file,
        "opened_file": opened_file,
        "object_key": object.key,
        "secret_hex": hex(&SECRET),
        "codec": codec,
        "sound": "aac",
        "width": manifest.width,
        "height": manifest.height,
        "chunk_bytes": chunk_bytes,
        "chunks": object.chunks.len(),
        "sealed_bytes": sealed_bytes.len(),
        "plain_bytes": opened.len(),
        "last_chunk_sealed_bytes": last.len(),
        "last_chunk_empty": last_chunk_empty,
        "expected_pictures": manifest.frames,
        "expected_duration_us": manifest.end_us - manifest.start_us,
        "start_us": manifest.start_us,
        "end_us": manifest.end_us,
        "ffprobe": {
            "video_packets": video_packets,
            "audio_packets": packets_of("audio"),
            "duration_s": info["format"]["duration"],
        },
        // Source packets left off the end to reach an empty last chunk.
        "trimmed_source_packets": trimmed_packets,
        "sealer_manifest": serde_json::to_value(manifest).unwrap(),
    })
}

/// The footage sealed at a chunk size that leaves at least one object with
/// an empty last chunk, with that size and how many packets were left off
/// the end of the source to get there.
///
/// Below the smallest fragment no chunk is ever padded (each fragment fills
/// the chunk the previous one left open), so the plaintext lengths measured
/// at the smallest chunk size hold at each of their divisors in that range;
/// each candidate is still sealed and checked. Where a length has no usable
/// divisor, the source is shortened by a packet and measured again.
fn seal_with_empty_last_chunk(
    settings: &MinuteSettings,
    packets: &[Packet],
    first_pts: i64,
    start_us: i64,
) -> Option<(u32, usize, Sealed)> {
    let smallest = u32::try_from(MIN_BOX_BYTES).unwrap();
    let with_chunk = |chunk_bytes: u32| {
        let mut settings = settings.clone();
        settings.chunk_bytes = chunk_bytes;
        settings
    };
    for trimmed in 0..32 {
        let kept = &packets[..packets.len() - trimmed];
        let measured = seal_with(with_chunk(smallest), kept, first_pts, start_us);
        let lengths: Vec<usize> = measured.objects.iter().map(plain_len).collect();
        // Largest first.
        let sizes = (smallest..=4096)
            .rev()
            .filter(|size| lengths.iter().any(|len| len.is_multiple_of(*size as usize)));
        for chunk_bytes in sizes {
            let sealed = seal_with(with_chunk(chunk_bytes), kept, first_pts, start_us);
            let empty_last = sealed
                .objects
                .iter()
                .any(|object| object.chunks.last().is_some_and(|c| c.len() == TAG_BYTES));
            if empty_last {
                return Some((chunk_bytes, trimmed, sealed));
            }
        }
    }
    None
}

/// An object's plaintext length, from its sealed chunks.
fn plain_len(object: &Object) -> usize {
    object
        .chunks
        .iter()
        .map(|chunk| chunk.len() - TAG_BYTES)
        .sum()
}

#[derive(Default)]
struct Object {
    key: String,
    header: Vec<u8>,
    chunks: Vec<Vec<u8>>,
    manifest: Option<ObjectManifest>,
}

impl Object {
    fn sealed(&self) -> Vec<u8> {
        let mut out = self.header.clone();
        for chunk in &self.chunks {
            out.extend_from_slice(chunk);
        }
        out
    }
}

struct Sealed {
    objects: Vec<Object>,
    /// The PTS (90 kHz) of every picture that went into an object, in
    /// decoding order.
    pictures: Vec<i64>,
    /// Per object, the source PTS of each sound frame it took, in order.
    sound: Vec<Vec<i64>>,
}

/// A unit and when it arrives.
struct Arrival<'a> {
    at_us: i64,
    packet: &'a Packet,
}

fn seal(codec: Codec, packets: &[Packet], first_pts: i64, start_us: i64) -> Sealed {
    seal_with(
        MinuteSettings::new(PREFIX, 0x0123_4567_89ab_cdef, codec),
        packets,
        first_pts,
        start_us,
    )
}

fn seal_with(
    settings: MinuteSettings,
    packets: &[Packet],
    first_pts: i64,
    start_us: i64,
) -> Sealed {
    let adts = &packets.iter().find(|p| !p.video).unwrap().data;
    let sound = AudioConfig::from_audio_specific_config(&audio_specific_config(adts)).unwrap();
    let mut sealer = MinuteSealer::new(settings, customer_key(), Some(sound), random()).unwrap();

    // A picture is sent once it is captured and encoded: not before any
    // picture shown before it. Sound is sent as it is captured.
    let since_first = |pts: i64| (pts - first_pts) * 100 / 9;
    let mut arrivals: Vec<Arrival<'_>> = Vec::new();
    let mut newest_pts = i64::MIN;
    for packet in packets {
        let captured = if packet.video {
            newest_pts = newest_pts.max(packet.pts);
            newest_pts
        } else {
            packet.pts
        };
        arrivals.push(Arrival {
            at_us: start_us + since_first(captured) + LATENCY_US,
            packet,
        });
    }
    arrivals.sort_by_key(|arrival| arrival.at_us);

    let mut sealed = Sealed {
        objects: Vec::new(),
        pictures: Vec::new(),
        sound: Vec::new(),
    };
    for arrival in &arrivals {
        let packet = arrival.packet;
        let unit = if packet.video {
            MediaUnit {
                media: MediaKind::Video,
                flags: if packet.keyframe { flags::KEYFRAME } else { 0 },
                track: 0,
                seq: 0,
                time_us: arrival.at_us,
                pts_ns: Some(media::ns(packet.pts)),
                dts_ns: Some(media::ns(packet.dts)),
                data: packet.data.clone(),
            }
        } else {
            MediaUnit {
                media: MediaKind::Audio,
                flags: flags::KEYFRAME,
                track: 0,
                seq: 0,
                time_us: arrival.at_us,
                pts_ns: None,
                dts_ns: None,
                data: packet.data[adts_header_len(&packet.data)..].to_vec(),
            }
        };
        let dropped = sealer.dropped();
        sealer.push(&unit).unwrap();
        let open = sealer.open_object();
        if packet.video {
            assert_eq!(
                sealer.dropped().pictures,
                dropped.pictures,
                "every picture kept"
            );
            sealed.pictures.push(packet.pts);
        } else if let (Some(object), true) =
            (open, sealer.dropped().sound_frames == dropped.sound_frames)
        {
            let object = object as usize;
            if sealed.sound.len() <= object {
                sealed.sound.resize_with(object + 1, Vec::new);
            }
            sealed.sound[object].push(packet.pts);
        }
    }
    sealer.finish().unwrap();
    assert_eq!(sealer.dropped().pictures, 0);

    for part in sealer.take_parts() {
        match part {
            SealedPart::Start {
                object,
                object_key,
                header,
            } => {
                assert_eq!(object as usize, sealed.objects.len());
                sealed.objects.push(Object {
                    key: object_key,
                    header: header.to_vec(),
                    ..Object::default()
                });
            }
            SealedPart::Chunk {
                object,
                index,
                bytes,
                ..
            } => {
                let object = &mut sealed.objects[object as usize];
                assert_eq!(index as usize, object.chunks.len());
                object.chunks.push(bytes);
            }
            SealedPart::Manifest { object, manifest } => {
                sealed.objects[object as usize].manifest = Some(manifest);
            }
        }
    }
    sealed.sound.resize_with(sealed.objects.len(), Vec::new);
    sealed
}

fn customer_key() -> CustomerSealKey {
    let public = MontgomeryPoint::mul_base_clamped(SECRET).to_bytes();
    let ticket = Ticket {
        v: TICKET_VERSION,
        id: "t-1".into(),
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
            seal_key: Some(hex(&public)),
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

/// Deterministic test randomness.
fn random() -> RandomSource {
    let mut state: u64 = 0x0bad_5eed_1234_5678;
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
