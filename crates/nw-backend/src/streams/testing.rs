//! Local compressed camera fixture; no sockets or application service.
use gstreamer::prelude::*;
use nw_core::camera::CameraConfig;

pub(crate) struct CameraFile {
    pub camera: CameraConfig,
    path: std::path::PathBuf,
}

impl CameraFile {
    pub fn new(frames: u32) -> Self {
        Self::sized(frames, 320, 240)
    }

    pub fn sized(frames: u32, width: u32, height: u32) -> Self {
        Self::encoded(&format!(
            "videotestsrc num-buffers={frames} pattern=ball ! video/x-raw,format=I420,width=320,height=240,framerate=25/1 ! videoscale ! video/x-raw,width={width},height={height} \
             ! x264enc speed-preset=ultrafast tune=zerolatency key-int-max=10"
        ), 30)
    }

    /// A camera that sends one keyframe and then never another: `frames`
    /// pictures at 25 a second.
    pub fn one_keyframe(frames: u32) -> Self {
        Self::encoded(&format!(
            "videotestsrc num-buffers={frames} pattern=ball ! video/x-raw,format=I420,width=320,height=240,framerate=25/1 \
             ! x264enc speed-preset=ultrafast tune=zerolatency key-int-max=100000 option-string=scenecut=0"
        ), 60)
    }

    /// A camera whose keyframes stop: `first` pictures with a keyframe every
    /// second, then `rest` pictures that start with one keyframe and never
    /// send another (25 pictures a second).
    pub fn keyframes_stop(first: u32, rest: u32) -> Self {
        let part = |frames: u32, key_int: u32| {
            format!(
                "videotestsrc num-buffers={frames} pattern=ball ! video/x-raw,format=I420,width=320,height=240,framerate=25/1 \
                 ! x264enc speed-preset=ultrafast tune=zerolatency key-int-max={key_int} option-string=scenecut=0"
            )
        };
        Self::encoded(
            &format!(
                "{} ! parts.sink_0 {} ! parts.sink_1 concat name=parts",
                part(first, 25),
                part(rest, 100_000)
            ),
            60,
        )
    }

    /// An H.265 camera (`None` where this computer has no `x265enc`; used
    /// only to make test pictures, never by the product).
    pub fn h265(frames: u32, width: u32, height: u32) -> Option<Self> {
        gstreamer::init().ok()?;
        gstreamer::ElementFactory::find("x265enc")?;
        Some(Self::encoded_with(
            &format!(
                "videotestsrc num-buffers={frames} pattern=ball ! video/x-raw,format=I420,width={width},height={height},framerate=25/1 \
                 ! x265enc key-int-max=25 tune=zerolatency"
            ),
            "h265parse",
            30,
        ))
    }

    /// A white MJPEG camera, 320 × 240 at 25 pictures a second (needs no
    /// H.264 encoder, nor a JPEG parser: Matroska takes `jpegenc`'s output).
    pub fn white_mjpeg(frames: u32) -> Self {
        Self::encoded_with(
            &format!(
                "videotestsrc num-buffers={frames} pattern=white ! \
                 video/x-raw,width=320,height=240,framerate=25/1 ! jpegenc"
            ),
            "identity",
            30,
        )
    }

    /// Native-resolution detail and motion make decoder CPU worth measuring.
    fn encoded(source: &str, timeout_sec: u64) -> Self {
        Self::encoded_with(source, "h264parse", timeout_sec)
    }

    fn encoded_with(source: &str, parser: &str, timeout_sec: u64) -> Self {
        gstreamer::init().unwrap();
        let path =
            std::env::temp_dir().join(format!("nw-stage4-{}.mkv", uuid::Uuid::new_v4().simple()));
        let make = crate::pipeline::builder::build(&format!(
            "{source} ! {parser} ! matroskamux ! filesink location=\"{}\"",
            path.display()
        ))
        .unwrap();
        make.set_state(gstreamer::State::Playing).unwrap();
        let message = make.bus().unwrap().timed_pop_filtered(
            gstreamer::ClockTime::from_seconds(timeout_sec),
            &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
        );
        make.set_state(gstreamer::State::Null).unwrap();
        assert_eq!(message.unwrap().type_(), gstreamer::MessageType::Eos);
        let camera = CameraConfig::new("Test camera", path.to_str().unwrap());
        Self { camera, path }
    }
}

impl Drop for CameraFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
