//! A camera-like test stream made by ffmpeg, and ffmpeg, ffprobe and
//! GStreamer checks on MP4 files: shared by the fragmented MP4 and sealed
//! minute tests. Each test file uses part of it.
#![allow(dead_code)]

use std::path::Path;
use std::process::Command;

use serde_json::Value;

pub struct Packet {
    pub video: bool,
    /// MPEG-TS 90 kHz ticks.
    pub pts: i64,
    pub dts: i64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Whether ffmpeg, ffprobe and `encoder` are here; says why not.
pub fn tools_for(encoder: &str) -> bool {
    if !runs("ffmpeg", "-version") || !runs("ffprobe", "-version") {
        eprintln!("skipped: ffmpeg and ffprobe are needed to make and read the test stream");
        return false;
    }
    let encoders = run("ffmpeg", &["-hide_banner", "-encoders"]);
    if !String::from_utf8_lossy(&encoders).contains(&format!(" {encoder} ")) {
        eprintln!("skipped: this ffmpeg has no {encoder}");
        return false;
    }
    true
}

/// Four seconds of a moving test picture (320x240 at 25 pictures a second,
/// two B-frames, a keyframe every second) and a tone (AAC, 48 kHz stereo),
/// as MPEG-TS.
pub fn encode(encoder: &str, source: &Path) {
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
pub fn packets(source: &Path) -> Vec<Packet> {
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

/// The length of an ADTS frame's header (with or without its CRC).
pub fn adts_header_len(adts: &[u8]) -> usize {
    if adts[1] & 1 == 1 {
        7
    } else {
        9
    }
}

/// The AudioSpecificConfig an ADTS header describes.
pub fn audio_specific_config(adts: &[u8]) -> [u8; 2] {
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
pub fn ns(ticks: i64) -> u64 {
    u64::try_from(ticks).unwrap() * 100_000 / 9
}

pub fn relative(times: &[i64]) -> Vec<i64> {
    times.iter().map(|t| t - times[0]).collect()
}

/// The decoded pictures' MD5s, in presentation order.
pub fn picture_hashes(file: &Path) -> Vec<String> {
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

/// The packets' times of one stream of `file` (`v:0` or `a:0`), in its
/// time base, in file order.
pub fn packet_times(file: &Path, stream: &str) -> Vec<i64> {
    let read = probe(
        file,
        &["-select_streams", stream, "-show_entries", "packet=pts"],
    );
    read["packets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| number(&p["pts"]))
        .collect()
}

/// qtdemux reads the header, every fragment and the index at the end; then,
/// where this GStreamer has decoders, decodebin decodes both tracks.
pub fn gstreamer_reads(file: &Path) {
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
pub fn hexdump(dump: &str, size: usize) -> Vec<u8> {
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
pub fn number(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_str()?.parse().ok())
        .unwrap_or_else(|| panic!("not a number: {value}"))
}

pub fn json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

pub fn path(file: &Path) -> &str {
    file.to_str().unwrap()
}

/// ffprobe's JSON about `file`, asked with `options`.
pub fn probe(file: &Path, options: &[&str]) -> Value {
    let mut args = vec!["-v", "error", "-of", "json"];
    args.extend_from_slice(options);
    args.push(path(file));
    json(&run("ffprobe", &args))
}

/// ffmpeg, quiet unless something fails; its standard output.
pub fn ffmpeg(args: &[&str]) -> Vec<u8> {
    let mut all = vec!["-v", "error"];
    all.extend_from_slice(args);
    run("ffmpeg", &all)
}

pub fn runs(program: &str, arg: &str) -> bool {
    Command::new(program)
        .arg(arg)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Run a tool; its standard output. Fails the test when the tool fails.
pub fn run(program: &str, args: &[&str]) -> Vec<u8> {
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
