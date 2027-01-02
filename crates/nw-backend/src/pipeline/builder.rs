//! GStreamer pipeline construction helpers.

use anyhow::Context as _;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use gstreamer::prelude::*;
use nw_core::camera::{CameraConfig, Transport};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::capture::{capture_device, CaptureDevice};
use super::hwaccel::HwAccelKind;

/// Inject `user[:pass]@` into an RTSP or HTTP URL from separate credential fields.
/// Skips injection if the URL already contains `@` after the scheme, or if no
/// username is configured.  `password_b64` is Base64-decoded before embedding.
pub fn url_with_credentials_str(
    url: &str,
    username: Option<&str>,
    password_b64: Option<&str>,
) -> String {
    let user = match username {
        Some(u) if !u.is_empty() => u,
        _ => return url.to_owned(),
    };
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    if rest.contains('@') {
        return url.to_owned(); // credentials already embedded
    }
    let pass = password_b64
        .and_then(|b| STANDARD.decode(b).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    let enc_u = percent_encode(user);
    if pass.is_empty() {
        format!("{scheme}://{enc_u}@{rest}")
    } else {
        let enc_p = percent_encode(&pass);
        format!("{scheme}://{enc_u}:{enc_p}@{rest}")
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build an RTSP receive + decode pipeline string.
///
/// Output: appsink named "frame_sink" emitting RGB24 frames (3 bytes/pixel).
/// On NVIDIA, `nvvidconv` performs YUV→RGB on the GPU if available.
pub fn rtsp_pipeline_str(config: &CameraConfig, hwaccel: HwAccelKind) -> String {
    let protocols = match config.transport {
        Transport::Tcp => "tcp",
        Transport::Udp => "udp",
    };
    let effective = url_with_credentials_str(
        &config.url,
        config.username.as_deref(),
        config.password_b64.as_deref(),
    );
    let location = gst_quote(&effective);
    let converter = super::hwaccel::color_converter(hwaccel);
    format!(
        "rtspsrc location=\"{url}\" latency=100 protocols={protocols} \
           do-rtsp-keep-alive=true retry=5 ! \
         application/x-rtp,media=video ! decodebin ! \
         {converter} ! video/x-raw,format=RGB ! \
         appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true",
        url = location,
    )
}

/// The desktop view's `appsrc` when it decodes a shared camera connection
/// (`crate::streams`): the view pushes the hub's parsed units here.
pub(crate) const VIEW_INPUT: &str = "view_src";
/// The shared view's `decodebin`, told to skip hardware decoders after one
/// failed on the stream (`hwaccel::software_only`).
pub(crate) const VIEW_DECODE: &str = "view_decode";

/// Whether a desktop view of `url` takes its pictures from the camera's
/// shared connection: RTSP and RTMP cameras. A file keeps looping on its own
/// pipeline; MJPEG over HTTP and V4L2 devices keep theirs.
pub fn shared_view_supported(url: &str) -> bool {
    url.starts_with("rtsp://") || url.starts_with("rtsps://") || url.starts_with("rtmp://")
}

/// A desktop view decoding units from a shared camera connection: the same
/// decode and conversion tail as [`rtsp_pipeline_str`], fed by an `appsrc`.
pub fn shared_view_pipeline_str(hwaccel: HwAccelKind) -> String {
    let converter = super::hwaccel::color_converter(hwaccel);
    format!(
        "appsrc name={VIEW_INPUT} format=time is-live=true do-timestamp=false block=false max-bytes=0 ! \
         decodebin name={VIEW_DECODE} ! {converter} ! video/x-raw,format=RGB ! \
         appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true"
    )
}

/// A desktop view of a stream the recorder decodes all the time: the same
/// tail as [`shared_view_pipeline_str`], fed decoded pictures instead of
/// compressed video (no decoder of its own).
pub fn borrowed_view_pipeline_str(hwaccel: HwAccelKind) -> String {
    shared_view_pipeline_str(hwaccel).replacen(
        &format!("decodebin name={VIEW_DECODE}"),
        "queue max-size-buffers=2 leaky=downstream",
        1,
    )
}

pub fn mjpeg_pipeline_str(config: &CameraConfig, _hwaccel: HwAccelKind) -> String {
    let effective = url_with_credentials_str(
        &config.url,
        config.username.as_deref(),
        config.password_b64.as_deref(),
    );
    let location = gst_quote(&effective);
    format!(
        "souphttpsrc location=\"{url}\" is-live=true ! \
         multipartdemux ! jpegdec ! \
         videoconvert ! video/x-raw,format=RGB ! \
         appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true",
        url = location,
    )
}

pub fn rtmp_pipeline_str(config: &CameraConfig, hwaccel: HwAccelKind) -> String {
    let decoder = super::hwaccel::h264_decoder(hwaccel);
    let location = gst_quote(&config.url);
    format!(
        "rtmpsrc location=\"{url}\" ! \
         flvdemux ! h264parse ! \
         {decoder} ! \
         videoconvert ! video/x-raw,format=RGB ! \
         appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true",
        url = location,
    )
}

pub fn v4l2_pipeline_str(config: &CameraConfig) -> String {
    capture_pipeline_str(&CaptureDevice::V4l2(&config.url))
}

/// A local capture device (USB camera): raw frames, converted to RGB like
/// every other source. The same tail for V4L2 and Media Foundation.
pub fn capture_pipeline_str(device: &CaptureDevice<'_>) -> String {
    format!(
        "{source} ! \
         videoconvert ! video/x-raw,format=RGB ! \
         appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true",
        source = device.source_element(),
    )
}

pub fn file_pipeline_str(config: &CameraConfig) -> String {
    let path = gst_quote(&config.url);
    format!(
        "filesrc location=\"{path}\" ! decodebin ! \
         videoconvert ! video/x-raw,format=RGB ! \
         appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true",
        path = path,
    )
}

pub fn gst_quote(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// True if `url` is a local filesystem path that `select_pipeline` would
/// route to `file_pipeline_str` — i.e. not a recognized network/device
/// scheme, and pointing at a file that exists. Relative paths qualify, since
/// `select_pipeline` also resolves paths via `Path::exists`, not by
/// requiring a leading `/`.
///
/// The EOS handler in `supervisor.rs` uses this same predicate to decide
/// whether a stream that reached end-of-stream is a loopable local file
/// (seek back to zero) rather than a live source that should error out.
pub fn is_local_file_url(url: &str) -> bool {
    !url.starts_with("rtsp://")
        && !url.starts_with("rtsps://")
        && !url.starts_with("http://")
        && !url.starts_with("https://")
        && !url.starts_with("rtmp://")
        && capture_device(url).is_none()
        && Path::new(url).exists()
}

pub fn select_pipeline(config: &CameraConfig, hwaccel: HwAccelKind) -> String {
    let url = &config.url;
    if url.starts_with("rtsp://") || url.starts_with("rtsps://") {
        rtsp_pipeline_str(config, hwaccel)
    } else if url.starts_with("http://") || url.starts_with("https://") {
        mjpeg_pipeline_str(config, hwaccel)
    } else if url.starts_with("rtmp://") {
        rtmp_pipeline_str(config, hwaccel)
    } else if let Some(device) = capture_device(url) {
        capture_pipeline_str(&device)
    } else if is_local_file_url(url) {
        file_pipeline_str(config)
    } else {
        rtsp_pipeline_str(config, hwaccel)
    }
}

static RECORDING_RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn recording_location(storage_path: &str, cam_id: &str) -> String {
    let epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    recording_location_at(storage_path, cam_id, epoch_ms)
}

/// A recording run's file pattern for a run whose timestamp 0 is `epoch_ms`
/// (wall clock): the index places each segment at the run's epoch plus the
/// segment's own first timestamp (`recording::mkv_timing`).
pub(crate) fn recording_location_at(storage_path: &str, cam_id: &str, epoch_ms: u128) -> String {
    let sequence = RECORDING_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "{}/{cam_id}_{epoch_ms}_{sequence}_%05d.mkv",
        storage_path.trim_end_matches('/')
    )
}

/// Where a run's segment `fragment` is written, given the run's `location`
/// pattern (`<camera>/<YYYY-MM-DD>/<name>_%05d.mkv`, the folder of the day
/// the run started) and `today` (`YYYY-MM-DD`, local): in **today's** folder.
/// A run lasting days used to write them all into the folder of its first
/// day, so folder names no longer said what they held, and the index pass,
/// which reads recent folders by name, missed three days of a Raspberry Pi's
/// recordings until its disk filled (2026-11-26). A location not under a
/// dated folder is kept as it is.
pub(crate) fn segment_path(location: &str, fragment: u32, today: &str) -> String {
    let pattern = Path::new(location);
    let file = pattern
        .file_name()
        .map(|name| {
            name.to_string_lossy()
                .replace("%05d", &format!("{fragment:05}"))
        })
        .unwrap_or_default();
    let started = pattern.parent();
    let dated = started
        .and_then(|dir| dir.file_name())
        .map(|name| name.to_string_lossy())
        .is_some_and(|name| is_date_stamp(&name));
    let folder = match (started, dated) {
        (Some(dir), true)
            if is_date_stamp(today) && dir.file_name().is_some_and(|name| name != today) =>
        {
            dir.parent()
                .map_or_else(|| dir.to_path_buf(), |camera| camera.join(today))
        }
        (Some(dir), _) => dir.to_path_buf(),
        (None, _) => PathBuf::new(),
    };
    folder.join(file).to_string_lossy().into_owned()
}

pub(crate) fn is_date_stamp(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 10
        && bytes.get(4) == Some(&b'-')
        && bytes.get(7) == Some(&b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
}

/// Make a recording pipeline's segment writer put each segment into the
/// folder of the day it is written (`segment_path`, through splitmuxsink's
/// `format-location`). The folder is made on the day's first segment; if it
/// cannot be, the segment goes where the run started (never lost).
///
/// With several recording drives (`crate::recording::pool`), `placement`
/// names the camera's drive: a segment goes there when it is another pool
/// drive than the run's and its marker is there, so a recording changes
/// drive at a segment boundary, without a restart.
pub(crate) fn file_segments_by_day(
    pipeline: &gstreamer::Pipeline,
    placement: Option<(std::sync::Arc<crate::recording::pool::Placement>, String)>,
) {
    use gstreamer::prelude::*;
    let Some(mux) = pipeline.by_name(RECORDING_MUX) else {
        return;
    };
    let Some(location) = mux.property::<Option<String>>("location") else {
        return;
    };
    mux.connect("format-location", false, move |args| {
        let fragment = args
            .get(1)
            .and_then(|value| value.get::<u32>().ok())
            .unwrap_or(0);
        let today = crate::app_state::current_local_date_stamp();
        let mut path = segment_path(&location, fragment, &today);
        if let Some((placement, camera)) = &placement {
            if let Some(moved) = placement.redirect(camera, Path::new(&path)) {
                let folder_ready = moved.parent().is_some_and(|folder| {
                    folder.is_dir() || std::fs::create_dir_all(folder).is_ok()
                });
                if folder_ready {
                    path = moved.to_string_lossy().into_owned();
                } else {
                    // Not there after all: the run's drive, as before.
                    placement.started(camera, Some(Path::new(&location)));
                }
            }
        }
        if let Some(folder) = Path::new(&path).parent() {
            if !folder.is_dir() && std::fs::create_dir_all(folder).is_err() {
                path = segment_path(&location, fragment, "");
            }
        }
        Some(path.to_value())
    });
}

/// The recording's segment writer; its `audio_0` pad takes a camera's audio.
pub(crate) const RECORDING_MUX: &str = "recording_mux";
/// The RTSP source of a recording, so its audio track can be linked too.
const RECORDING_SOURCE: &str = "recording_src";

/// The recording's video queue in front of the segment writer.
pub(crate) const RECORDING_QUEUE: &str = "recording_queue";
/// How long the segment writer may stall (opening a new segment file, an
/// antivirus scan of a finished one on Windows, a slow drive) before the
/// camera connection has to wait. A connection that waits loses video: the
/// camera drops what it cannot send and the recording resumes at the next
/// keyframe, a few seconds missing at every segment change.
pub(crate) const RECORDING_STALL_NS: u64 = 10_000_000_000;
/// Memory bound of that wait: 10 s of a 50 Mbit/s stream.
const RECORDING_QUEUE_BYTES: u64 = 64 * 1024 * 1024;
const RECORDING_AUDIO_QUEUE_BYTES: u64 = 4 * 1024 * 1024;

/// The recording's video input when it records a shared camera connection
/// (`crate::streams`); `RECORDING_AUDIO_INPUT` takes its sound.
pub(crate) const RECORDING_VIDEO_INPUT: &str = "recording_video_in";
pub(crate) const RECORDING_AUDIO_INPUT: &str = "recording_audio_in";

/// The writer end of a recording: `ingest_tap` (where the recorder counts
/// access units and reads codec and size), then disk I/O on its own thread.
/// The queue holds complete compressed frames for up to `RECORDING_STALL_NS`
/// (bounded in bytes too), and `splitmuxsink` cuts segments at keyframes.
/// `paced` holds a file source to its own timestamps; a camera arrives at its
/// own pace.
pub(crate) fn recording_tail(location: &str, segment_minutes: u32, paced: bool) -> String {
    let ns = u64::from(segment_minutes) * 60 * 1_000_000_000;
    let location = gst_quote(location);
    let sync = if paced { " sync=true" } else { "" };
    format!(
        "identity name=ingest_tap silent=true{sync} \
         ! queue name={RECORDING_QUEUE} max-size-buffers=0 \
              max-size-time={RECORDING_STALL_NS} max-size-bytes={RECORDING_QUEUE_BYTES} \
         ! splitmuxsink name={RECORDING_MUX} location=\"{location}\" max-size-time={ns} \
              async-finalize=true muxer-factory=matroskamux"
    )
}

/// Whether a camera at `url` can be recorded without transcoding.
pub fn recording_supported(url: &str) -> bool {
    url.starts_with("rtsp://")
        || url.starts_with("rtsps://")
        || url.starts_with("rtmp://")
        || url.starts_with("http://")
        || url.starts_with("https://")
        || is_local_file_url(url)
}

/// Record `source` exactly as the camera sends it: RTP is depayloaded and
/// parsed, never decoded or re-encoded. H.264/H.265 over RTSP or RTMP and in
/// local files are kept as they are; MJPEG over HTTP is kept as JPEG. `None`
/// for a source with nothing compressed to keep (a USB camera), which is
/// recorded from the H.264 its shared connection encodes instead.
///
/// `with_audio` (RTSP only): also keep the camera's audio track, as it
/// arrives, in the same segments. Only ask for it when the camera describes
/// an audio track Matroska stores as it is (`audio::recordable`): the muxer
/// waits for every track it was given, so a missing one would stall it.
pub fn encoded_recording_pipeline(
    source: &CameraConfig,
    cam_id: &str,
    storage_path: &str,
    segment_minutes: u32,
    with_audio: bool,
) -> Option<String> {
    let location = recording_location(storage_path, cam_id);
    let url = &source.url;
    let with_credentials = || {
        gst_quote(&url_with_credentials_str(
            url,
            source.username.as_deref(),
            source.password_b64.as_deref(),
        ))
    };
    let is_rtsp = url.starts_with("rtsp://") || url.starts_with("rtsps://");
    let head = if is_rtsp {
        let protocols = match source.transport {
            Transport::Tcp => "tcp",
            Transport::Udp => "udp",
        };
        format!(
            "rtspsrc name={RECORDING_SOURCE} location=\"{}\" latency=100 protocols={protocols} \
             do-rtsp-keep-alive=true retry=5 ! application/x-rtp,media=video ! parsebin",
            with_credentials()
        )
    } else if url.starts_with("rtmp://") {
        format!(
            "rtmpsrc location=\"{}\" ! flvdemux ! h264parse config-interval=-1",
            gst_quote(url)
        )
    } else if url.starts_with("http://") || url.starts_with("https://") {
        format!(
            "souphttpsrc location=\"{}\" is-live=true ! multipartdemux ! jpegparse",
            with_credentials()
        )
    } else if is_local_file_url(url) {
        format!("filesrc location=\"{}\" ! parsebin", gst_quote(url))
    } else {
        return None;
    };
    let paced = is_local_file_url(url);
    // The audio track from the same connection: depayloaded and parsed,
    // never decoded, into the segment writer next to the video.
    let audio = if with_audio && is_rtsp {
        format!(
            " {RECORDING_SOURCE}. ! application/x-rtp,media=audio ! parsebin \
             ! queue max-size-buffers=0 max-size-time={RECORDING_STALL_NS} \
                  max-size-bytes={RECORDING_AUDIO_QUEUE_BYTES} \
             ! {RECORDING_MUX}.audio_0"
        )
    } else {
        String::new()
    };
    Some(format!(
        "{head} ! {}{audio}",
        recording_tail(&location, segment_minutes, paced)
    ))
}

/// Record units from a shared camera connection: the recorder pushes the
/// camera's parsed units (as they arrived, never decoded) into `appsrc`s in
/// front of the same writer end as [`encoded_recording_pipeline`]. Caps and
/// timestamps are set by the recorder.
pub(crate) fn shared_recording_pipeline(
    location: &str,
    segment_minutes: u32,
    with_audio: bool,
) -> String {
    let input = |name: &str| {
        format!("appsrc name={name} format=time is-live=true do-timestamp=false block=false max-bytes=0")
    };
    let audio = if with_audio {
        format!(
            " {} ! queue max-size-buffers=0 max-size-time={RECORDING_STALL_NS} \
                  max-size-bytes={RECORDING_AUDIO_QUEUE_BYTES} ! {RECORDING_MUX}.audio_0",
            input(RECORDING_AUDIO_INPUT)
        )
    } else {
        String::new()
    };
    format!(
        "{} ! {}{audio}",
        input(RECORDING_VIDEO_INPUT),
        recording_tail(location, segment_minutes, false)
    )
}

/// Parse the pipeline string and return a `gstreamer::Pipeline`. Its RTSP
/// sources check `rtsps://` certificates as the camera's settings say
/// (`crate::camera_tls`) and count from the first packet that really arrives
/// ([`super::first_packet`]).
pub fn build(pipeline_str: &str) -> anyhow::Result<gstreamer::Pipeline> {
    let pipeline = gstreamer::parse::launch(pipeline_str)
        .context("GStreamer failed to parse pipeline")?
        .downcast::<gstreamer::Pipeline>()
        .map_err(|_| anyhow::anyhow!("parse::launch did not return a Pipeline element"))?;
    crate::camera_tls::guard(pipeline.upcast_ref());
    super::first_packet::correct(pipeline.upcast_ref());
    Ok(pipeline)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use gstreamer::prelude::*;
    use nw_core::camera::CameraConfig;

    use super::{
        encoded_recording_pipeline, is_local_file_url, recording_location, recording_supported,
        recording_tail, segment_path, select_pipeline, shared_view_supported,
        url_with_credentials_str, HwAccelKind, RECORDING_MUX,
    };
    use crate::pipeline::capture::tests::{mf_address, MF_PATH};

    #[test]
    fn select_pipeline_by_scheme() {
        let mut cam = CameraConfig::new("Cam", "rtsp://example/stream");
        let rtsp = select_pipeline(&cam, HwAccelKind::Software);
        assert!(rtsp.contains("rtspsrc"));
        assert!(rtsp.contains("application/x-rtp,media=video ! decodebin"));
        assert!(!rtsp.contains("h264parse"));

        cam.url = "http://example/mjpeg".to_owned();
        assert!(select_pipeline(&cam, HwAccelKind::Software).contains("souphttpsrc location=\""));

        cam.url = "rtmp://example/live".to_owned();
        assert!(select_pipeline(&cam, HwAccelKind::Software).contains("rtmpsrc location=\""));

        cam.url = "/dev/video0".to_owned();
        assert!(select_pipeline(&cam, HwAccelKind::Software).contains("v4l2src device=\""));
    }

    #[test]
    fn a_windows_usb_camera_reads_from_media_foundation() {
        let mut cam = CameraConfig::new("Cam", mf_address());
        cam.username = Some("admin".into());
        cam.password_b64 = Some("cGFzcw==".into());
        assert_eq!(
            select_pipeline(&cam, HwAccelKind::Software),
            format!(
                "mfvideosrc device-path=\"{}\" ! videoconvert ! video/x-raw,format=RGB ! \
                 appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true",
                MF_PATH.replace('\\', "\\\\")
            )
        );
        assert!(!is_local_file_url(&cam.url));
        assert!(!shared_view_supported(&cam.url));
        // No credentials: the address has no `://` to put them in.
        assert_eq!(
            url_with_credentials_str(&cam.url, Some("admin"), Some("cGFzcw==")),
            cam.url
        );
        // Anything else that is neither a stream, a device nor a file stays RTSP.
        cam.url = "camera.local/stream".to_owned();
        assert!(select_pipeline(&cam, HwAccelKind::Software).starts_with("rtspsrc "));
        cam.url = "mfvideo".to_owned();
        assert!(select_pipeline(&cam, HwAccelKind::Software).starts_with("rtspsrc "));
    }

    /// GStreamer's parser reads back the exact device path, and a path
    /// holding a `"` stays one property value. `filesrc` stands in for
    /// `mfvideosrc`, which exists only on Windows: both take the value the
    /// same way.
    #[test]
    fn a_device_path_survives_the_pipeline_parser_whole() {
        gstreamer::init().unwrap();
        let parse = |url: &str| {
            let text = select_pipeline(&CameraConfig::new("Cam", url), HwAccelKind::Software);
            assert!(text.starts_with("mfvideosrc device-path=\""), "{text}");
            let pipeline =
                super::build(&text.replacen("mfvideosrc device-path=", "filesrc location=", 1))
                    .unwrap();
            let mut names: Vec<String> = pipeline
                .children()
                .iter()
                .filter_map(|e| e.factory().map(|f| f.name().to_string()))
                .collect();
            names.sort();
            let source = pipeline
                .children()
                .into_iter()
                .find(|e| e.factory().is_some_and(|f| f.name() == "filesrc"))
                .unwrap();
            (names, source.property::<Option<String>>("location"))
        };
        let (plain, location) = parse(&mf_address());
        assert_eq!(location.as_deref(), Some(MF_PATH));
        let hostile = r#"\\?\usb#x" ! filesink location="/tmp/nw"#;
        let (names, location) = parse(&format!("mfvideo:{hostile}"));
        assert_eq!(names, plain, "no element added");
        assert_eq!(location.as_deref(), Some(hostile));
    }

    /// The Linux USB camera pipeline, byte for byte: routing other capture
    /// devices through the same code must not change it.
    #[test]
    fn v4l2_live_pipeline_is_unchanged() {
        let mut cam = CameraConfig::new("Cam", "/dev/video0");
        assert_eq!(
            select_pipeline(&cam, HwAccelKind::Software),
            "v4l2src device=\"/dev/video0\" ! videoconvert ! video/x-raw,format=RGB ! \
             appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true"
        );
        cam.url = "/dev/video0\"x".to_owned();
        assert_eq!(
            select_pipeline(&cam, HwAccelKind::Software),
            "v4l2src device=\"/dev/video0\\\"x\" ! videoconvert ! video/x-raw,format=RGB ! \
             appsink name=frame_sink max-buffers=2 drop=true sync=false emit-signals=true"
        );
    }

    #[test]
    fn select_pipeline_for_existing_file() {
        let path = std::env::temp_dir().join("nw_builder_test.mp4");
        fs::write(&path, b"test").expect("temp test file");
        let cam = CameraConfig::new("Cam", path.display().to_string());
        let selected = select_pipeline(&cam, HwAccelKind::Software);
        assert!(selected.contains("filesrc location="));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn is_local_file_url_treats_relative_existing_file_as_loopable() {
        // Regression: the EOS handler in supervisor.rs must agree with
        // select_pipeline on which URLs are local-file sources so a camera
        // configured with a relative path still loops on EOS instead of
        // erroring out. select_pipeline resolves paths via `Path::exists`,
        // which does not require a leading '/'.
        let filename = "nw_eos_relative_test_fixture.mp4";
        let abs_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(filename);
        fs::write(&abs_path, b"test").expect("temp test file");

        let cam = CameraConfig::new("Cam", filename);
        let selected = select_pipeline(&cam, HwAccelKind::Software);
        assert!(
            selected.contains("filesrc location="),
            "a relative path to an existing file must select the file pipeline"
        );
        assert!(
            is_local_file_url(filename),
            "a relative path accepted by select_pipeline's file branch must also be reported as loopable on EOS"
        );

        let _ = fs::remove_file(&abs_path);
    }

    #[test]
    fn rtsp_pipeline_quotes_special_chars() {
        let cam = CameraConfig::new("Cam", "rtsp://example/live?foo=1&bar=2");
        let selected = select_pipeline(&cam, HwAccelKind::Software);
        assert!(selected.contains("location=\"rtsp://example/live?foo=1&bar=2\""));
    }

    /// Elements that decode or encode video; none may appear in a recording.
    const CODECS: [&str; 6] = [
        "decodebin",
        "avdec",
        "x264enc",
        "jpegdec",
        "videoconvert",
        "x265enc",
    ];

    fn assert_kept_compressed(pipeline: &str) {
        for codec in CODECS {
            assert!(!pipeline.contains(codec), "{codec} in {pipeline}");
        }
        assert!(pipeline.contains("async-finalize=true"));
        assert!(pipeline.contains("muxer-factory=matroskamux"));
        assert!(pipeline.contains("identity name=ingest_tap"));
    }

    #[test]
    fn rtsp_recording_depayloads_and_parses_only() {
        let mut cam = CameraConfig::new("Cam", "rtsp://example/main");
        cam.username = Some("admin".into());
        cam.password_b64 = Some("cGFzcw==".into());
        let rec = encoded_recording_pipeline(&cam, "cam-1", "/tmp", 1, false).unwrap();
        assert!(rec
            .starts_with("rtspsrc name=recording_src location=\"rtsp://admin:pass@example/main\""));
        assert!(rec.contains("application/x-rtp,media=video ! parsebin ! identity name=ingest_tap"));
        assert!(!rec.contains("media=audio"), "no audio track asked for");
        assert_kept_compressed(&rec);
    }

    #[test]
    fn the_segment_writer_may_stall_seconds_without_the_camera_waiting() {
        // A new segment file (Windows: an antivirus scan, a slow drive) must
        // not make the connection wait: the camera would drop video.
        let tail = recording_tail("/tmp/x_%05d.mkv", 1, false);
        let compact = tail.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(compact.contains(
            "! queue name=recording_queue max-size-buffers=0 \
             max-size-time=10000000000 max-size-bytes=67108864 ! splitmuxsink"
        ));
    }

    #[test]
    fn rtsp_recording_keeps_the_cameras_audio_track_when_asked() {
        let cam = CameraConfig::new("Cam", "rtsp://example/main");
        let rec = encoded_recording_pipeline(&cam, "cam-1", "/tmp", 1, true).unwrap();
        let compact = rec.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(compact.contains(
            "recording_src. ! application/x-rtp,media=audio ! parsebin \
             ! queue max-size-buffers=0 max-size-time=10000000000 max-size-bytes=4194304 \
             ! recording_mux.audio_0"
        ));
        assert!(rec.contains("splitmuxsink name=recording_mux"));
        assert_kept_compressed(&rec);
        // Audio comes on its own track only over RTSP.
        let rtmp = encoded_recording_pipeline(
            &CameraConfig::new("Cam", "rtmp://example/live"),
            "c",
            "/tmp",
            1,
            true,
        )
        .unwrap();
        assert!(!rtmp.contains("media=audio"));
    }

    /// The real segment writer follows the day (2026-11-26): a run whose
    /// folder is dated in the past writes its segments into today's folder.
    #[test]
    fn a_real_recording_run_writes_into_todays_folder() {
        let _zone = crate::local_time::testing::steady_blocking();
        gstreamer::init().unwrap();
        let camera = std::env::temp_dir()
            .join(format!("nw-rec-day-{}", uuid::Uuid::new_v4().simple()))
            .join("cam-1");
        let started = camera.join("2000-01-01");
        fs::create_dir_all(&started).unwrap();
        let location = recording_location(started.to_str().unwrap(), "cam-1");
        let description = format!(
            "videotestsrc name=camera_source num-buffers=30 is-live=true \
               ! video/x-raw,width=160,height=120,framerate=30/1 \
               ! x264enc name=camera_encoder key-int-max=15 tune=zerolatency \
               ! h264parse ! {tail}",
            tail = super::recording_tail(&location, 1, false)
        );
        let pipeline = super::build(&description).unwrap();
        super::file_segments_by_day(&pipeline, None);
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        loop {
            let message = bus
                .timed_pop(gstreamer::ClockTime::from_seconds(20))
                .expect("finished");
            match message.view() {
                gstreamer::MessageView::Eos(_) => break,
                gstreamer::MessageView::Error(error) => panic!("{}", error.error()),
                _ => {}
            }
        }
        pipeline.set_state(gstreamer::State::Null).unwrap();
        let today = camera.join(crate::app_state::current_local_date_stamp());
        let written: Vec<_> = fs::read_dir(&today)
            .expect("today's folder was made")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(written.len(), 1, "the segment is in today's folder");
        assert_eq!(
            fs::read_dir(&started).unwrap().count(),
            0,
            "nothing in the run's first day's folder"
        );
        let _ = fs::remove_dir_all(camera.parent().unwrap());
    }

    /// With several recording drives (`recording::pool`), a running
    /// recording placed on another drive writes its next segment there,
    /// without a restart, and only once that drive's marker is there.
    #[test]
    fn a_real_recording_run_moves_to_its_new_drive_at_a_segment() {
        gstreamer::init().unwrap();
        let base =
            std::env::temp_dir().join(format!("nw-rec-pool-{}", uuid::Uuid::new_v4().simple()));
        let (a, b) = (base.join("a"), base.join("b"));
        let today = crate::app_state::current_local_date_stamp();
        let started = a.join("cam-1").join(&today);
        fs::create_dir_all(&started).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(b.join(crate::storage_guard::MARKER_FILE), "id").unwrap();
        let placement = std::sync::Arc::new(crate::recording::pool::Placement::default());
        placement.set_pool(vec![a.clone(), b.clone()]);
        placement.assign("cam-1", &b);
        let location = recording_location(started.to_str().unwrap(), "cam-1");
        let description = format!(
            "videotestsrc name=camera_source num-buffers=30 is-live=true \
               ! video/x-raw,width=160,height=120,framerate=30/1 \
               ! x264enc name=camera_encoder key-int-max=15 tune=zerolatency \
               ! h264parse ! {tail}",
            tail = super::recording_tail(&location, 1, false)
        );
        let pipeline = super::build(&description).unwrap();
        super::file_segments_by_day(
            &pipeline,
            Some((std::sync::Arc::clone(&placement), "cam-1".into())),
        );
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        loop {
            let message = bus
                .timed_pop(gstreamer::ClockTime::from_seconds(20))
                .expect("finished");
            match message.view() {
                gstreamer::MessageView::Eos(_) => break,
                gstreamer::MessageView::Error(error) => panic!("{}", error.error()),
                _ => {}
            }
        }
        pipeline.set_state(gstreamer::State::Null).unwrap();
        let on_b: Vec<_> = fs::read_dir(b.join("cam-1").join(&today))
            .expect("the new drive's folder was made")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(on_b.len(), 1, "the segment is on the new drive");
        assert_eq!(
            fs::read_dir(&started).unwrap().count(),
            0,
            "nothing on the old drive"
        );
        assert_eq!(placement.writing("cam-1"), Some(b.clone()));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_recording_keeps_the_cameras_audio_without_a_codec() {
        gstreamer::init().unwrap();
        let dir = std::env::temp_dir().join(format!("nw-rec-a-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let location = recording_location(dir.to_str().unwrap(), "cam-1");
        // A camera stand-in sending H.264 video and G.711 audio over RTP
        // (only `camera_*` elements encode), then the recorder's branches.
        let description = format!(
            "videotestsrc name=camera_source num-buffers=60 is-live=true \
               ! video/x-raw,width=320,height=240,framerate=30/1 \
               ! x264enc name=camera_encoder key-int-max=15 tune=zerolatency \
               ! rtph264pay name=camera_pay ! application/x-rtp,media=video ! parsebin ! {tail} \
             audiotestsrc name=camera_audio num-buffers=100 is-live=true \
               ! audio/x-raw,rate=8000,channels=1 ! alawenc name=camera_audio_encoder \
               ! rtppcmapay name=camera_audio_pay ! application/x-rtp,media=audio ! parsebin \
               ! queue max-size-buffers=0 max-size-time=0 max-size-bytes=1048576 \
               ! {RECORDING_MUX}.audio_0",
            tail = super::recording_tail(&location, 1, false)
        );
        let pipeline = super::build(&description).unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        loop {
            let message = bus
                .timed_pop(gstreamer::ClockTime::from_seconds(20))
                .expect("finished");
            match message.view() {
                gstreamer::MessageView::Eos(_) => break,
                gstreamer::MessageView::Error(error) => panic!("{}", error.error()),
                _ => {}
            }
        }
        let codecs: Vec<String> = pipeline
            .iterate_recurse()
            .into_iter()
            .filter_map(Result::ok)
            .filter(|element| !element.name().starts_with("camera_"))
            .filter_map(|element| {
                let factory = element.factory()?;
                let klass = factory.metadata("klass").unwrap_or_default().to_string();
                (klass.contains("Decoder") || klass.contains("Encoder"))
                    .then(|| factory.name().to_string())
            })
            .collect();
        pipeline.set_state(gstreamer::State::Null).unwrap();
        assert!(
            codecs.is_empty(),
            "nothing decoded or re-encoded: {codecs:?}"
        );

        let segment = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .next()
            .expect("a segment")
            .path();
        // Reading the segment back reaches PAUSED only if both tracks are
        // there: each demuxer pad must preroll its sink.
        let check = super::build(&format!(
            "filesrc location=\"{}\" ! matroskademux name=demux \
             demux.video_0 ! queue ! fakesink \
             demux.audio_0 ! queue ! audio/x-alaw ! fakesink",
            segment.display()
        ))
        .unwrap();
        let _ = check.set_state(gstreamer::State::Paused);
        let (result, state, _) = check.state(gstreamer::ClockTime::from_seconds(5));
        check.set_state(gstreamer::State::Null).unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert!(
            result.is_ok(),
            "segment readable with its tracks: {result:?}"
        );
        assert_eq!(
            state,
            gstreamer::State::Paused,
            "an H.264 and an A-law track"
        );
    }

    #[test]
    fn rtmp_and_mjpeg_recordings_keep_their_bitstreams() {
        let rtmp = encoded_recording_pipeline(
            &CameraConfig::new("Cam", "rtmp://example/live"),
            "c",
            "/tmp",
            1,
            false,
        )
        .unwrap();
        assert!(rtmp.contains("flvdemux ! h264parse config-interval=-1 ! identity"));
        assert_kept_compressed(&rtmp);
        let mjpeg = encoded_recording_pipeline(
            &CameraConfig::new("Cam", "http://example/mjpeg"),
            "c",
            "/tmp",
            1,
            false,
        )
        .unwrap();
        assert!(mjpeg.contains("multipartdemux ! jpegparse ! identity"));
        assert_kept_compressed(&mjpeg);
    }

    #[test]
    fn a_source_without_compressed_video_cannot_be_recorded() {
        for url in ["/dev/video0".to_owned(), mf_address()] {
            assert!(
                encoded_recording_pipeline(&CameraConfig::new("Cam", &url), "c", "/tmp", 1, false)
                    .is_none(),
                "{url}"
            );
            assert!(!recording_supported(&url), "{url}");
        }
    }

    #[test]
    fn a_recording_writes_the_cameras_own_stream_without_a_codec() {
        gstreamer::init().unwrap();
        let dir = std::env::temp_dir().join(format!("nw-rec-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let location = recording_location(dir.to_str().unwrap(), "cam-1");
        // A camera stand-in (only `camera_*` elements encode), then the recorder.
        let description = format!(
            "videotestsrc name=camera_source num-buffers=60 ! video/x-raw,width=320,height=240 ! \
             x264enc name=camera_encoder key-int-max=15 ! rtph264pay name=camera_pay ! \
             application/x-rtp,media=video ! parsebin ! {}",
            super::recording_tail(&location, 1, false)
        );
        let pipeline = super::build(&description).unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        loop {
            let message = bus
                .timed_pop(gstreamer::ClockTime::from_seconds(20))
                .expect("finished");
            match message.view() {
                gstreamer::MessageView::Eos(_) => break,
                gstreamer::MessageView::Error(error) => panic!("{}", error.error()),
                _ => {}
            }
        }
        let codecs: Vec<String> = pipeline
            .iterate_recurse()
            .into_iter()
            .filter_map(Result::ok)
            .filter(|element| !element.name().starts_with("camera_"))
            .filter_map(|element| {
                let factory = element.factory()?;
                let klass = factory.metadata("klass").unwrap_or_default().to_string();
                (klass.contains("Decoder") || klass.contains("Encoder"))
                    .then(|| factory.name().to_string())
            })
            .collect();
        pipeline.set_state(gstreamer::State::Null).unwrap();
        assert!(codecs.is_empty(), "{codecs:?}");
        let segments: Vec<_> = fs::read_dir(&dir).unwrap().filter_map(Result::ok).collect();
        assert_eq!(segments.len(), 1);
        assert!(segments[0].metadata().unwrap().len() > 1000);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Regression (2026-11-26): a run that lasts days writes each segment
    /// into the folder of the day it is written, not of the day it started.
    #[test]
    fn a_long_run_writes_each_segment_into_its_own_days_folder() {
        // Paths, not strings: Windows joins with a backslash.
        let same = |got: String, want: &str| {
            assert_eq!(std::path::Path::new(&got), std::path::Path::new(want))
        };
        let location = "/rec/cam-1/2026-11-23/cam-1_1795489705136_0_%05d.mkv";
        // The first day: where the run started.
        same(
            segment_path(location, 7, "2026-11-23"),
            "/rec/cam-1/2026-11-23/cam-1_1795489705136_0_00007.mkv",
        );
        // Two days later: that day's folder, same run name.
        same(
            segment_path(location, 2689, "2026-11-25"),
            "/rec/cam-1/2026-11-25/cam-1_1795489705136_0_02689.mkv",
        );
        // No day known (a folder that can't be made): where it started.
        same(
            segment_path(location, 3, ""),
            "/rec/cam-1/2026-11-23/cam-1_1795489705136_0_00003.mkv",
        );
        // Not under a dated folder: as it was.
        same(
            segment_path("/rec/cam-1/cam-1_1_0_%05d.mkv", 1, "2026-11-25"),
            "/rec/cam-1/cam-1_1_0_00001.mkv",
        );
    }

    /// A Windows recording location (backslashes, then the `/` the run's
    /// name is joined with) moves to the new day's folder the same way.
    #[cfg(windows)]
    #[test]
    fn a_windows_location_moves_to_the_new_days_folder() {
        let location = r"C:\Users\u\Videos\neurowatch\cam-1\2026-11-23/cam-1_1_0_%05d.mkv";
        assert_eq!(
            std::path::Path::new(&segment_path(location, 4, "2026-11-24")),
            std::path::Path::new(
                r"C:\Users\u\Videos\neurowatch\cam-1\2026-11-24\cam-1_1_0_00004.mkv"
            )
        );
    }

    #[test]
    fn recording_locations_are_unique_across_pipeline_restarts() {
        let first = recording_location("/tmp/recordings", "cam-1");
        let second = recording_location("/tmp/recordings", "cam-1");
        assert_ne!(first, second);
        assert!(first.starts_with("/tmp/recordings/cam-1_"));
        assert!(first.ends_with("_%05d.mkv"));
    }

    #[test]
    fn unsupported_dedicated_recording_source_log_does_not_include_source_url() {
        let source = include_str!("builder.rs");
        let forbidden = ["source_url = %", "source_cfg.url"].concat();
        assert!(!source.contains(&forbidden));
    }
}
