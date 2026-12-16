//! The fragmented MP4 writer against real demuxers and decoders. ffmpeg
//! encodes a short camera-like stream (320x240 at 25 pictures a second, two
//! B-frames, a keyframe every second, AAC sound) into MPEG-TS; its packets go
//! to the writer as the recorder hands them over (Annex-B pictures, raw AAC
//! frames, nanosecond times), cut into fragments and padded like sealed
//! chunks. ffmpeg and GStreamer must then read the file back: the same
//! pictures decoded as from the source, in the same order and at the same
//! presentation times, and every sound frame.
//!
//! Each check is skipped, with a message, where its tool or encoder is
//! missing.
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

use media::{
    adts_header_len, audio_specific_config, encode, ffmpeg, gstreamer_reads, ns, number,
    packet_times, packets, path, picture_hashes, probe, relative, tools_for, Packet,
};
use nw_backup_client::fmp4::{AudioConfig, Fmp4Writer, Mp4Error, VideoConfig, VideoSample};
use nw_backup_protocol::messages::Codec;

/// The sealing chunk size the padding lines fragments up with.
const CHUNK_BYTES: u64 = 16 * 1024;

#[test]
fn h264_with_b_frames_and_sound_reads_back() {
    check(Codec::H264);
}

#[test]
fn h265_with_b_frames_and_sound_reads_back() {
    check(Codec::H265);
}

fn check(codec: Codec) {
    let (encoder, name, tag) = match codec {
        Codec::H264 => ("libx264", "h264", "avc1"),
        _ => ("libx265", "hevc", "hvc1"),
    };
    if !tools_for(encoder) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.ts");
    let output = dir.path().join("minute.mp4");
    encode(encoder, &source);
    let packets = packets(&source);
    let written = write(codec, &packets);
    std::fs::write(&output, &written.file).unwrap();

    // The tracks as ffprobe sees them.
    let info = probe(&output, &["-count_packets", "-show_streams"]);
    let streams = info["streams"].as_array().unwrap();
    let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
    assert_eq!(video["codec_name"], name);
    assert_eq!(video["codec_tag_string"], tag);
    assert_eq!(
        (number(&video["width"]), number(&video["height"])),
        (320, 240)
    );
    assert_eq!(number(&video["nb_read_packets"]), written.pictures as i64);
    let sound = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
    assert_eq!(sound["codec_name"], "aac");
    assert_eq!(number(&sound["sample_rate"]), 48_000);
    assert_eq!(sound["channels"], 2);
    assert_eq!(
        number(&sound["nb_read_packets"]),
        written.sound_frames as i64
    );

    // Every picture keeps its presentation time (relative to the first): the
    // B-frames' composition offsets are right.
    let times = packet_times(&output, "v:0");
    assert_eq!(relative(&times), relative(&written.source_pts));
    // The first picture is shown at 0 (the edit list), and each sound frame
    // where the source has it against that picture, within a sound frame
    // (1024 samples): sound and pictures in sync.
    assert_eq!(times[0], 0, "the first picture's presentation time");
    let sound_times = packet_times(&output, "a:0");
    assert_eq!(sound_times.len(), written.sound_pts.len());
    let key_pts = written.source_pts[0];
    for (out, source_pts) in sound_times.iter().zip(&written.sound_pts) {
        let placed = *out as f64 / 48_000.0;
        let captured = (source_pts - key_pts) as f64 / 90_000.0;
        assert!(
            (placed - captured).abs() <= 1024.0 / 48_000.0,
            "sound at {captured:.4} s in the source is at {placed:.4} s"
        );
    }

    // Decoded, the pictures are the source's, and nothing fails to decode.
    let source_pictures = picture_hashes(&source);
    assert_eq!(source_pictures.len(), written.pictures);
    assert_eq!(picture_hashes(&output), source_pictures);
    ffmpeg(&["-xerror", "-i", path(&output), "-f", "null", "-"]);
    // Starting part way in, from the keyframe before.
    ffmpeg(&[
        "-ss",
        "2.5",
        "-i",
        path(&output),
        "-frames:v",
        "5",
        "-f",
        "null",
        "-",
    ]);

    gstreamer_reads(&output);
}

struct Written {
    file: Vec<u8>,
    pictures: usize,
    sound_frames: usize,
    /// The pictures' source PTS, in decoding order (90 kHz, as in MPEG-TS).
    source_pts: Vec<i64>,
    /// The written sound frames' source PTS, in order.
    sound_pts: Vec<i64>,
}

fn sample(packet: &Packet) -> VideoSample<'_> {
    VideoSample {
        access_unit: &packet.data,
        dts_ns: ns(packet.dts),
        pts_ns: ns(packet.pts),
        keyframe: packet.keyframe,
    }
}

/// Feed the packets to the writer: a fragment after each keyframe and every
/// 12 pictures, and every other fragment padded to a chunk boundary.
fn write(codec: Codec, packets: &[Packet]) -> Written {
    let first = packets.iter().find(|p| p.video).unwrap();
    assert!(first.keyframe);
    let video = VideoConfig::from_access_unit(codec, &first.data).unwrap();
    assert_eq!((video.width(), video.height()), (320, 240));
    let adts = &packets.iter().find(|p| !p.video).unwrap().data;
    let sound = AudioConfig::from_audio_specific_config(&audio_specific_config(adts)).unwrap();
    assert_eq!((sound.sample_rate(), sound.channels()), (48_000, 2));
    let (mut writer, mut file) = Fmp4Writer::new(video, Some(sound), &sample(first)).unwrap();
    let mut written = Written {
        file: Vec::new(),
        pictures: 0,
        sound_frames: 0,
        source_pts: Vec::new(),
        sound_pts: Vec::new(),
    };
    let (mut since_fragment, mut fragments) = (0, 0);
    for packet in packets {
        if packet.video {
            // The first picture started the file.
            if !std::ptr::eq(packet, first) {
                writer.push_video(&sample(packet)).unwrap();
            }
            written.pictures += 1;
            written.source_pts.push(packet.pts);
            since_fragment += 1;
            if packet.keyframe || since_fragment >= 12 {
                let fragment = writer.fragment();
                if !fragment.is_empty() {
                    fragments += 1;
                }
                file.extend(fragment);
                since_fragment = 0;
                if fragments % 2 == 1 {
                    file.extend(writer.pad_to_multiple(CHUNK_BYTES));
                    assert!((file.len() as u64).is_multiple_of(CHUNK_BYTES));
                }
            }
        } else {
            let header = adts_header_len(&packet.data);
            match writer.push_audio(&packet.data[header..], ns(packet.pts)) {
                Ok(()) => {
                    written.sound_frames += 1;
                    written.sound_pts.push(packet.pts);
                }
                // Sound from before the first picture is shown.
                Err(Mp4Error::BeforeStart) => {}
                Err(error) => panic!("sound at {}: {error}", packet.pts),
            }
        }
    }
    assert_eq!(writer.position(), file.len() as u64);
    file.extend(writer.finish());
    assert!(fragments >= 8, "{fragments} fragments");
    assert!(
        written.sound_frames > 150,
        "{} sound frames",
        written.sound_frames
    );
    written.file = file;
    written
}
