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
        Self::one_keyframe_sized(frames, 320, 240)
    }

    /// The same pictures, `width` × `height`.
    pub fn one_keyframe_sized(frames: u32, width: u32, height: u32) -> Self {
        Self::encoded(&format!(
            "videotestsrc num-buffers={frames} pattern=ball ! video/x-raw,format=I420,width=320,height=240,framerate=25/1 \
             ! videoscale ! video/x-raw,width={width},height={height} \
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

    /// An MJPEG camera filled with [`ORANGE`], 320 × 180 (16:9) at 25
    /// pictures a second: a picture whose colours show when a path loses
    /// them (green, grey), which a white one would not.
    pub fn orange_mjpeg(frames: u32) -> Self {
        let [red, green, blue] = ORANGE;
        Self::encoded_with(
            &format!(
                "videotestsrc num-buffers={frames} pattern=solid-color \
                 foreground-color=0xff{red:02x}{green:02x}{blue:02x} ! \
                 video/x-raw,width=320,height=180,framerate=25/1 ! jpegenc"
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

/// The colour of [`CameraFile::orange_mjpeg`] (red, green, blue).
pub(crate) const ORANGE: [u8; 3] = [230, 120, 30];

/// The encoder and parser tests give a masked camera's connection
/// (`StreamHubs::with_mask_encoder`) where this computer has no hardware
/// encoder: `x264enc` or `vp8enc`, used only in tests. `None`: neither.
pub(crate) fn mask_test_encoder() -> Option<&'static str> {
    gstreamer::init().ok()?;
    if gstreamer::ElementFactory::find("x264enc").is_some() {
        Some(
            "x264enc speed-preset=ultrafast tune=zerolatency name=hub_mask_enc ! \
             h264parse config-interval=-1",
        )
    } else if gstreamer::ElementFactory::find("vp8enc").is_some() {
        Some("vp8enc deadline=1 name=hub_mask_enc")
    } else {
        None
    }
}

/// A decoded picture (any raw video format) as RGB: its colour at `(x, y)`
/// given as shares of its width and height.
pub(crate) struct Rgb {
    pub width: usize,
    pub height: usize,
    stride: usize,
    data: Vec<u8>,
}

impl Rgb {
    pub fn of(sample: &gstreamer::Sample) -> Self {
        let info = gstreamer_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
        let rgb = gstreamer_video::VideoInfo::builder(
            gstreamer_video::VideoFormat::Rgb,
            info.width(),
            info.height(),
        )
        .fps(info.fps())
        .build()
        .unwrap();
        let source = gstreamer_video::VideoFrame::from_buffer_readable(
            sample.buffer_owned().unwrap(),
            &info,
        )
        .unwrap();
        let mut target = gstreamer_video::VideoFrame::from_buffer_writable(
            gstreamer::Buffer::with_size(rgb.size()).unwrap(),
            &rgb,
        )
        .unwrap();
        gstreamer_video::VideoConverter::new(&info, &rgb, None)
            .unwrap()
            .frame(&source, &mut target);
        use gstreamer_video::prelude::VideoFrameExt;
        Self {
            width: info.width() as usize,
            height: info.height() as usize,
            stride: target.plane_stride()[0] as usize,
            data: target.plane_data(0).unwrap().to_vec(),
        }
    }

    pub fn at(&self, x: f64, y: f64) -> [u8; 3] {
        let x = ((x * self.width as f64) as usize).min(self.width - 1);
        let y = ((y * self.height as f64) as usize).min(self.height - 1);
        let at = y * self.stride + x * 3;
        [self.data[at], self.data[at + 1], self.data[at + 2]]
    }

    /// Check a picture of [`CameraFile::orange_mjpeg`] masked over its left
    /// half: black there, the camera's orange elsewhere (never green or grey).
    pub fn assert_orange_masked_on_the_left(&self, what: &str) {
        for (x, y) in [(0.05, 0.1), (0.25, 0.5), (0.45, 0.95)] {
            let colour = self.at(x, y);
            assert!(
                colour.iter().all(|&c| c <= 30),
                "{what}: masked at ({x}, {y}) is {colour:?}, not black"
            );
        }
        for (x, y) in [(0.6, 0.1), (0.75, 0.5), (0.95, 0.95)] {
            let colour = self.at(x, y);
            assert!(
                colour
                    .iter()
                    .zip(ORANGE)
                    .all(|(&got, wanted)| got.abs_diff(wanted) <= 30),
                "{what}: outside the mask at ({x}, {y}) is {colour:?}, not the camera's {ORANGE:?}"
            );
        }
    }
}

impl Drop for CameraFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
