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

use std::path::Path;
use std::process::Command;

use nw_backup_client::fmp4::{AudioConfig, Fmp4Writer, Mp4Error, VideoConfig, VideoSample};
use nw_backup_protocol::messages::Codec;
use serde_json::Value;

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
    if !runs("ffmpeg", "-version") || !runs("ffprobe", "-version") {
        eprintln!("skipped: ffmpeg and ffprobe are needed to make and read the test stream");
        return;
    }
    let encoders = run("ffmpeg", &["-hide_banner", "-encoders"]);
    if !String::from_utf8_lossy(&encoders).contains(&format!(" {encoder} ")) {
        eprintln!("skipped: this ffmpeg has no {encoder}");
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
    let read = probe(
        &output,
        &["-select_streams", "v:0", "-show_entries", "packet=pts"],
    );
    let times: Vec<i64> = read["packets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| number(&p["pts"]))
        .collect();
    assert_eq!(relative(&times), relative(&written.source_pts));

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

struct Packet {
    video: bool,
    pts: i64,
    dts: i64,
    keyframe: bool,
    data: Vec<u8>,
}

struct Written {
    file: Vec<u8>,
    pictures: usize,
    sound_frames: usize,
    /// The pictures' source PTS, in decoding order (90 kHz, as in MPEG-TS).
    source_pts: Vec<i64>,
}

/// Four seconds of a moving test picture and a tone.
fn encode(encoder: &str, source: &Path) {
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=25",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000",
        "-t",
        "4",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        encoder,
    ];
    if encoder == "libx264" {
        // veryfast: ultrafast turns B-frames off.
        args.extend([
            "-preset",
            "veryfast",
            "-bf",
            "2",
            "-g",
            "25",
            "-sc_threshold",
            "0",
        ]);
    } else {
        args.extend([
            "-preset",
            "ultrafast",
            "-x265-params",
            "bframes=2:keyint=25:min-keyint=25:scenecut=0:log-level=error",
        ]);
    }
    args.extend([
        "-c:a",
        "aac",
        "-b:a",
        "64k",
        "-ac",
        "2",
        "-f",
        "mpegts",
        "-y",
        path(source),
    ]);
    ffmpeg(&args);
}

/// Each packet of the stream (one access unit or ADTS frame) with its bytes.
fn packets(source: &Path) -> Vec<Packet> {
    let list = probe(source, &["-show_packets", "-show_data"]);
    let packets: Vec<Packet> = list["packets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let size = number(&p["size"]) as usize;
            Packet {
                video: p["codec_type"] == "video",
                pts: number(&p["pts"]),
                dts: number(&p["dts"]),
                keyframe: p["flags"].as_str().unwrap().starts_with('K'),
                data: hexdump(p["data"].as_str().unwrap(), size),
            }
        })
        .collect();
    let decode_order: Vec<i64> = packets.iter().filter(|p| p.video).map(|p| p.dts).collect();
    assert!(decode_order.windows(2).all(|w| w[0] < w[1]));
    // There are B-frames: some pictures are shown before ones decoded earlier.
    let shown: Vec<i64> = packets.iter().filter(|p| p.video).map(|p| p.pts).collect();
    assert!(
        shown.windows(2).any(|w| w[1] < w[0]),
        "no B-frames in the source"
    );
    packets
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
    let (mut writer, mut file) = Fmp4Writer::new(video, Some(sound));
    let mut written = Written {
        file: Vec::new(),
        pictures: 0,
        sound_frames: 0,
        source_pts: Vec::new(),
    };
    let (mut since_fragment, mut fragments) = (0, 0);
    for packet in packets {
        if packet.video {
            writer
                .push_video(&VideoSample {
                    access_unit: &packet.data,
                    dts_ns: ns(packet.dts),
                    pts_ns: ns(packet.pts),
                    keyframe: packet.keyframe,
                })
                .unwrap();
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
            let header = if packet.data[1] & 1 == 1 { 7 } else { 9 };
            match writer.push_audio(&packet.data[header..], ns(packet.pts)) {
                Ok(()) => written.sound_frames += 1,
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

/// The AudioSpecificConfig an ADTS header describes.
fn audio_specific_config(adts: &[u8]) -> [u8; 2] {
    assert_eq!((adts[0], adts[1] & 0xf0), (0xff, 0xf0), "ADTS sync word");
    let object_type = ((adts[2] >> 6) & 3) + 1;
    let rate_index = (adts[2] >> 2) & 0xf;
    let channels = ((adts[2] & 1) << 2) | (adts[3] >> 6);
    [
        (object_type << 3) | (rate_index >> 1),
        ((rate_index & 1) << 7) | (channels << 3),
    ]
}

/// MPEG-TS 90 kHz ticks as nanoseconds.
fn ns(ticks: i64) -> u64 {
    u64::try_from(ticks).unwrap() * 100_000 / 9
}

fn relative(times: &[i64]) -> Vec<i64> {
    times.iter().map(|t| t - times[0]).collect()
}

/// The decoded pictures' MD5s, in presentation order.
fn picture_hashes(file: &Path) -> Vec<String> {
    let text = ffmpeg(&[
        "-i",
        path(file),
        "-map",
        "0:v:0",
        "-fps_mode",
        "passthrough",
        "-f",
        "framemd5",
        "-",
    ]);
    String::from_utf8(text)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| line.rsplit(',').next().unwrap().trim().to_owned())
        .collect()
}

/// qtdemux reads the header, every fragment and the index at the end; then,
/// where this GStreamer has decoders, decodebin decodes both tracks.
fn gstreamer_reads(file: &Path) {
    if !runs("gst-launch-1.0", "--version") {
        eprintln!("skipped: GStreamer (gst-launch-1.0) is not installed");
        return;
    }
    let location = format!("location={}", file.display());
    let location = location.as_str();
    let demux = [
        "filesrc",
        location,
        "!",
        "qtdemux",
        "name=d",
        "d.video_0",
        "!",
        "queue",
        "!",
        "fakesink",
        "d.audio_0",
        "!",
        "queue",
        "!",
        "fakesink",
    ];
    let output = Command::new("gst-launch-1.0").args(demux).output().unwrap();
    assert!(
        output.status.success(),
        "qtdemux: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let decode = [
        "filesrc",
        location,
        "!",
        "decodebin",
        "name=d",
        "d.",
        "!",
        "queue",
        "!",
        "fakesink",
        "d.",
        "!",
        "queue",
        "!",
        "fakesink",
    ];
    let output = Command::new("gst-launch-1.0")
        .args(decode)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() && text.contains("missing a plug-in") {
        eprintln!("skipped: this GStreamer cannot decode the file's codecs: {text}");
        return;
    }
    assert!(output.status.success(), "decodebin: {text}");
}

/// The bytes of ffprobe's hex dump (`-show_data`): per line an offset, up to
/// 16 bytes in hex, then the same as text.
fn hexdump(dump: &str, size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size);
    for line in dump.lines().filter(|line| !line.trim().is_empty()) {
        let (_, rest) = line.split_once(": ").unwrap();
        let count = (size - out.len()).min(16);
        let digits: Vec<u8> = rest
            .bytes()
            .filter(|b| *b != b' ')
            .take(count * 2)
            .collect();
        for pair in digits.chunks(2) {
            out.push(u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap());
        }
    }
    assert_eq!(out.len(), size, "hex dump length");
    out
}

/// ffprobe writes some numbers as JSON strings.
fn number(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_str()?.parse().ok())
        .unwrap_or_else(|| panic!("not a number: {value}"))
}

fn json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

fn path(file: &Path) -> &str {
    file.to_str().unwrap()
}

/// ffprobe's JSON about `file`, asked with `options`.
fn probe(file: &Path, options: &[&str]) -> Value {
    let mut args = vec!["-v", "error", "-of", "json"];
    args.extend_from_slice(options);
    args.push(path(file));
    json(&run("ffprobe", &args))
}

/// ffmpeg, quiet unless something fails; its standard output.
fn ffmpeg(args: &[&str]) -> Vec<u8> {
    let mut all = vec!["-v", "error"];
    all.extend_from_slice(args);
    run("ffmpeg", &all)
}

fn runs(program: &str, arg: &str) -> bool {
    Command::new(program)
        .arg(arg)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Run a tool; its standard output. Fails the test when the tool fails.
fn run(program: &str, args: &[&str]) -> Vec<u8> {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("{program}: {error}"));
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}
