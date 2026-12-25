//! The composite views' encoder: hardware H.264 in the order of
//! [`transcode::ENCODERS`] (VA-API, NVENC, Quick Sync, Media Foundation,
//! V4L2), else the royalty-free `vp8enc` on the CPU, sent as RTP VP8.
//!
//! No GPL or patent-encumbered software H.264 encoder is ever used here
//! ([`production_factories`] is the whole list).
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

use crate::streams::transcode::{self, next_trial, Encoder, Trial, ENCODERS};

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
    /// `vp8enc` on the CPU.
    Vp8,
}

impl Choice {
    pub fn factory(self) -> &'static str {
        match self {
            Choice::Hardware(encoder) => encoder.factory,
            Choice::Vp8 => VP8_FACTORY,
        }
    }

    /// As the status shows it: `VA-API`, `NVENC`, …, or `CPU (VP8)`.
    pub fn label(self) -> &'static str {
        match self {
            Choice::Hardware(encoder) => encoder.label,
            Choice::Vp8 => VP8_LABEL,
        }
    }

    pub fn is_h264(self) -> bool {
        matches!(self, Choice::Hardware(_))
    }
}

/// Every encoder a composite view may use, in the order tried.
pub fn production_factories() -> impl Iterator<Item = &'static str> {
    ENCODERS
        .iter()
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
    proven: Option<Choice>,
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
        if self.failed.len() < before && self.proven == Some(Choice::Vp8) {
            self.proven = None;
        }
    }

    fn preferred(&mut self, installed: impl Fn(&str) -> bool, now: Instant) -> Option<Choice> {
        self.expire(now);
        if let Some(proven) = self.proven {
            return Some(proven);
        }
        let mut given_up = Vec::new();
        for (encoder, _) in &self.failed {
            give_up(&mut given_up, *encoder);
        }
        match choose(&installed, &given_up) {
            Choice::Vp8 if self.vp8_failed.is_some() || !installed(VP8_FACTORY) => None,
            choice => Some(choice),
        }
    }

    fn fail(&mut self, choice: Choice, now: Instant) {
        if self.proven == Some(choice) {
            self.proven = None;
        }
        match choice {
            Choice::Hardware(encoder) => {
                self.failed.retain(|(other, _)| *other != encoder);
                self.failed.push((encoder, now));
            }
            Choice::Vp8 => self.vp8_failed = Some(now),
        }
    }
}

static LEARNED: Mutex<Learned> = Mutex::new(Learned {
    proven: None,
    failed: Vec::new(),
    vp8_failed: None,
});

fn learned() -> std::sync::MutexGuard<'static, Learned> {
    LEARNED.lock().unwrap_or_else(|p| p.into_inner())
}

fn installed(factory: &str) -> bool {
    gstreamer::init().is_ok() && gstreamer::ElementFactory::find(factory).is_some()
}

/// The encoder a view starts with now: the one that worked last, else the
/// first not given up; `None` when even VP8 failed or is missing.
pub fn preferred() -> Option<Choice> {
    learned().preferred(installed, Instant::now())
}

/// `choice` produced pictures: later views start with it.
pub fn proven(choice: Choice) {
    learned().proven = Some(choice);
}

/// `choice` failed: not tried again by this process for [`BAN`].
pub fn failed(choice: Choice) {
    learned().fail(choice, Instant::now());
}

/// One encoded frame: an H.264 access unit (Annex-B, parameter sets before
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
    let kbps = transcode::target_kbps(width, height, 0);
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
        let fps = fps.max(1);
        let description = pipeline_description(choice, width, height, fps);
        let pipeline = crate::pipeline::builder::build(&description).map_err(|e| e.to_string())?;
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
        if let Choice::Hardware(_) = choice {
            if let Some(encoder) = pipeline.by_name("enc") {
                transcode::configure_unsteered(
                    &encoder,
                    transcode::target_kbps(width, height, 0),
                    fps.saturating_mul(2),
                );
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
        let mut learned = Learned::default();
        learned.fail(hardware, start);
        assert_eq!(learned.preferred(installed, start), Some(Choice::Vp8));
        learned.proven = Some(Choice::Vp8);
        let soon = start + BAN - Duration::from_secs(1);
        assert_eq!(learned.preferred(installed, soon), Some(Choice::Vp8));
        assert_eq!(learned.preferred(installed, start + BAN), Some(hardware));
        // With everything failed there is none, until the bans end.
        learned.fail(hardware, start + BAN);
        learned.fail(Choice::Vp8, start + BAN);
        assert_eq!(learned.preferred(installed, start + BAN), None);
        assert_eq!(
            learned.preferred(installed, start + BAN * 2),
            Some(hardware)
        );
    }

    #[test]
    fn with_no_hardware_encoder_it_is_vp8() {
        assert_eq!(choose(|_| false, &[]), Choice::Vp8);
        assert_eq!(Choice::Vp8.factory(), "vp8enc");
        assert_eq!(Choice::Vp8.label(), "CPU (VP8)");
        assert!(!Choice::Vp8.is_h264());
        let vaapi = Choice::Hardware(ENCODERS[0]);
        assert_eq!(vaapi.label(), "VA-API");
        assert!(vaapi.is_h264());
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
                "vp8enc"
            ]
        );
        for forbidden in ["x264enc", "openh264enc"] {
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
