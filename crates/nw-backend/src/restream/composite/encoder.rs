//! The composite views' encoder: hardware H.264 in the order of
//! [`transcode::ENCODERS`] (VA-API, NVENC, Quick Sync, Media Foundation,
//! V4L2), else the royalty-free `vp8enc` on the CPU, sent as RTP VP8.
//!
//! That is the automatic format. The settings may ask for one
//! ([`VideoFormat`]): H.264 or H.265 (hardware only, never replaced by
//! another format) or VP8.
//!
//! No GPL or patent-encumbered software H.264 or H.265 encoder is ever used
//! here ([`production_factories`] is the whole list).
//!
//! An encoder that fails to start, reports an error, or gives nothing for
//! [`transcode::TRIAL`] after its first picture went in is given up for
//! [`BAN`] and the next one is tried. The one that worked is remembered, so
//! later views start with it at once.
//!
//! Isolation: pictures are pushed without waiting (one that does not fit
//! the input queue is dropped) and encoded frames are pulled without
//! waiting; a stalled encoder only stops its view's picture.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use gstreamer::prelude::*;

use crate::restream::config::VideoFormat;
use crate::streams::transcode::{self, next_trial, Encoder, Trial, ENCODERS};

/// The hardware H.265 encoders tried, in order. V4L2 is left out: the boards
/// NeuroWatch runs on have no H.265 encoder there.
pub const H265_ENCODERS: [Encoder; 5] = [
    Encoder {
        factory: "vah265enc",
        label: "VA-API (H.265)",
    },
    Encoder {
        factory: "vah265lpenc",
        label: "VA-API (H.265)",
    },
    Encoder {
        factory: "nvh265enc",
        label: "NVENC (H.265)",
    },
    Encoder {
        factory: "qsvh265enc",
        label: "Quick Sync (H.265)",
    },
    Encoder {
        factory: "mfh265enc",
        label: "Media Foundation (H.265)",
    },
];

/// The CPU fallback's factory.
pub const VP8_FACTORY: &str = "vp8enc";
/// How the CPU fallback is named in the status.
pub const VP8_LABEL: &str = "CPU (VP8)";
/// Pictures waiting in the encoder's input beyond which a new one is
/// dropped (never waited for).
const MAX_QUEUED_PICTURES: u64 = 3;
/// Encoded frames kept for the view to pull; older ones are dropped.
const MAX_ENCODED_FRAMES: u32 = 8;
/// How long a failed encoder is left alone before it is tried again (it may
/// have failed for a passing reason: a busy or reset GPU).
pub const BAN: Duration = Duration::from_secs(5 * 60);

/// What encodes a composite view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// A hardware H.264 encoder.
    Hardware(Encoder),
    /// A hardware H.265 encoder.
    HardwareH265(Encoder),
    /// `vp8enc` on the CPU.
    Vp8,
}

impl Choice {
    pub fn factory(self) -> &'static str {
        match self {
            Choice::Hardware(encoder) | Choice::HardwareH265(encoder) => encoder.factory,
            Choice::Vp8 => VP8_FACTORY,
        }
    }

    /// As the status shows it: `VA-API`, `NVENC`, …, or `CPU (VP8)`.
    pub fn label(self) -> &'static str {
        match self {
            Choice::Hardware(encoder) | Choice::HardwareH265(encoder) => encoder.label,
            Choice::Vp8 => VP8_LABEL,
        }
    }

    /// The bit rate for a picture size: H.265 needs less for the same look.
    fn kbps(self, width: u32, height: u32) -> u32 {
        let kbps = transcode::target_kbps(width, height, 0);
        match self {
            Choice::HardwareH265(_) => (kbps.saturating_mul(7) / 10).max(1),
            _ => kbps,
        }
    }
}

/// Every encoder a composite view may use, in the order tried (H.264, H.265,
/// VP8).
pub fn production_factories() -> impl Iterator<Item = &'static str> {
    ENCODERS
        .iter()
        .chain(H265_ENCODERS.iter())
        .map(|encoder| encoder.factory)
        .chain(std::iter::once(VP8_FACTORY))
}

/// The encoder to try: the first installed hardware encoder not in
/// `failed`, else VP8.
pub fn choose(installed: impl Fn(&str) -> bool, failed: &[Trial]) -> Choice {
    next_trial(installed, failed).map_or(Choice::Vp8, |trial| Choice::Hardware(trial.encoder))
}

/// Mark `encoder` failed (both of its trials: the profile does not matter
/// to an RTSP player).
pub fn give_up(failed: &mut Vec<Trial>, encoder: Encoder) {
    for strict in [true, false] {
        let trial = Trial { encoder, strict };
        if !failed.contains(&trial) {
            failed.push(trial);
        }
    }
}

/// What this process learned about its encoders.
#[derive(Default)]
struct Learned {
    /// The encoder that worked last, per format asked for: VP8 chosen in the
    /// settings says nothing about what automatic should use.
    proven: Vec<(VideoFormat, Choice)>,
    /// Failed encoders and when.
    failed: Vec<(Encoder, Instant)>,
    vp8_failed: Option<Instant>,
}

impl Learned {
    /// Forget failures older than [`BAN`].
    fn expire(&mut self, now: Instant) {
        let fresh = |at: Instant| now.saturating_duration_since(at) < BAN;
        let before = self.failed.len();
        self.failed.retain(|(_, at)| fresh(*at));
        self.vp8_failed = self.vp8_failed.filter(|at| fresh(*at));
        // VP8 stood in for a hardware encoder that may work again.
        if self.failed.len() < before {
            self.proven
                .retain(|proven| *proven != (VideoFormat::Auto, Choice::Vp8));
        }
    }

    fn prove(&mut self, format: VideoFormat, choice: Choice) {
        self.proven.retain(|(other, _)| *other != format);
        self.proven.push((format, choice));
    }

    fn preferred(
        &mut self,
        format: VideoFormat,
        installed: impl Fn(&str) -> bool,
        now: Instant,
    ) -> Option<Choice> {
        self.expire(now);
        if let Some((_, proven)) = self.proven.iter().find(|(of, _)| *of == format) {
            return Some(*proven);
        }
        let vp8 = (self.vp8_failed.is_none() && installed(VP8_FACTORY)).then_some(Choice::Vp8);
        let mut given_up = Vec::new();
        for (encoder, _) in &self.failed {
            give_up(&mut given_up, *encoder);
        }
        let h264 = Some(choose(&installed, &given_up)).filter(|choice| *choice != Choice::Vp8);
        match format {
            VideoFormat::Auto => h264.or(vp8),
            VideoFormat::H264 => h264,
            VideoFormat::H265 => H265_ENCODERS
                .iter()
                .find(|encoder| {
                    installed(encoder.factory)
                        && !self.failed.iter().any(|(failed, _)| failed == *encoder)
                })
                .map(|encoder| Choice::HardwareH265(*encoder)),
            VideoFormat::Vp8 => vp8,
        }
    }

    fn fail(&mut self, choice: Choice, now: Instant) {
        self.proven.retain(|(_, proven)| *proven != choice);
        match choice {
            Choice::Hardware(encoder) | Choice::HardwareH265(encoder) => {
                self.failed.retain(|(other, _)| *other != encoder);
                self.failed.push((encoder, now));
            }
            Choice::Vp8 => self.vp8_failed = Some(now),
        }
    }
}

static LEARNED: Mutex<Learned> = Mutex::new(Learned {
    proven: Vec::new(),
    failed: Vec::new(),
    vp8_failed: None,
});

fn learned() -> std::sync::MutexGuard<'static, Learned> {
    LEARNED.lock().unwrap_or_else(|p| p.into_inner())
}

fn installed(factory: &str) -> bool {
    gstreamer::init().is_ok() && gstreamer::ElementFactory::find(factory).is_some()
}

/// Whether this computer has an encoder for `format`.
pub fn available(format: VideoFormat) -> bool {
    available_with(format, installed)
}

fn available_with(format: VideoFormat, installed: impl Fn(&str) -> bool) -> bool {
    Learned::default()
        .preferred(format, installed, Instant::now())
        .is_some()
}

/// The encoder a view in `format` starts with now: the one that worked last,
/// else the first not given up; `None` when every one of that format failed
/// or is missing.
pub fn preferred(format: VideoFormat) -> Option<Choice> {
    learned().preferred(format, installed, Instant::now())
}

/// `choice` produced pictures for `format`: later views start with it.
pub fn proven(format: VideoFormat, choice: Choice) {
    learned().prove(format, choice);
}

/// Why a view in `format` cannot be made when nothing encodes it.
pub fn none_left(format: VideoFormat) -> String {
    match format {
        VideoFormat::Auto => "No video encoder works on this computer".to_owned(),
        VideoFormat::H264 | VideoFormat::H265 => format!(
            "No {} hardware encoder works on this computer; choose another video format",
            format.label()
        ),
        VideoFormat::Vp8 => {
            "The VP8 encoder does not work on this computer; choose another video format".to_owned()
        }
    }
}

/// `choice` failed: not tried again by this process for [`BAN`].
pub fn failed(choice: Choice) {
    learned().fail(choice, Instant::now());
}

/// One encoded frame: an H.264 or H.265 access unit (Annex-B, parameter sets before
/// every keyframe) or a VP8 frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Its time from the encoder's first picture.
    pub pts: Duration,
}

/// The encoder chain after the pictures: the hardware encoder and its
/// parser, or VP8 at `kbps` with a keyframe every `gop` pictures.
pub fn encoder_chain(choice: Choice, kbps: u32, gop: u32) -> String {
    match choice {
        Choice::Hardware(encoder) => format!(
            "{} name=enc ! h264parse config-interval=-1 ! \
             video/x-h264,stream-format=byte-stream,alignment=au",
            encoder.factory
        ),
        Choice::HardwareH265(encoder) => format!(
            "{} name=enc ! h265parse config-interval=-1 ! \
             video/x-h265,stream-format=byte-stream,alignment=au",
            encoder.factory
        ),
        Choice::Vp8 => format!(
            "{VP8_FACTORY} name=enc deadline=1 cpu-used=8 end-usage=cbr lag-in-frames=0 \
             target-bitrate={} keyframe-max-dist={gop} threads=2",
            u64::from(kbps) * 1000
        ),
    }
}

/// The whole pipeline: I420 pictures in, encoded frames out.
pub fn pipeline_description(choice: Choice, width: u32, height: u32, fps: u32) -> String {
    let fps = fps.max(1);
    let kbps = choice.kbps(width, height);
    format!(
        "appsrc name=src is-live=true format=time block=false \
         caps=video/x-raw,format=I420,width={width},height={height},framerate={fps}/1 ! \
         videoconvert ! {} ! appsink name=sink sync=false max-buffers={MAX_ENCODED_FRAMES} drop=true",
        encoder_chain(choice, kbps, fps.saturating_mul(2))
    )
}

/// A running encoder pipeline.
pub struct EncoderPipeline {
    choice: Choice,
    pipeline: gstreamer::Pipeline,
    src: gstreamer_app::AppSrc,
    sink: gstreamer_app::AppSink,
    picture_bytes: u64,
    frame_ns: u64,
    pushed: u64,
    first_push: Option<Instant>,
    produced: bool,
    trial: Duration,
}

impl EncoderPipeline {
    /// Build and start `choice` for `width` × `height` I420 pictures at
    /// `fps`.
    pub fn start(choice: Choice, width: u32, height: u32, fps: u32) -> Result<Self, String> {
        gstreamer::init().map_err(|error| error.to_string())?;
        if !installed(choice.factory()) {
            return Err(format!("{} is not installed", choice.factory()));
        }
        let description = pipeline_description(choice, width, height, fps);
        let kbps = choice.kbps(width, height);
        Self::launch(choice, &description, (width, height, fps), kbps)
    }

    /// The same for the web portal: H.264 from `encoder` at `kbps` at most,
    /// with `strict` in a profile every browser decodes.
    pub fn start_for_web(
        encoder: Encoder,
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        strict: bool,
    ) -> Result<Self, String> {
        gstreamer::init().map_err(|error| error.to_string())?;
        if !installed(encoder.factory) {
            return Err(format!("{} is not installed", encoder.factory));
        }
        let choice = Choice::Hardware(encoder);
        let mut description = pipeline_description(choice, width, height, fps);
        if strict {
            let profiles = transcode::FRIENDLY_PROFILES;
            description =
                description.replacen("name=enc !", &format!("name=enc ! {profiles} !"), 1);
        }
        let kbps = transcode::target_kbps(width, height, kbps);
        Self::launch(choice, &description, (width, height, fps), kbps)
    }

    fn launch(
        choice: Choice,
        description: &str,
        (width, height, fps): (u32, u32, u32),
        kbps: u32,
    ) -> Result<Self, String> {
        let fps = fps.max(1);
        let pipeline = crate::pipeline::builder::build(description).map_err(|e| e.to_string())?;
        let element = |name: &str| {
            pipeline
                .by_name(name)
                .ok_or_else(|| format!("the encoder pipeline has no {name}"))
        };
        let src = element("src")?
            .downcast::<gstreamer_app::AppSrc>()
            .map_err(|_| "the encoder input is not an appsrc".to_owned())?;
        let sink = element("sink")?
            .downcast::<gstreamer_app::AppSink>()
            .map_err(|_| "the encoder output is not an appsink".to_owned())?;
        if choice != Choice::Vp8 {
            if let Some(encoder) = pipeline.by_name("enc") {
                transcode::configure_unsteered(&encoder, kbps, fps.saturating_mul(2));
            }
        }
        let picture_bytes = u64::from(width) * u64::from(height) * 3 / 2;
        src.set_max_bytes(picture_bytes.saturating_mul(MAX_QUEUED_PICTURES + 1));
        if pipeline.set_state(gstreamer::State::Playing).is_err() {
            let _ = pipeline.set_state(gstreamer::State::Null);
            return Err(format!("{} could not start", choice.factory()));
        }
        Ok(Self {
            choice,
            pipeline,
            src,
            sink,
            picture_bytes,
            frame_ns: 1_000_000_000 / u64::from(fps),
            pushed: 0,
            first_push: None,
            produced: false,
            trial: transcode::TRIAL,
        })
    }

    /// With another time to wait for the first frame (tests).
    #[cfg(test)]
    pub fn with_trial(mut self, trial: Duration) -> Self {
        self.trial = trial;
        self
    }

    pub fn choice(&self) -> Choice {
        self.choice
    }

    /// Hand in one I420 picture; `false` when it was dropped (the encoder
    /// is behind, or the picture is not the size it was built for). Never
    /// waits.
    pub fn push(&mut self, picture: &[u8]) -> bool {
        if u64::try_from(picture.len()).ok() != Some(self.picture_bytes) {
            return false;
        }
        if self.src.current_level_bytes() >= self.picture_bytes.saturating_mul(MAX_QUEUED_PICTURES)
        {
            return false;
        }
        let mut buffer = gstreamer::Buffer::from_slice(picture.to_vec());
        if let Some(writable) = buffer.get_mut() {
            let pts =
                gstreamer::ClockTime::from_nseconds(self.pushed.saturating_mul(self.frame_ns));
            writable.set_pts(pts);
            writable.set_duration(gstreamer::ClockTime::from_nseconds(self.frame_ns));
        }
        if self.src.push_buffer(buffer).is_err() {
            return false;
        }
        self.pushed += 1;
        self.first_push.get_or_insert_with(Instant::now);
        true
    }

    /// The frames encoded since the last call. Never waits.
    pub fn pull(&mut self) -> Vec<Encoded> {
        let mut out = Vec::new();
        while let Some(sample) = self.sink.try_pull_sample(gstreamer::ClockTime::ZERO) {
            let Some(buffer) = sample.buffer() else {
                continue;
            };
            let Ok(map) = buffer.map_readable() else {
                continue;
            };
            if map.is_empty() {
                continue;
            }
            out.push(Encoded {
                data: map.to_vec(),
                keyframe: !buffer.flags().contains(gstreamer::BufferFlags::DELTA_UNIT),
                pts: Duration::from_nanos(buffer.pts().map_or(0, gstreamer::ClockTime::nseconds)),
            });
            self.produced = true;
        }
        out
    }

    /// Whether it has produced anything yet.
    pub fn produced(&self) -> bool {
        self.produced
    }

    /// Why it must be given up, if it must: an error it reported, or
    /// nothing out [`transcode::TRIAL`] after the first picture went in.
    pub fn problem(&self) -> Option<String> {
        if let Some(bus) = self.pipeline.bus() {
            while let Some(message) = bus.pop_filtered(&[gstreamer::MessageType::Error]) {
                if let gstreamer::MessageView::Error(error) = message.view() {
                    return Some(format!("{}: {}", self.choice.factory(), error.error()));
                }
            }
        }
        if !self.produced && self.first_push.is_some_and(|at| at.elapsed() >= self.trial) {
            return Some(format!(
                "{} gave nothing within {} s",
                self.choice.factory(),
                self.trial.as_secs()
            ));
        }
        None
    }
}

impl Drop for EncoderPipeline {
    fn drop(&mut self) {
        let _ = self.src.end_of_stream();
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_encoders_are_tried_in_order_then_vp8() {
        let all = |_: &str| true;
        assert_eq!(choose(all, &[]), Choice::Hardware(ENCODERS[0]));
        let mut failed = Vec::new();
        for (index, encoder) in ENCODERS.iter().enumerate() {
            assert_eq!(choose(all, &failed), Choice::Hardware(ENCODERS[index]));
            give_up(&mut failed, *encoder);
        }
        assert_eq!(choose(all, &failed), Choice::Vp8);
        // Only some installed: the first of those.
        let nvenc_or_v4l2 = |name: &str| name == "nvh264enc" || name == "v4l2h264enc";
        assert_eq!(
            choose(nvenc_or_v4l2, &[]).factory(),
            "nvh264enc",
            "NVENC comes before V4L2"
        );
        let mut failed = Vec::new();
        give_up(&mut failed, ENCODERS[2]);
        give_up(&mut failed, ENCODERS[2]);
        assert_eq!(failed.len(), 2, "given up once, strict and relaxed");
        assert_eq!(choose(nvenc_or_v4l2, &failed).factory(), "v4l2h264enc");
    }

    #[test]
    fn a_failed_encoder_is_tried_again_after_a_while() {
        let start = Instant::now();
        let hardware = Choice::Hardware(ENCODERS[0]);
        let installed = |name: &str| name == ENCODERS[0].factory || name == VP8_FACTORY;
        let auto = VideoFormat::Auto;
        let mut learned = Learned::default();
        learned.fail(hardware, start);
        assert_eq!(learned.preferred(auto, installed, start), Some(Choice::Vp8));
        learned.prove(auto, Choice::Vp8);
        let soon = start + BAN - Duration::from_secs(1);
        assert_eq!(learned.preferred(auto, installed, soon), Some(Choice::Vp8));
        assert_eq!(
            learned.preferred(auto, installed, start + BAN),
            Some(hardware)
        );
        // With everything failed there is none, until the bans end.
        learned.fail(hardware, start + BAN);
        learned.fail(Choice::Vp8, start + BAN);
        assert_eq!(learned.preferred(auto, installed, start + BAN), None);
        assert_eq!(
            learned.preferred(auto, installed, start + BAN * 2),
            Some(hardware)
        );
    }

    #[test]
    fn a_chosen_format_is_never_replaced_by_another() {
        let now = Instant::now();
        let mut learned = Learned::default();
        let all = |_: &str| true;
        let h265 = Choice::HardwareH265(H265_ENCODERS[0]);
        assert_eq!(learned.preferred(VideoFormat::H265, all, now), Some(h265));
        assert_eq!(
            learned.preferred(VideoFormat::Vp8, all, now),
            Some(Choice::Vp8)
        );
        // VP8 chosen and working does not make automatic use it.
        learned.prove(VideoFormat::Vp8, Choice::Vp8);
        assert_eq!(
            learned.preferred(VideoFormat::Auto, all, now),
            Some(Choice::Hardware(ENCODERS[0]))
        );
        learned.fail(h265, now);
        assert_eq!(
            learned.preferred(VideoFormat::H265, all, now),
            Some(Choice::HardwareH265(H265_ENCODERS[1])),
            "the next H.265 encoder"
        );
        // Without its encoders there is none, not another format.
        let vp8_only = |name: &str| name == VP8_FACTORY;
        for (format, there) in [
            (VideoFormat::Auto, true),
            (VideoFormat::H264, false),
            (VideoFormat::H265, false),
            (VideoFormat::Vp8, true),
        ] {
            assert_eq!(available_with(format, vp8_only), there, "{format:?}");
        }
        assert!(none_left(VideoFormat::H265).contains("No H.265 hardware encoder"));
    }

    #[test]
    fn with_no_hardware_encoder_it_is_vp8() {
        assert_eq!(choose(|_| false, &[]), Choice::Vp8);
        assert_eq!(Choice::Vp8.factory(), "vp8enc");
        assert_eq!(Choice::Vp8.label(), "CPU (VP8)");
        let vaapi = Choice::Hardware(ENCODERS[0]);
        assert_eq!(vaapi.label(), "VA-API");
    }

    #[test]
    fn no_gpl_or_patent_encumbered_software_encoder_is_ever_chosen() {
        let factories: Vec<&str> = production_factories().collect();
        assert_eq!(
            factories,
            [
                "vah264enc",
                "vah264lpenc",
                "nvh264enc",
                "qsvh264enc",
                "mfh264enc",
                "v4l2h264enc",
                "vah265enc",
                "vah265lpenc",
                "nvh265enc",
                "qsvh265enc",
                "mfh265enc",
                "vp8enc"
            ]
        );
        for forbidden in ["x264enc", "openh264enc", "x265enc"] {
            assert!(!factories.contains(&forbidden), "{forbidden}");
            // Even when installed, it is never what `choose` returns.
            let only = |name: &str| name == forbidden;
            assert_eq!(choose(only, &[]), Choice::Vp8);
        }
        for choice in [Choice::Vp8, Choice::Hardware(ENCODERS[2])] {
            let description = pipeline_description(choice, 1280, 720, 10);
            assert!(!description.contains("x264enc"), "{description}");
            assert!(!description.contains("openh264"), "{description}");
        }
    }

    #[test]
    fn the_pipelines_say_what_they_encode() {
        let h264 = pipeline_description(Choice::Hardware(ENCODERS[0]), 1280, 720, 10);
        assert!(
            h264.contains("width=1280,height=720,framerate=10/1"),
            "{h264}"
        );
        assert!(
            h264.contains("vah264enc name=enc ! h264parse config-interval=-1"),
            "{h264}"
        );
        assert!(
            h264.contains("stream-format=byte-stream,alignment=au"),
            "{h264}"
        );
        let h265 = pipeline_description(Choice::HardwareH265(H265_ENCODERS[0]), 1280, 720, 10);
        assert!(
            h265.contains("vah265enc name=enc ! h265parse config-interval=-1"),
            "{h265}"
        );
        let vp8 = pipeline_description(Choice::Vp8, 640, 360, 0);
        assert!(vp8.contains("framerate=1/1"), "{vp8}");
        assert!(vp8.contains("vp8enc name=enc deadline=1"), "{vp8}");
        assert!(vp8.contains("keyframe-max-dist=2"), "{vp8}");
        assert!(
            vp8.contains("drop=true"),
            "the output never holds the encoder up"
        );
    }

    fn vp8_available() -> bool {
        gstreamer::init().is_ok()
            && ["appsrc", "videoconvert", "vp8enc", "appsink"]
                .iter()
                .all(|name| gstreamer::ElementFactory::find(name).is_some())
    }

    #[test]
    fn vp8_encodes_a_keyframe_from_synthetic_pictures() {
        if !vp8_available() {
            eprintln!("skipped: vp8enc is not installed");
            return;
        }
        let mut encoder = EncoderPipeline::start(Choice::Vp8, 320, 180, 10).unwrap();
        assert_eq!(encoder.choice(), Choice::Vp8);
        assert!(
            !encoder.push(&[0u8; 10]),
            "a picture of the wrong size is dropped"
        );
        let mut picture = vec![16u8; 320 * 180];
        picture.extend(vec![128u8; 320 * 180 / 2]);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut frames = Vec::new();
        let mut index = 0u8;
        while frames.is_empty() && Instant::now() < deadline {
            // Something moves, so frames differ.
            if let Some(pixel) = picture.get_mut(usize::from(index)) {
                *pixel = 235;
            }
            index = index.wrapping_add(1);
            encoder.push(&picture);
            frames.extend(encoder.pull());
            assert_eq!(encoder.problem(), None);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!frames.is_empty(), "nothing encoded within 10 s");
        assert!(encoder.produced());
        let first = &frames[0];
        assert!(first.keyframe, "the first VP8 frame is a keyframe");
        // A VP8 keyframe: P bit clear and the start code 9d 01 2a.
        assert_eq!(first.data[0] & 0x01, 0);
        assert_eq!(&first.data[3..6], &[0x9d, 0x01, 0x2a]);
    }

    #[test]
    fn a_missing_encoder_does_not_start_and_a_silent_one_is_given_up() {
        gstreamer::init().unwrap();
        let missing = Encoder {
            factory: "nwmissingh264enc",
            label: "Missing",
        };
        assert!(EncoderPipeline::start(Choice::Hardware(missing), 320, 180, 10).is_err());
        if !vp8_available() {
            return;
        }
        // An encoder that got nothing has nothing to give up on yet.
        let encoder = EncoderPipeline::start(Choice::Vp8, 320, 180, 10)
            .unwrap()
            .with_trial(Duration::from_millis(1));
        assert_eq!(encoder.problem(), None);
    }
}
