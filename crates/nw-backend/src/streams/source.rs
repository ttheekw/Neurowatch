//! A hub's camera connection: receive, depayload and parse, never decode.
//!
//! The pipeline ends in one `appsink` per media type. Its callback wraps the
//! sample in a [`SharedUnit`] and hands it to the hub, which fans it out; it
//! returns at once (the appsink rule). Units are parsed into what Matroska
//! stores as it is (H.264 `avc`, H.265 `hvc1`/`hev1`, JPEG; AAC, G.711, Opus,
//! PCM), the recorder's format, so a recording is the camera's bitstream.
//!
//! One thread per hub runs [`run`]: connect, watch the bus and the video's
//! progress, and on failure tell every subscriber (a discontinuity), back
//! off (as the desktop view does) and connect again, while anyone subscribes.
//!
//! Two kinds of connection encode here: a camera with privacy masks
//! ([`privacy`]) and a USB camera, whose raw pictures have nothing to keep as
//! they are ([`local`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gstreamer::prelude::*;
use nw_core::camera::{CameraConfig, Transport};

use super::queue::ConsumerKind;
use super::{local, lock, privacy, Hub, Media, Phase, SharedUnit};
use crate::pipeline::builder::{self, gst_quote, is_local_file_url, url_with_credentials_str};
use crate::pipeline::supervisor::{
    backoff_slice, camera_was_unreachable, probe_source, retry_delay, source_endpoint,
    NO_FRAME_TIMEOUT,
};

const VIDEO_SINK: &str = "hub_video";
const AUDIO_SINK: &str = "hub_audio";
const SOURCE: &str = "hub_src";
/// Where an RTSP camera's video branches meet before the video appsink.
const VIDEO_IN: &str = "hub_video_in";
/// How often a running connection checks its bus, progress and subscribers.
const POLL: Duration = Duration::from_millis(100);
/// Longest a camera may send video without a keyframe (a picture complete
/// in itself) before its connection counts as failed. Without keyframes
/// nothing can be shown, started or cut into files, and the segment writer
/// holds every unit until the next one, so its queue would grow by the
/// camera's bit rate. Cameras send one every 1 to 4 s; "smart" codecs stretch
/// that to some 30 s.
pub(crate) const KEYFRAME_TIMEOUT: Duration = Duration::from_secs(60);
// A recording's first write waits for its first group of pictures to end:
// the limit on that wait must be the longer one, or a slow keyframe would be
// taken for a writer that does not write.
const _: () =
    assert!(crate::pipeline::ingest::WRITE_STALL_TIMEOUT.as_secs() > KEYFRAME_TIMEOUT.as_secs());
/// How long a camera's first try gets to send its first video unit when
/// somebody only watches: doubled with each failure, up to
/// [`NO_FRAME_TIMEOUT`]. Some cameras now and then accept a connection and
/// send nothing on it, and answer the next one at once.
const FIRST_VIDEO: Duration = Duration::from_secs(5);
/// How often a hub resting after "camera unreachable" checks whether the
/// camera answers again (one connection attempt to its port).
const RETURN_PROBE_EVERY: Duration = Duration::from_secs(2);

enum Outcome {
    Closed,
    Failed { reason: String, delivered: bool },
}

/// What a connection's video sink has received.
#[derive(Default)]
struct Arrived {
    units: AtomicU64,
    keyframes: AtomicU64,
    /// Pictures handed to this connection's encoder so far: a masked
    /// camera's once masked ([`privacy::install`]), a USB camera's
    /// ([`local::count_pictures`]).
    to_encoder: Arc<AtomicU64>,
    /// A USB camera's encoder raised an error (it does not work here).
    encoder_error: std::sync::atomic::AtomicBool,
}

/// Why a connection that is up counts as failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stall {
    /// No video unit at all for [`NO_FRAME_TIMEOUT`], or no first one for
    /// [`first_video_limit`].
    NoVideo,
    /// Units arrive, none of them a keyframe, for the keyframe limit.
    NoKeyframe,
}

/// A connection's progress: video units, and keyframes among them.
struct Progress {
    units: u64,
    keyframes: u64,
    last_unit: Instant,
    last_keyframe: Instant,
    keyframe_limit: Duration,
    /// Longest wait for the first unit.
    first_limit: Duration,
}

impl Progress {
    fn new(now: Instant, keyframe_limit: Duration) -> Self {
        Self {
            units: 0,
            keyframes: 0,
            last_unit: now,
            last_keyframe: now,
            keyframe_limit,
            first_limit: NO_FRAME_TIMEOUT,
        }
    }

    /// Take the counters as read at `now`; `Some` when the connection stalled.
    fn observe(&mut self, units: u64, keyframes: u64, now: Instant) -> Option<Stall> {
        if units != self.units {
            self.units = units;
            self.last_unit = now;
        }
        if keyframes != self.keyframes {
            self.keyframes = keyframes;
            self.last_keyframe = now;
        }
        let limit = if self.units == 0 {
            self.first_limit
        } else {
            NO_FRAME_TIMEOUT
        };
        if now.duration_since(self.last_unit) >= limit {
            // The keyframe clock runs only while video arrives.
            return Some(Stall::NoVideo);
        }
        (now.duration_since(self.last_keyframe) >= self.keyframe_limit).then_some(Stall::NoKeyframe)
    }
}

/// Longest wait for a connection's first video after `failures` failed ones.
fn first_video_limit(failures: u32) -> Duration {
    (FIRST_VIDEO * (1 << failures.min(4))).min(NO_FRAME_TIMEOUT)
}

/// Whether a silent connection to `hub`'s camera may be given up early: a
/// network camera that is only watched. One whose footage is kept gets the
/// whole [`NO_FRAME_TIMEOUT`], as does one whose pictures are encoded here,
/// where the encoder has to start as well.
fn only_watched(hub: &Hub) -> bool {
    if hub.camera.is_masked()
        || local::is_device(&hub.camera)
        || source_endpoint(&hub.camera.url).is_none()
    {
        return false;
    }
    let (roles, ..) = lock(&hub.core).metrics(Instant::now());
    !roles.contains_key(&ConsumerKind::Recording) && !roles.contains_key(&ConsumerKind::CloudBackup)
}

/// The pipeline for `camera`'s URL up to its appsinks, and whether a file
/// is paced to its timestamps. `None`: nothing compressed to share (V4L2).
pub(super) fn description(camera: &CameraConfig) -> Option<(String, bool)> {
    described(camera, &format!("appsink name={VIDEO_SINK}"))
}

/// [`description`] for a camera with privacy masks: its video is decoded,
/// masked and encoded again with `encoder` ([`privacy::encoder_chain`])
/// before the video appsink.
pub(super) fn masked_description(camera: &CameraConfig, encoder: &str) -> Option<(String, bool)> {
    described(camera, &privacy::masked_video_tail(encoder, VIDEO_SINK))
}

/// A USB camera's pipeline: its device (or, in tests, `source` standing in
/// for it), its pictures encoded with `encoder` ([`privacy::encoder_chain`])
/// before the video appsink ([`local::video_tail`]). Never paced: the device
/// is live. `None` for any other camera.
pub(super) fn device_description(
    camera: &CameraConfig,
    encoder: &str,
    source: Option<&str>,
) -> Option<(String, bool)> {
    let device = crate::pipeline::capture::capture_device(&camera.url)?;
    let source = source.map_or_else(|| device.source_element(), str::to_owned);
    Some((
        format!("{source} ! {}", local::video_tail(encoder, VIDEO_SINK)),
        false,
    ))
}

/// The pipeline for `camera`'s URL with its parsed video going into `video`.
fn described(camera: &CameraConfig, video: &str) -> Option<(String, bool)> {
    let url = &camera.url;
    let with_credentials = || {
        gst_quote(&url_with_credentials_str(
            url,
            camera.username.as_deref(),
            camera.password_b64.as_deref(),
        ))
    };
    if url.starts_with("rtsp://") || url.starts_with("rtsps://") {
        let protocols = match camera.transport {
            Transport::Tcp => "tcp",
            Transport::Udp => "udp",
        };
        // H.264 and H.265 get their parser by name, which asks the appsink
        // for its form (Matroska's `avc` / `hvc1`). Under `parsebin` the
        // parser is not told: on GStreamer 1.24.13 (NeuroWatch 0.1.6, a
        // Raspberry Pi, 2026-11-15) some cameras' H.264 (Hikvision
        // DS-2CD1221-I5) stayed `byte-stream`, the link to the appsink
        // failed and the connection retried for ever ("not-linked"). Other
        // video still goes through `parsebin`. The branch whose caps match
        // the camera's video pad takes it (in this order); the rest stay
        // idle, as the audio branch does for a camera without sound, which
        // takes the audio track the hub selects (`select-stream`).
        Some((
            format!(
                "rtspsrc name={SOURCE} location=\"{}\" latency=100 protocols={protocols} \
                 do-rtsp-keep-alive=true retry=5 \
                 {SOURCE}. ! application/x-rtp,media=video,encoding-name=H264 ! rtph264depay ! h264parse ! {VIDEO_IN}. \
                 {SOURCE}. ! application/x-rtp,media=video,encoding-name=H265 ! rtph265depay ! h265parse ! {VIDEO_IN}. \
                 {SOURCE}. ! application/x-rtp,media=video ! parsebin ! {VIDEO_IN}. \
                 funnel name={VIDEO_IN} ! {video} \
                 {SOURCE}. ! application/x-rtp,media=audio ! parsebin ! appsink name={AUDIO_SINK}",
                with_credentials()
            ),
            false,
        ))
    } else if url.starts_with("rtmp://") {
        Some((
            format!(
                "rtmpsrc location=\"{}\" ! flvdemux ! h264parse config-interval=-1 ! {video}",
                gst_quote(url)
            ),
            false,
        ))
    } else if url.starts_with("http://") || url.starts_with("https://") {
        Some((
            format!(
                "souphttpsrc location=\"{}\" is-live=true ! multipartdemux ! jpegparse ! {video}",
                with_credentials()
            ),
            false,
        ))
    } else if is_local_file_url(url) {
        Some((
            format!(
                "filesrc location=\"{}\" ! parsebin ! {video}",
                gst_quote(url)
            ),
            true,
        ))
    } else {
        None
    }
}

/// What the segment writer (`matroskamux`) takes for `media`, so the parsers
/// output the stream in a form it stores as it is.
fn matroska_caps(media: Media) -> gstreamer::Caps {
    static VIDEO: OnceLock<gstreamer::Caps> = OnceLock::new();
    static AUDIO: OnceLock<gstreamer::Caps> = OnceLock::new();
    let (cell, template) = match media {
        Media::Video => (&VIDEO, "video_%u"),
        Media::Audio => (&AUDIO, "audio_%u"),
    };
    cell.get_or_init(|| {
        gstreamer::ElementFactory::find("matroskamux")
            .and_then(|factory| {
                factory
                    .static_pad_templates()
                    .iter()
                    .find(|t| t.name_template() == template)
                    .map(|t| t.caps())
            })
            .unwrap_or_else(gstreamer::Caps::new_any)
    })
    .clone()
}

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
}

/// What a hub sink takes and how it runs. The sound sink never holds up the
/// pipeline: a camera without sound never sends it anything, and a sink still
/// waiting for its first buffer would keep the whole connection from playing
/// (no video would arrive either).
fn configure_sink(sink: &gstreamer_app::AppSink, media: Media, paced: bool) {
    sink.set_caps(Some(&matroska_caps(media)));
    sink.set_property("sync", paced);
    if media == Media::Audio {
        sink.set_property("async", false);
    }
}

/// Feed `sink`'s samples to the hub as `media` units.
fn connect_sink(
    pipeline: &gstreamer::Pipeline,
    name: &str,
    media: Media,
    paced: bool,
    hub: &Arc<Hub>,
    arrived: &Arc<Arrived>,
) {
    let Some(sink) = pipeline
        .by_name(name)
        .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
    else {
        return;
    };
    configure_sink(&sink, media, paced);
    let (hub, arrived) = (Arc::clone(hub), Arc::clone(arrived));
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
                let (Some(buffer), Some(caps)) = (sample.buffer_owned(), sample.caps_owned())
                else {
                    return Ok(gstreamer::FlowSuccess::Ok);
                };
                if media == Media::Video {
                    arrived.units.fetch_add(1, Ordering::Relaxed);
                    if !buffer.flags().contains(gstreamer::BufferFlags::DELTA_UNIT) {
                        arrived.keyframes.fetch_add(1, Ordering::Relaxed);
                    }
                }
                hub.publish(SharedUnit {
                    media,
                    buffer,
                    caps,
                    arrived_us: now_us(),
                    frame: None,
                });
                Ok(gstreamer::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// The hub's thread: connect, stream, reconnect, until nobody subscribes.
pub(super) fn run(hub: Arc<Hub>) {
    let cam_id = hub.camera.id.clone();
    let mut failures = 0u32;
    loop {
        hub.beat();
        if hub.try_close() {
            break;
        }
        hub.set_state(Phase::Connecting, failures, None, false);
        match connect(&hub, failures) {
            Outcome::Closed => break,
            Outcome::Failed { reason, .. }
                if reason == local::NO_ENCODER && local::is_device(&hub.camera) =>
            {
                // Every encoder failed on this USB camera: its readers go
                // back to reading the device themselves (`local`).
                tracing::warn!(cam_id = %cam_id, "No H.264 encoder works for this USB camera; it is shown live but not recorded");
                local::give_up(&hub.camera.url);
                hub.give_up(reason);
                break;
            }
            Outcome::Failed { reason, delivered } => {
                let reason = crate::pipeline::sanitize_credentials(&reason);
                lock(&hub.frames).restart();
                lock(&hub.core).disconnect(&reason);
                if delivered {
                    failures = 0;
                }
                let attempt = failures;
                failures = failures.saturating_add(1);
                tracing::debug!(cam_id = %cam_id, attempt = failures, reason = %reason, "Camera connection failed");
                let wait = retry_delay(attempt, &reason, &cam_id);
                let watch_return = camera_was_unreachable(&reason);
                hub.set_state(Phase::Retrying, failures, Some(reason), delivered);
                if !rest(&hub, wait, watch_return) {
                    break;
                }
            }
        }
    }
    tracing::debug!(cam_id = %cam_id, "Camera connection closed");
}

/// Wait out a backoff; `false` once the hub closed. Ends early when the
/// camera answered elsewhere (its desktop view got data), and, after a
/// failure to reach the camera at all (`watch_return`), as soon as its port
/// accepts a connection again: a recorder with no desktop view has no other
/// way to learn that the camera is back, and a pause grown to 30 s (36 s with
/// jitter) would leave the footage missing long after it returned.
fn rest(hub: &Arc<Hub>, wait: Duration, watch_return: bool) -> bool {
    let until = Instant::now() + wait;
    let answers = hub.reachability.as_ref().map(|r| (r, r.mark()));
    let mut next_probe = Instant::now() + RETURN_PROBE_EVERY;
    while let Some(slice) = backoff_slice(until, Instant::now()) {
        hub.beat();
        if hub.try_close() {
            return false;
        }
        if answers.is_some_and(|(r, mark)| r.answered_since(mark)) {
            break;
        }
        if watch_return && Instant::now() >= next_probe {
            next_probe = Instant::now() + RETURN_PROBE_EVERY;
            if probe_source(&hub.camera.url).is_ok() {
                break;
            }
        }
        std::thread::sleep(slice.min(POLL));
    }
    !hub.try_close()
}

/// The encoder a test gave its hubs instead of a hardware one
/// (`StreamHubs::with_mask_encoder`); never set outside tests.
fn test_encoder(hub: &Hub) -> Option<String> {
    #[cfg(test)]
    return hub.mask_encoder.clone();
    #[cfg(not(test))]
    {
        let _ = hub;
        None
    }
}

/// What a test gave its hubs instead of a USB camera's device
/// (`StreamHubs::with_capture_source`); never set outside tests.
fn test_capture_source(hub: &Hub) -> Option<String> {
    #[cfg(test)]
    return hub.capture_source.clone();
    #[cfg(not(test))]
    {
        let _ = hub;
        None
    }
}

/// One connection, after `failures` failed ones in a row.
fn connect(hub: &Arc<Hub>, failures: u32) -> Outcome {
    let failed = |reason: String| Outcome::Failed {
        reason,
        delivered: false,
    };
    if let Err(reason) = probe_source(&hub.camera.url) {
        return failed(reason);
    }
    // A masked camera is decoded, masked and encoded again here; never
    // shared as the camera sent it. A USB camera's raw pictures are encoded.
    let masked = hub.camera.is_masked();
    let device = local::is_device(&hub.camera);
    if device && local::given_up(&hub.camera.url) {
        return failed(local::NO_ENCODER.into());
    }
    let encoder = if (masked || device) && test_encoder(hub).is_none() {
        let given_up = lock(&hub.failed_encoders).clone();
        match privacy::next_encoder(
            |name| gstreamer::ElementFactory::find(name).is_some(),
            &given_up,
        ) {
            Some(encoder) => Some(encoder),
            None if device => return failed(local::NO_ENCODER.into()),
            None => {
                // Every encoder failed: all are tried again after the backoff.
                lock(&hub.failed_encoders).clear();
                return failed(privacy::NO_ENCODER.into());
            }
        }
    } else {
        None
    };
    let chain = || {
        test_encoder(hub)
            .or_else(|| encoder.map(privacy::encoder_chain))
            .unwrap_or_default()
    };
    let described = if masked {
        masked_description(&hub.camera, &chain())
    } else if device {
        device_description(&hub.camera, &chain(), test_capture_source(hub).as_deref())
    } else {
        description(&hub.camera)
    };
    let Some((description, paced)) = described else {
        return failed("this source has no compressed video to share".into());
    };
    let pipeline = match builder::build(&description) {
        Ok(pipeline) => pipeline,
        Err(error) => return failed(error.to_string()),
    };
    let arrived = Arc::new(Arrived::default());
    if masked {
        let mask_point = pipeline
            .by_name(privacy::MASK_POINT)
            .and_then(|element| element.static_pad("src"));
        let (Some(mask_point), Some(encoder)) =
            (mask_point, pipeline.by_name(privacy::MASK_ENCODER))
        else {
            return failed("the privacy mask could not be set up".into());
        };
        privacy::install(
            &mask_point,
            hub.camera.privacy_masks.clone(),
            Arc::clone(&arrived.to_encoder),
        );
        privacy::configure_encoder(&encoder);
    } else if device {
        let encode_point = pipeline
            .by_name(local::ENCODE_POINT)
            .and_then(|element| element.static_pad("src"));
        let (Some(encode_point), Some(encoder)) =
            (encode_point, pipeline.by_name(privacy::MASK_ENCODER))
        else {
            return failed("the USB camera's encoder could not be set up".into());
        };
        local::count_pictures(&encode_point, Arc::clone(&arrived.to_encoder));
        privacy::configure_encoder(&encoder);
    }
    connect_sink(&pipeline, VIDEO_SINK, Media::Video, paced, hub, &arrived);
    connect_sink(&pipeline, AUDIO_SINK, Media::Audio, paced, hub, &arrived);
    match pipeline.by_name(SOURCE) {
        Some(rtsp) => {
            *lock(&hub.audio_label) = None;
            let hub = Arc::clone(hub);
            // Only the video and a sound track that can be kept as it is are
            // set up (no metadata or backchannel streams).
            rtsp.connect("select-stream", false, move |values| {
                let caps = values
                    .get(2)
                    .and_then(|value| value.get::<gstreamer::Caps>().ok());
                let Some(structure) = caps.as_ref().and_then(|caps| caps.structure(0)) else {
                    return Some(false.to_value());
                };
                if let Some(label) = crate::pipeline::audio::audio_from_rtp(structure) {
                    let mut known = lock(&hub.audio_label);
                    let first = !matches!(*known, Some(Some(_)));
                    if first {
                        *known = Some(Some(label.clone()));
                    }
                    return Some((first && crate::pipeline::audio::recordable(&label)).to_value());
                }
                let video = structure.get::<String>("media").ok().as_deref() == Some("video");
                Some(video.to_value())
            });
        }
        None => *lock(&hub.audio_label) = Some(None),
    }
    let outcome = stream(hub, &pipeline, &arrived, failures);
    let _ = pipeline.set_state(gstreamer::State::Null);
    let _ = pipeline.state(Some(gstreamer::ClockTime::from_seconds(5)));
    if let (Some(encoder), Outcome::Failed { reason, .. }) = (encoder, &outcome) {
        // Pictures were decoded (and masked), and nothing came out, or a USB
        // camera's encoder raised an error: the encoder does not work here.
        // The next attempt tries the next one.
        let raised = device && arrived.encoder_error.load(Ordering::Relaxed);
        if raised
            || (arrived.to_encoder.load(Ordering::Relaxed) > 0
                && arrived.units.load(Ordering::Relaxed) == 0)
        {
            let reason = crate::pipeline::sanitize_credentials(reason);
            if device {
                tracing::warn!(cam_id = %hub.camera.id, encoder, reason = %reason, "Encoder for the USB camera gave up");
            } else {
                tracing::warn!(cam_id = %hub.camera.id, encoder, reason = %reason, "Encoder for privacy masks gave up");
            }
            lock(&hub.failed_encoders).push(encoder);
        }
    }
    outcome
}

/// Note in `arrived` that `message` (an error) was raised by the
/// connection's encoder or inside it.
fn note_encoder_error(
    pipeline: &gstreamer::Pipeline,
    message: &gstreamer::Message,
    arrived: &Arrived,
) {
    if pipeline
        .by_name(privacy::MASK_ENCODER)
        .is_some_and(|encoder| crate::pipeline::decoder_health::raised_by(message, &encoder))
    {
        arrived.encoder_error.store(true, Ordering::Relaxed);
    }
}

fn stream(
    hub: &Arc<Hub>,
    pipeline: &gstreamer::Pipeline,
    arrived: &Arrived,
    failures: u32,
) -> Outcome {
    // "Delivered" is video that can be used: a connection that only ever
    // sent units without a keyframe counts towards "offline" like one that
    // sent nothing.
    let failed = |reason: String, keyframes: u64| Outcome::Failed {
        reason,
        delivered: keyframes > 0,
    };
    let device = local::is_device(&hub.camera);
    let Some(bus) = pipeline.bus() else {
        return failed("the camera connection has no bus".into(), 0);
    };
    if pipeline.set_state(gstreamer::State::Playing).is_err() {
        if device {
            // An encoder that cannot start says so on the bus.
            while let Some(message) = bus.pop_filtered(&[gstreamer::MessageType::Error]) {
                note_encoder_error(pipeline, &message, arrived);
            }
        }
        return failed("the camera connection would not start".into(), 0);
    }
    let mut progress = Progress::new(Instant::now(), hub.keyframe_timeout);
    // A masked camera: when its first picture was masked.
    let mut first_masked: Option<Instant> = None;
    loop {
        #[cfg(test)]
        while super::FREEZE_HUB_THREADS.load(Ordering::SeqCst) && !hub.closed.load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        hub.beat();
        if hub.try_close() {
            return Outcome::Closed;
        }
        let units = arrived.units.load(Ordering::Relaxed);
        let keyframes = arrived.keyframes.load(Ordering::Relaxed);
        if let Some(reason) = hub.take_reconnect() {
            // Asked for from outside (the recording watchdog): the camera
            // answered, so the next attempt follows at once.
            return Outcome::Failed {
                reason: format!("Reconnecting on request: {reason}"),
                delivered: true,
            };
        }
        if first_masked.is_none() && arrived.to_encoder.load(Ordering::Relaxed) > 0 {
            first_masked = Some(Instant::now());
        }
        if units == 0 && first_masked.is_some_and(|at| at.elapsed() >= privacy::ENCODER_TRIAL) {
            return failed(
                if device {
                    "The H.264 encoder for this USB camera gave no video"
                } else {
                    "The encoder for this camera's privacy masks gave no video"
                }
                .into(),
                0,
            );
        }
        if units != progress.units && progress.units == 0 {
            // The stream was described before its first picture.
            lock(&hub.audio_label).get_or_insert(None);
            hub.set_state(Phase::Streaming, 0, None, true);
        }
        if units == 0 {
            // Asked every time: a recording may have joined meanwhile.
            progress.first_limit = if only_watched(hub) {
                first_video_limit(failures)
            } else {
                NO_FRAME_TIMEOUT
            };
        }
        match progress.observe(units, keyframes, Instant::now()) {
            Some(Stall::NoVideo) => {
                if units == 0 && progress.first_limit < NO_FRAME_TIMEOUT {
                    tracing::info!(
                        cam_id = %hub.camera.id,
                        waited_secs = progress.first_limit.as_secs(),
                        "The camera accepted a connection and sent no video; connecting again"
                    );
                }
                return failed(
                    if units == 0 {
                        "No video received from camera".into()
                    } else {
                        "Video stopped arriving from camera".into()
                    },
                    keyframes,
                );
            }
            Some(Stall::NoKeyframe) => {
                return failed(
                    format!(
                        "No complete picture (keyframe) from camera for {} s: \
                         its video arrives but cannot be used",
                        hub.keyframe_timeout.as_secs()
                    ),
                    keyframes,
                );
            }
            None => {}
        }
        let Some(message) =
            bus.timed_pop(gstreamer::ClockTime::from_mseconds(POLL.as_millis() as u64))
        else {
            continue;
        };
        match message.view() {
            gstreamer::MessageView::Error(error) => {
                if device {
                    note_encoder_error(pipeline, &message, arrived);
                }
                return failed(
                    format!("{}: {}", error.error(), error.debug().unwrap_or_default()),
                    keyframes,
                );
            }
            // A file source ended, or the camera closed the stream.
            gstreamer::MessageView::Eos(_) => {
                return failed("Stream ended (EOS)".into(), keyframes)
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_without_keyframes_is_a_stalled_connection() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut progress = Progress::new(start, Duration::from_secs(60));
        // Keyframes every 2 s: healthy for as long as it lasts.
        for second in 1..=120 {
            assert_eq!(
                progress.observe(second * 10, second / 2, at(second)),
                None,
                "second {second}"
            );
        }
        // Units keep coming, 10 a second, never a keyframe again: failed
        // once the limit passed, not before.
        assert_eq!(progress.observe(1790, 60, at(179)), None);
        assert_eq!(progress.observe(1800, 60, at(180)), Some(Stall::NoKeyframe));
        // A keyframe clears it.
        assert_eq!(progress.observe(1810, 61, at(181)), None);
        // Nothing at all is the other failure, and it comes first.
        assert_eq!(progress.observe(1810, 61, at(200)), None);
        assert_eq!(progress.observe(1810, 61, at(201)), Some(Stall::NoVideo));
    }

    #[test]
    fn the_wait_for_the_first_picture_doubles_up_to_the_usual_limit() {
        let waits: Vec<u64> = (0..6).map(|n| first_video_limit(n).as_secs()).collect();
        assert_eq!(waits, [5, 10, 20, 20, 20, 20]);
        assert_eq!(first_video_limit(u32::MAX), NO_FRAME_TIMEOUT);
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut progress = Progress::new(start, Duration::from_secs(60));
        progress.first_limit = first_video_limit(0);
        assert_eq!(progress.observe(0, 0, at(4)), None);
        assert_eq!(progress.observe(0, 0, at(5)), Some(Stall::NoVideo));
        // Once video came, a pause in it gets the usual time.
        let mut progress = Progress::new(start, Duration::from_secs(60));
        progress.first_limit = first_video_limit(0);
        assert_eq!(progress.observe(1, 1, at(4)), None);
        assert_eq!(progress.observe(1, 1, at(23)), None);
        assert_eq!(progress.observe(1, 1, at(24)), Some(Stall::NoVideo));
    }

    /// An RTSP camera that accepts everything and sends no video on its first
    /// `silent` connections; and how many it was asked to play.
    fn silent_camera(silent: usize) -> (CameraConfig, Arc<AtomicU64>) {
        use std::io::{BufRead, BufReader, Write};
        const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=cam\r\nt=0 0\r\n\
            m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
            a=fmtp:96 packetization-mode=1\r\na=control:trackID=1\r\n";
        // A 128x96 picture: its parameter sets and the start of a slice.
        const NALS: [&[u8]; 3] = [
            &[0x67, 0x42, 0x00, 0x0a, 0xf8, 0x41, 0xa2],
            &[0x68, 0xce, 0x38, 0x80],
            &[0x65, 0x88, 0x84, 0x21, 0xa0, 0x11, 0x22, 0x33, 0x44, 0x80],
        ];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let plays = Arc::new(AtomicU64::new(0));
        let played = Arc::clone(&plays);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let played = Arc::clone(&played);
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().unwrap();
                    let mut lines = BufReader::new(stream).lines();
                    loop {
                        let mut request = Vec::new();
                        loop {
                            match lines.next() {
                                Some(Ok(line)) if line.is_empty() => break,
                                Some(Ok(line)) => request.push(line),
                                _ => return,
                            }
                        }
                        let Some(first) = request.first() else {
                            continue;
                        };
                        let method = first.split(' ').next().unwrap_or("");
                        let cseq = request
                            .iter()
                            .find_map(|line| line.strip_prefix("CSeq:"))
                            .unwrap_or("0")
                            .trim();
                        let rest = match method {
                            "DESCRIBE" => format!(
                                "Content-Base: rtsp://127.0.0.1:{port}/cam/\r\n\
                                 Content-Type: application/sdp\r\n\
                                 Content-Length: {}\r\n\r\n{SDP}",
                                SDP.len()
                            ),
                            "SETUP" => "Session: 7\r\n\
                                 Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
                                .into(),
                            "OPTIONS" => {
                                "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n\r\n".into()
                            }
                            _ => "Session: 7\r\n\r\n".to_owned(),
                        };
                        let reply = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{rest}");
                        if writer.write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                        if method != "PLAY" || played.fetch_add(1, Ordering::SeqCst) < silent as u64
                        {
                            continue;
                        }
                        let mut seq = 0u16;
                        for picture in 0u32.. {
                            for (index, nal) in NALS.iter().enumerate() {
                                let last = if index == NALS.len() - 1 { 0x80 } else { 0 };
                                let mut packet = vec![b'$', 0, 0, 12 + nal.len() as u8];
                                packet.extend([0x80, 96 | last]);
                                packet.extend(seq.to_be_bytes());
                                packet.extend((picture * 3600).to_be_bytes());
                                packet.extend([0, 0, 0, 1]);
                                packet.extend(*nal);
                                seq = seq.wrapping_add(1);
                                if writer.write_all(&packet).is_err() {
                                    return;
                                }
                            }
                            std::thread::sleep(Duration::from_millis(40));
                        }
                    }
                });
            }
        });
        let mut camera = CameraConfig::new("Cam", format!("rtsp://127.0.0.1:{port}/cam"));
        camera.transport = Transport::Tcp;
        (camera, plays)
    }

    #[test]
    fn a_silent_camera_that_is_only_watched_is_asked_again_soon() {
        use crate::streams::{StreamHubs, SubscriberPolicy};
        let _ = gstreamer::init();
        let (camera, plays) = silent_camera(1);
        let hubs = StreamHubs::default();
        let asked = Instant::now();
        let view = hubs
            .subscribe(&camera, SubscriberPolicy::live_video(), None)
            .unwrap();
        let streaming = hub_state(&view, Duration::from_secs(12), |state| {
            state.phase == Phase::Streaming
        });
        assert!(streaming.is_some(), "the second connection has video");
        assert!(asked.elapsed() >= FIRST_VIDEO, "the first got its time");
        assert_eq!(plays.load(Ordering::SeqCst), 2);
        hubs.shutdown();
    }

    #[test]
    fn a_recorded_camera_keeps_its_whole_time_to_send_a_first_picture() {
        use crate::streams::{StreamHubs, SubscriberPolicy};
        let _ = gstreamer::init();
        let (camera, plays) = silent_camera(1);
        let hubs = StreamHubs::default();
        let _view = hubs
            .subscribe(&camera, SubscriberPolicy::live_video(), None)
            .unwrap();
        // Joins the connection the view opened.
        let recording = hubs
            .subscribe(&camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        let failed = hub_state(&recording, FIRST_VIDEO + Duration::from_secs(4), |state| {
            state.phase == Phase::Retrying
        });
        assert!(failed.is_none(), "given up early: {failed:?}");
        assert_eq!(plays.load(Ordering::SeqCst), 1);
        hubs.shutdown();
    }

    /// Wait for `hub`'s state to satisfy `wanted`.
    fn hub_state(
        subscription: &crate::streams::Subscription,
        within: Duration,
        wanted: impl Fn(&crate::streams::HubState) -> bool,
    ) -> Option<crate::streams::HubState> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            let state = subscription.state();
            if wanted(&state) {
                return Some(state);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// A real stream whose keyframes stop: video keeps arriving, no keyframe
    /// among it. The connection fails with the reason (and is
    /// opened again) instead of reading "streaming" for ever.
    #[test]
    fn a_camera_whose_keyframes_stop_is_reconnected() {
        use crate::streams::{Delivery, StreamHubs, SubscriberPolicy};
        // 8 s of video with one keyframe, at the camera's pace.
        let camera = crate::streams::testing::CameraFile::one_keyframe(200);
        let hubs = StreamHubs::default().with_keyframe_timeout(Duration::from_secs(2));
        let subscription = hubs
            .subscribe(&camera.camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        let streaming = hub_state(&subscription, Duration::from_secs(5), |state| {
            state.phase == Phase::Streaming
        });
        assert!(streaming.is_some(), "the camera sends video");
        let failed = hub_state(&subscription, Duration::from_secs(6), |state| {
            state.phase == Phase::Retrying
        })
        .expect("a connection without keyframes fails");
        let reason = failed.reason.unwrap_or_default();
        assert!(
            reason.contains("No complete picture (keyframe)"),
            "{reason}"
        );
        assert!(failed.delivered, "it had sent a keyframe before");
        // Every subscriber learns that what follows is a new stream.
        let mut told = false;
        while let Some(delivery) = subscription.recv(Duration::from_millis(100)) {
            told |= matches!(delivery, Delivery::Discontinuity { .. });
        }
        assert!(told, "subscribers are told the connection was lost");
        hubs.shutdown();
    }

    /// A hub whose thread hangs (or died) was never closed: its subscribers
    /// waited for ever, and every new one was handed the same dead hub.
    #[test]
    fn a_connection_whose_thread_stopped_running_is_replaced() {
        use crate::streams::{Delivery, StreamHubs, SubscriberPolicy};
        let camera = crate::streams::testing::CameraFile::new(500);
        let hubs = StreamHubs::default().with_hung_after(Duration::from_millis(500));
        let old = hubs
            .subscribe(&camera.camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        assert!(hub_state(&old, Duration::from_secs(5), |state| {
            state.phase == Phase::Streaming
        })
        .is_some());
        crate::streams::FREEZE_HUB_THREADS.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(900));
        let new = hubs.subscribe(&camera.camera, SubscriberPolicy::recorder(), None);
        crate::streams::FREEZE_HUB_THREADS.store(false, Ordering::SeqCst);
        let new = new.unwrap();
        // The old hub's subscribers are let go; the new one streams.
        assert_eq!(old.state().phase, Phase::Closed);
        assert_eq!(hubs.open_count(), 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut units = 0;
        while units == 0 && Instant::now() < deadline {
            if let Some(Delivery::Unit { .. }) = new.recv(Duration::from_millis(100)) {
                units += 1;
            }
        }
        assert!(units > 0, "the new connection delivers video");
        hubs.shutdown();
    }

    #[test]
    fn a_connection_is_opened_again_on_request() {
        use crate::streams::{StreamHubs, SubscriberPolicy};
        let camera = crate::streams::testing::CameraFile::new(250);
        let hubs = StreamHubs::default();
        assert!(
            !hubs.reconnect(&camera.camera, "nothing open"),
            "asking opens nothing"
        );
        let subscription = hubs
            .subscribe(&camera.camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        assert!(hub_state(&subscription, Duration::from_secs(5), |state| {
            state.phase == Phase::Streaming
        })
        .is_some());
        assert!(hubs.reconnect(&camera.camera, "the recording is not being written"));
        let retried = hub_state(&subscription, Duration::from_secs(3), |state| {
            state.phase == Phase::Retrying
        })
        .expect("the connection is dropped");
        assert_eq!(
            retried.reason.as_deref(),
            Some("Reconnecting on request: the recording is not being written")
        );
        assert!(
            hub_state(&subscription, Duration::from_secs(5), |state| {
                state.phase == Phase::Streaming
            })
            .is_some(),
            "and opened again at once"
        );
        hubs.shutdown();
    }

    #[test]
    fn a_stream_that_never_sent_a_keyframe_stalls_too() {
        let start = Instant::now();
        let mut progress = Progress::new(start, Duration::from_secs(60));
        assert_eq!(
            progress.observe(590, 0, start + Duration::from_secs(59)),
            None
        );
        assert_eq!(
            progress.observe(600, 0, start + Duration::from_secs(60)),
            Some(Stall::NoKeyframe)
        );
    }

    #[test]
    fn rtsp_sources_receive_and_parse_only() {
        let mut camera = CameraConfig::new("Cam", "rtsp://example/main");
        camera.username = Some("admin".into());
        camera.password_b64 = Some("cGFzcw==".into());
        let (description, paced) = description(&camera).unwrap();
        assert!(!paced);
        assert!(description.contains("location=\"rtsp://admin:pass@example/main\""));
        assert!(description.contains(
            "hub_src. ! application/x-rtp,media=video,encoding-name=H264 ! rtph264depay ! h264parse ! hub_video_in."
        ));
        assert!(description.contains(
            "hub_src. ! application/x-rtp,media=video,encoding-name=H265 ! rtph265depay ! h265parse ! hub_video_in."
        ));
        assert!(description
            .contains("hub_src. ! application/x-rtp,media=video ! parsebin ! hub_video_in."));
        assert!(description.contains("funnel name=hub_video_in ! appsink name=hub_video"));
        assert!(description.contains(
            "hub_src. ! application/x-rtp,media=audio ! parsebin ! appsink name=hub_audio"
        ));
        let elements: Vec<&str> = description
            .split('!')
            .filter_map(|link| link.split_whitespace().next())
            // Caps (`application/x-rtp,…,encoding-name=H264`) are not elements.
            .filter(|e| !e.contains('/'))
            .collect();
        assert!(
            elements
                .iter()
                .all(|e| !e.contains("dec") && !e.contains("enc") && !e.contains("convert")),
            "nothing decodes or encodes: {elements:?}"
        );
    }

    /// An RTSP camera's H.264 and H.265 reach the video appsink in the form
    /// Matroska stores (`avc` / `hvc1` with codec data), through the named
    /// parsers and the funnel the RTSP description uses.
    #[test]
    fn named_parsers_hand_the_appsink_what_matroska_stores() {
        gstreamer::init().unwrap();
        for (encoder, payloader, name, depay, parser, form) in [
            (
                "x264enc tune=zerolatency",
                "rtph264pay",
                "H264",
                "rtph264depay",
                "h264parse",
                "avc",
            ),
            (
                "x265enc tune=zerolatency",
                "rtph265pay",
                "H265",
                "rtph265depay",
                "h265parse",
                "hvc1",
            ),
        ] {
            let element = encoder.split_whitespace().next().unwrap_or_default();
            if gstreamer::ElementFactory::find(element).is_none() {
                eprintln!("skipping {name}: {element} is not installed");
                continue;
            }
            let pipeline = builder::build(&format!(
                "videotestsrc num-buffers=10 ! video/x-raw,width=64,height=48 ! {encoder} ! \
                 video/x-h264,stream-format=byte-stream;video/x-h265,stream-format=byte-stream ! {payloader} ! \
                 application/x-rtp,media=video,encoding-name={name} ! {depay} ! {parser} ! {VIDEO_IN}. \
                 funnel name={VIDEO_IN} ! appsink name={VIDEO_SINK} sync=false"
            ))
            .unwrap();
            let sink = pipeline
                .by_name(VIDEO_SINK)
                .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
                .unwrap();
            configure_sink(&sink, Media::Video, false);
            pipeline.set_state(gstreamer::State::Playing).unwrap();
            let sample = sink.try_pull_sample(gstreamer::ClockTime::from_seconds(10));
            pipeline.set_state(gstreamer::State::Null).unwrap();
            let caps = sample
                .and_then(|s| s.caps_owned())
                .expect("a unit reached the appsink");
            let structure = caps.structure(0).unwrap();
            assert_eq!(
                structure.get::<&str>("stream-format").unwrap(),
                form,
                "{name}: {caps}"
            );
            assert!(structure.has_field("codec_data"), "{name}: {caps}");
        }
    }

    /// A camera without sound: its sound branch never gets a buffer, and
    /// video must flow all the same.
    #[test]
    fn a_camera_without_sound_still_streams_video() {
        gstreamer::init().unwrap();
        let pipeline = builder::build(&format!(
            "videotestsrc is-live=true ! video/x-raw,width=64,height=48,framerate=30/1 ! \
             jpegenc ! jpegparse ! appsink name={VIDEO_SINK} \
             appsrc name=silent ! appsink name={AUDIO_SINK}"
        ))
        .unwrap();
        let sink = |name: &str| {
            pipeline
                .by_name(name)
                .unwrap()
                .downcast::<gstreamer_app::AppSink>()
                .unwrap()
        };
        let (video, audio) = (sink(VIDEO_SINK), sink(AUDIO_SINK));
        configure_sink(&video, Media::Video, false);
        configure_sink(&audio, Media::Audio, false);
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let samples = (0..3)
            .filter(|_| {
                video
                    .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
                    .is_some()
            })
            .count();
        pipeline.set_state(gstreamer::State::Null).unwrap();
        assert_eq!(samples, 3, "video arrives although no sound ever does");
    }

    /// A USB camera's connection reads its device (Linux V4L2, Windows Media
    /// Foundation) and encodes its pictures before the shared video sink;
    /// without an encoder there is nothing to share (see the test below).
    #[test]
    fn usb_cameras_are_read_from_their_device_and_encoded() {
        let chain = |factory| privacy::encoder_chain(factory);
        let tail = |factory| local::video_tail(&chain(factory), VIDEO_SINK);
        let linux = CameraConfig::new("USB", "/dev/video0");
        assert_eq!(
            device_description(&linux, &chain("vah264enc"), None),
            Some((
                format!("v4l2src device=\"/dev/video0\" ! {}", tail("vah264enc")),
                false
            ))
        );
        let windows = CameraConfig::new("USB", crate::pipeline::capture::tests::mf_address());
        let (pipeline, paced) = device_description(&windows, &chain("mfh264enc"), None).unwrap();
        assert!(!paced, "a device is live");
        assert_eq!(
            pipeline,
            format!(
                "mfvideosrc device-path=\"{}\" ! {}",
                gst_quote(crate::pipeline::capture::tests::MF_PATH),
                tail("mfh264enc")
            )
        );
        assert!(pipeline.contains(
            "decodebin ! queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! \
             videoconvert name=hub_encode_in ! mfh264enc name=hub_mask_enc ! \
             h264parse config-interval=-1 ! appsink name=hub_video"
        ));
        // A test stands in for the device; other sources have no such pipeline.
        assert!(device_description(
            &linux,
            &chain("nvh264enc"),
            Some("videotestsrc is-live=true")
        )
        .unwrap()
        .0
        .starts_with("videotestsrc is-live=true ! decodebin ! "));
        for other in [
            "rtsp://cam/main",
            "http://cam/video.mjpg",
            "/videos/clip.mkv",
        ] {
            assert!(
                device_description(&CameraConfig::new("Cam", other), &chain("vah264enc"), None)
                    .is_none(),
                "{other}"
            );
        }
    }

    #[test]
    fn files_are_paced_and_devices_are_not_shared() {
        let file = std::env::temp_dir().join(format!("nw-hub-{}.mp4", uuid::Uuid::new_v4()));
        std::fs::write(&file, b"x").unwrap();
        let paced = description(&CameraConfig::new("Cam", file.to_str().unwrap()));
        std::fs::remove_file(&file).unwrap();
        assert!(paced.unwrap().1);
        assert!(description(&CameraConfig::new("Cam", "/dev/video0")).is_none());
        assert!(description(&CameraConfig::new(
            "Cam",
            crate::pipeline::capture::tests::mf_address()
        ))
        .is_none());
        let mjpeg = description(&CameraConfig::new("Cam", "http://cam/video.mjpg")).unwrap();
        assert!(mjpeg.0.contains("multipartdemux ! jpegparse ! appsink"));
    }
}
