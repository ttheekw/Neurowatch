//! Per-camera restreaming: a camera stream's compressed units, as the
//! shared camera connection ([`crate::streams`]) receives them, sent on as
//! RTP without re-encoding.
//!
//! - The relay subscribes to the camera's stream only while a player
//!   watches (or just described it), and never opens a connection of its
//!   own to the camera: [`AppState::subscribe_stream`] shares the one the
//!   recorder and the live views use.
//! - The subscription is bounded and droppable
//!   ([`SubscriberPolicy::restream`]): a relay that falls behind skips to the
//!   next keyframe; the hub never waits for it, so recording and live
//!   viewing never notice it.
//! - Units are read on a thread of the relay's own (the hub's queue blocks
//!   while it waits), turned into Annex-B ([`AnnexB`]), packetized once and
//!   handed to every player through the source's [`Fanout`].
//! - H.264 and H.265 video; AAC and G.711 sound when the camera sends it.
//!   Anything else is left out (video: the stream is refused).
//! - Every failure ends this relay only (its players reconnect); nothing
//!   here can stop a camera's other subscribers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use nw_core::camera::{CameraConfig, SUB_STREAM};
use nw_core::encoded::VideoCodec;
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::streams::annexb::AnnexB;
use crate::streams::{
    Delivery, Media, Phase, SharedUnit, StreamHubs, SubscriberPolicy, Subscription, Unit,
};

use super::rtp::{nal_units, ntp_from_unix_us, Packetizer, Timeline};
use super::server::{Directory, Found};
use super::source::{
    random_u32, Batch, Codec, Fanout, MediaSource, StreamDescription, Track, DESCRIBE_LINGER,
    DESCRIBE_TIMEOUT, LINGER,
};
use super::urls::{camera_slugs, resolve, Target};

/// How long the relay's thread waits for a unit before looking around.
const POLL: Duration = Duration::from_millis(200);
/// How long after the first keyframe the relay waits for the camera's sound
/// before describing the stream without it.
const AUDIO_WAIT: Duration = Duration::from_secs(2);
/// How often each track gets an RTCP sender report.
const REPORT_EVERY: Duration = Duration::from_secs(5);
/// Most units held while the stream is being described.
const MAX_PENDING_UNITS: usize = 600;
/// How often a running relay checks that its camera is still configured
/// as it was.
const WATCH_EVERY: Duration = Duration::from_secs(2);
const VIDEO_PT: u8 = 96;
const AUDIO_PT: u8 = 97;

/// Where the relays find cameras and subscribe to their streams.
pub trait CameraSource: Send + Sync {
    /// The cameras running now (configuration order).
    fn cameras(&self) -> BoxFuture<'_, Vec<CameraConfig>>;
    /// Subscribe to `camera_id`'s `stream` through its shared connection.
    fn open<'a>(
        &'a self,
        camera_id: &'a str,
        stream: &'static str,
    ) -> BoxFuture<'a, Result<Subscription, String>>;
}

/// Whether the stream of `camera` at `url` has compressed video to restream
/// without taking anything from anyone: the camera sends it, or it is a USB
/// camera that is being recorded, whose shared connection encodes it (as
/// `cloud::live_publish` decides for browser viewing). Subscribing to one
/// that is not recorded would take its device from the video wall and start
/// an encoder.
pub(crate) fn forwards(streams: &StreamHubs, camera: &CameraConfig, url: &str) -> bool {
    crate::pipeline::encoded::forwardable(url)
        || (url == camera.url && streams.encodes_capture(camera))
}

/// Why the stream at `url`, which [`forwards`] refused, is not offered.
pub(crate) fn not_forwarded(url: &str) -> &'static str {
    if crate::pipeline::capture::capture_device(url).is_some() {
        "Not available: a USB camera can be restreamed only while it is being recorded"
    } else {
        "Not available: this camera sends no H.264 or H.265 video"
    }
}

/// The application's cameras and shared connections.
pub struct AppCameras {
    state: Arc<RwLock<AppState>>,
}

impl AppCameras {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }
}

impl CameraSource for AppCameras {
    fn cameras(&self) -> BoxFuture<'_, Vec<CameraConfig>> {
        Box::pin(async move { self.state.read().await.config.cameras.clone() })
    }

    fn open<'a>(
        &'a self,
        camera_id: &'a str,
        stream: &'static str,
    ) -> BoxFuture<'a, Result<Subscription, String>> {
        Box::pin(async move {
            let state = self.state.read().await;
            if let Some(camera) = state.config.cameras.iter().find(|c| c.id == camera_id) {
                if let Some(url) = camera.stream_url(stream) {
                    if !forwards(&state.streams, camera, &url) {
                        return Err(not_forwarded(&url).to_owned());
                    }
                }
            }
            state.subscribe_stream(camera_id, stream, SubscriberPolicy::restream())
        })
    }
}

/// What a relay's connection depends on: the stream's address and the
/// camera's login. Never logged or shown.
#[derive(Clone, PartialEq, Eq)]
struct Fingerprint {
    url: Option<String>,
    username: Option<String>,
    password_b64: Option<String>,
}

fn fingerprint(cameras: &[CameraConfig], camera_id: &str, stream: &str) -> Option<Fingerprint> {
    let camera = cameras.iter().find(|camera| camera.id == camera_id)?;
    Some(Fingerprint {
        url: camera.stream_url(stream),
        username: camera.username.clone(),
        password_b64: camera.password_b64.clone(),
    })
}

/// One camera stream's relay: a [`MediaSource`] the server can stream.
pub struct CameraRelay {
    camera_id: String,
    stream: &'static str,
    cameras: Arc<dyn CameraSource>,
    fanout: Arc<Fanout>,
    describe_linger: Duration,
    /// Set when the camera was removed or changed: the running relay ends.
    cancel: Arc<AtomicBool>,
}

impl CameraRelay {
    /// Start the relay's thread and its watcher for `subscription`.
    fn spawn(&self, subscription: Subscription, opened_as: Fingerprint) {
        self.cancel.store(false, Ordering::SeqCst);
        let fanout = Arc::clone(&self.fanout);
        let cancel = Arc::clone(&self.cancel);
        let camera_id = self.camera_id.clone();
        let stream = self.stream;
        let spawned = std::thread::Builder::new()
            .name("restream-relay".into())
            .spawn(move || run(subscription, fanout, cancel, &camera_id, stream));
        if let Err(error) = spawned {
            self.fanout
                .finish(Some(format!("could not start the relay: {error}")));
            return;
        }
        let watch = Watch {
            cameras: Arc::clone(&self.cameras),
            fanout: Arc::clone(&self.fanout),
            cancel: Arc::clone(&self.cancel),
            camera_id: self.camera_id.clone(),
            stream: self.stream,
            opened_as,
        };
        tokio::spawn(watch.run());
    }
}

impl MediaSource for CameraRelay {
    fn describe(&self) -> BoxFuture<'_, Result<Arc<StreamDescription>, String>> {
        Box::pin(async move {
            self.fanout.hold(self.describe_linger);
            if self.fanout.start() {
                let cameras = self.cameras.cameras().await;
                match fingerprint(&cameras, &self.camera_id, self.stream) {
                    None => self.fanout.finish(Some("Camera not found".into())),
                    Some(opened_as) => {
                        match self.cameras.open(&self.camera_id, self.stream).await {
                            Ok(subscription) => self.spawn(subscription, opened_as),
                            Err(error) => self.fanout.finish(Some(error)),
                        }
                    }
                }
            }
            self.fanout.wait_described(DESCRIBE_TIMEOUT).await
        })
    }

    fn fanout(&self) -> &Arc<Fanout> {
        &self.fanout
    }
}

/// Ends a running relay whose camera was removed, or whose stream address
/// or login changed (it would otherwise keep a stale connection open).
/// Runs only while the relay does.
struct Watch {
    cameras: Arc<dyn CameraSource>,
    fanout: Arc<Fanout>,
    cancel: Arc<AtomicBool>,
    camera_id: String,
    stream: &'static str,
    opened_as: Fingerprint,
}

impl Watch {
    async fn run(self) {
        loop {
            tokio::time::sleep(WATCH_EVERY).await;
            if !self.fanout.running() || self.cancel.load(Ordering::SeqCst) {
                return;
            }
            let cameras = self.cameras.cameras().await;
            if fingerprint(&cameras, &self.camera_id, self.stream).as_ref() != Some(&self.opened_as)
            {
                self.cancel.store(true, Ordering::SeqCst);
                return;
            }
        }
    }
}

/// The relay's thread: read, packetize, fan out, until nobody wants it.
fn run(
    subscription: Subscription,
    fanout: Arc<Fanout>,
    cancel: Arc<AtomicBool>,
    camera_id: &str,
    stream: &str,
) {
    tracing::info!(cam_id = %camera_id, stream, "Restreaming relay started");
    let mut relay = Relay::new(Arc::clone(&fanout));
    let ended = loop {
        if fanout.finish_if_unwanted() {
            break None;
        }
        if cancel.load(Ordering::SeqCst) {
            break Some(Some("the camera was removed or changed".to_owned()));
        }
        let step = match subscription.recv(POLL) {
            Some(delivery) => relay.on_delivery(delivery, Instant::now()),
            None if subscription.state().phase == Phase::Closed => {
                Step::Stop(Some("the camera stream closed".into()))
            }
            None => Step::Go,
        };
        if let Step::Stop(reason) = step {
            break Some(reason);
        }
        let audio_expected = subscription.audio_label().map(|label| label.is_some());
        relay.poll(Instant::now(), audio_expected);
    };
    drop(subscription);
    match ended {
        // Stopped for want of players: `finish_if_unwanted` already did.
        None => {
            tracing::info!(cam_id = %camera_id, stream, "Restreaming relay stopped (no players)")
        }
        Some(reason) => {
            tracing::info!(
                cam_id = %camera_id,
                stream,
                reason = reason.as_deref().unwrap_or("the stream changed"),
                "Restreaming relay stopped"
            );
            fanout.finish(reason);
        }
    }
}

/// What the relay does after a unit.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Go,
    /// End the relay; `Some`: why it cannot go on, `None`: the stream
    /// changed codec (players describe it again).
    Stop(Option<String>),
}

/// How a camera's sound is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioFormat {
    codec: Codec,
    /// AAC in ADTS frames (their headers are taken off).
    adts: bool,
}

/// AAC sampling rates by index (ISO 14496-3).
const AAC_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// An ADTS header: (header length, frame length, profile, rate index,
/// channels).
fn adts_header(data: &[u8]) -> Option<(usize, usize, u8, u8, u8)> {
    let (&b0, &b1, &b2, &b3, &b4, &b5) = (
        data.first()?,
        data.get(1)?,
        data.get(2)?,
        data.get(3)?,
        data.get(4)?,
        data.get(5)?,
    );
    if b0 != 0xff || b1 & 0xf0 != 0xf0 {
        return None;
    }
    let header = if b1 & 0x01 == 1 { 7 } else { 9 };
    let profile = b2 >> 6;
    let rate_index = (b2 >> 2) & 0x0f;
    let channels = ((b2 & 0x01) << 2) | (b3 >> 6);
    let frame = (usize::from(b3 & 0x03) << 11) | (usize::from(b4) << 3) | (usize::from(b5) >> 5);
    (frame > header).then_some((header, frame, profile, rate_index, channels))
}

/// The AudioSpecificConfig, rate and channels of ADTS data.
fn adts_config(data: &[u8]) -> Option<(Vec<u8>, u32, u8)> {
    let (_, _, profile, rate_index, channels) = adts_header(data)?;
    let rate = *AAC_RATES.get(usize::from(rate_index))?;
    let object = profile + 1;
    let config = vec![
        (object << 3) | (rate_index >> 1),
        ((rate_index & 0x01) << 7) | (channels << 3),
    ];
    Some((config, rate, channels.max(1)))
}

/// The raw AAC frames of ADTS data.
fn adts_frames(data: &[u8]) -> Vec<&[u8]> {
    let mut frames = Vec::new();
    let mut rest = data;
    while let Some((header, length, ..)) = adts_header(rest) {
        let (Some(frame), Some(after)) = (rest.get(header..length), rest.get(length..)) else {
            break;
        };
        frames.push(frame);
        rest = after;
    }
    frames
}

/// The rate of an AudioSpecificConfig (its 4-bit index form).
fn config_rate(config: &[u8]) -> Option<u32> {
    let index = ((config.first()? & 0x07) << 1) | (config.get(1)? >> 7);
    AAC_RATES.get(usize::from(index)).copied()
}

/// How sound with `caps` is sent, if it can be (AAC, G.711).
fn audio_format(caps: &gstreamer::CapsRef, first: &[u8]) -> Option<AudioFormat> {
    let structure = caps.structure(0)?;
    let rate = structure
        .get::<i32>("rate")
        .ok()
        .and_then(|rate| u32::try_from(rate).ok())
        .filter(|rate| *rate > 0);
    let channels = structure
        .get::<i32>("channels")
        .ok()
        .and_then(|channels| u8::try_from(channels).ok())
        .filter(|channels| *channels > 0)
        .unwrap_or(1);
    match structure.name().as_str() {
        "audio/x-mulaw" => Some(AudioFormat {
            codec: Codec::Pcmu {
                rate: rate.unwrap_or(8000),
                channels,
            },
            adts: false,
        }),
        "audio/x-alaw" => Some(AudioFormat {
            codec: Codec::Pcma {
                rate: rate.unwrap_or(8000),
                channels,
            },
            adts: false,
        }),
        "audio/mpeg" => {
            let version = structure.get::<i32>("mpegversion").ok()?;
            if version != 2 && version != 4 {
                return None;
            }
            let format = structure.get::<String>("stream-format").unwrap_or_default();
            if format == "adts" {
                let (config, adts_rate, adts_channels) = adts_config(first)?;
                return Some(AudioFormat {
                    codec: Codec::Aac {
                        config,
                        rate: adts_rate,
                        channels: adts_channels,
                    },
                    adts: true,
                });
            }
            let config = structure
                .get::<gstreamer::Buffer>("codec_data")
                .ok()
                .and_then(|buffer| buffer.map_readable().ok().map(|map| map.to_vec()))
                .filter(|config| config.len() >= 2)?;
            let rate = rate.or_else(|| config_rate(&config))?;
            Some(AudioFormat {
                codec: Codec::Aac {
                    config,
                    rate,
                    channels,
                },
                adts: false,
            })
        }
        _ => None,
    }
}

/// The payload type of a sound track: the static one of 8 kHz mono G.711.
fn audio_payload_type(codec: &Codec) -> u8 {
    match codec {
        Codec::Pcmu {
            rate: 8000,
            channels: 1,
        } => 0,
        Codec::Pcma {
            rate: 8000,
            channels: 1,
        } => 8,
        _ => AUDIO_PT,
    }
}

/// Whether `nal` is a parameter set of `codec`.
fn is_parameter_set(codec: VideoCodec, nal: &[u8]) -> bool {
    let Some(&first) = nal.first() else {
        return false;
    };
    match codec {
        VideoCodec::H264 => matches!(first & 0x1f, 7 | 8),
        VideoCodec::H265 => matches!((first >> 1) & 0x3f, 32..=34),
    }
}

struct VideoOut {
    caps: gstreamer::Caps,
    annexb: AnnexB,
    packetizer: Packetizer,
    timeline: Timeline,
    /// The last frame's arrival (µs since the Unix epoch) and timestamp.
    report: Option<(i64, u32)>,
}

struct AudioOut {
    format: AudioFormat,
    packetizer: Packetizer,
    timeline: Timeline,
    report: Option<(i64, u32)>,
}

/// A unit's bytes, if they can be read.
fn bytes_of(unit: &SharedUnit) -> Option<Vec<u8>> {
    unit.buffer.map_readable().ok().map(|map| map.to_vec())
}

/// A unit's time in ns: its timestamp, else when it arrived.
fn time_of(unit: &SharedUnit) -> u64 {
    unit.time_ns().unwrap_or_else(|| {
        u64::try_from(unit.arrived_us)
            .unwrap_or(0)
            .saturating_mul(1000)
    })
}

/// One relay's packetizing, apart from its thread (so it is tested
/// without one).
struct Relay {
    fanout: Arc<Fanout>,
    video: Option<VideoOut>,
    /// The sound seen before the stream was described.
    audio_seen: Option<AudioFormat>,
    /// The sound track, once described with one.
    audio: Option<AudioOut>,
    described: Option<VideoCodec>,
    first_keyframe: Option<Instant>,
    /// Units from the first keyframe on, while the stream is described.
    pending: Vec<SharedUnit>,
    last_report: Option<Instant>,
}

impl Relay {
    fn new(fanout: Arc<Fanout>) -> Self {
        Self {
            fanout,
            video: None,
            audio_seen: None,
            audio: None,
            described: None,
            first_keyframe: None,
            pending: Vec::new(),
            last_report: None,
        }
    }

    fn on_delivery(&mut self, delivery: Delivery<SharedUnit>, now: Instant) -> Step {
        match delivery {
            Delivery::Discontinuity { .. } => {
                if let Some(video) = self.video.as_mut() {
                    video.timeline.discontinuity();
                }
                if let Some(audio) = self.audio.as_mut() {
                    audio.timeline.discontinuity();
                }
                Step::Go
            }
            Delivery::Unit { unit, .. } => {
                if self.described.is_some() {
                    self.deliver(&unit)
                } else {
                    self.hold(unit, now)
                }
            }
        }
    }

    /// Before the stream is described: learn its formats, keep its units
    /// from the first keyframe on.
    fn hold(&mut self, unit: SharedUnit, now: Instant) -> Step {
        match unit.media {
            Media::Video => {
                if self
                    .video
                    .as_ref()
                    .is_none_or(|video| video.caps != unit.caps)
                {
                    let annexb = match AnnexB::from_caps(&unit.caps) {
                        Ok(annexb) => annexb,
                        Err(name) => {
                            return Step::Stop(Some(format!(
                                "the camera's video ({name}) is not H.264 or H.265"
                            )))
                        }
                    };
                    let payload = match annexb.codec {
                        VideoCodec::H264 => super::rtp::Payload::H264,
                        VideoCodec::H265 => super::rtp::Payload::H265,
                    };
                    match self.video.as_mut() {
                        Some(video) => {
                            video.caps = unit.caps.clone();
                            video.annexb = annexb;
                            video.packetizer = Packetizer::new(
                                payload,
                                VIDEO_PT,
                                video.packetizer.ssrc(),
                                video.packetizer.next_seq(),
                            );
                        }
                        None => {
                            self.video = Some(VideoOut {
                                caps: unit.caps.clone(),
                                annexb,
                                packetizer: Packetizer::new(
                                    payload,
                                    VIDEO_PT,
                                    random_u32(),
                                    random_u32() as u16,
                                ),
                                timeline: Timeline::new(90_000, random_u32()),
                                report: None,
                            });
                        }
                    }
                    // Units of other caps are of no use for this description.
                    self.pending.clear();
                    self.first_keyframe = None;
                }
                if self.pending.is_empty() && !unit.keyframe() {
                    return Step::Go;
                }
                if self.first_keyframe.is_none() {
                    self.first_keyframe = Some(now);
                }
            }
            Media::Audio => {
                if self.audio_seen.is_none() {
                    if let Some(bytes) = bytes_of(&unit) {
                        self.audio_seen = audio_format(&unit.caps, &bytes);
                    }
                }
                if self.pending.is_empty() {
                    return Step::Go;
                }
            }
        }
        self.pending.push(unit);
        if self.pending.len() >= MAX_PENDING_UNITS {
            return self.describe();
        }
        Step::Go
    }

    /// Look around: describe the stream once its sound is known (or not
    /// coming), send sender reports.
    fn poll(&mut self, now: Instant, audio_expected: Option<bool>) {
        if self.described.is_none() {
            let Some(first) = self.first_keyframe else {
                return;
            };
            let audio_known = self.audio_seen.is_some()
                || audio_expected == Some(false)
                || now.saturating_duration_since(first) >= AUDIO_WAIT;
            if audio_known {
                // A unit that cannot be sent only ends the relay on the
                // next delivery; nothing to do with it here.
                let _ = self.describe();
            }
            return;
        }
        if self
            .last_report
            .is_some_and(|last| now.saturating_duration_since(last) < REPORT_EVERY)
        {
            return;
        }
        self.last_report = Some(now);
        if let Some(video) = &self.video {
            if let Some((arrived, ts)) = video.report {
                self.fanout.send(Batch::rtcp(
                    0,
                    video
                        .packetizer
                        .sender_report(ntp_from_unix_us(arrived), ts),
                ));
            }
        }
        if let Some(audio) = &self.audio {
            if let Some((arrived, ts)) = audio.report {
                self.fanout.send(Batch::rtcp(
                    1,
                    audio
                        .packetizer
                        .sender_report(ntp_from_unix_us(arrived), ts),
                ));
            }
        }
    }

    /// Publish the description, then send what was held.
    fn describe(&mut self) -> Step {
        let Some(video) = self.video.as_ref() else {
            return Step::Go;
        };
        let codec = video.annexb.codec;
        let mut parameter_sets = video.annexb.parameter_sets().to_vec();
        if parameter_sets.is_empty() {
            // Annex-B already: the keyframe carries them.
            if let Some(au) = self
                .pending
                .iter()
                .find(|unit| unit.media == Media::Video && unit.keyframe())
                .and_then(bytes_of)
                .and_then(|bytes| video.annexb.convert(&bytes, true))
            {
                parameter_sets = nal_units(&au)
                    .into_iter()
                    .filter(|nal| is_parameter_set(codec, nal))
                    .map(<[u8]>::to_vec)
                    .collect();
            }
        }
        let mut tracks = vec![Track {
            codec: match codec {
                VideoCodec::H264 => Codec::H264 { parameter_sets },
                VideoCodec::H265 => Codec::H265 { parameter_sets },
            },
            payload_type: VIDEO_PT,
            ssrc: video.packetizer.ssrc(),
        }];
        if let Some(format) = self.audio_seen.clone() {
            let payload_type = audio_payload_type(&format.codec);
            let audio = AudioOut {
                packetizer: Packetizer::new(
                    format.codec.payload(),
                    payload_type,
                    random_u32(),
                    random_u32() as u16,
                ),
                timeline: Timeline::new(format.codec.clock_rate(), random_u32()),
                report: None,
                format,
            };
            tracks.push(Track {
                codec: audio.format.codec.clone(),
                payload_type,
                ssrc: audio.packetizer.ssrc(),
            });
            self.audio = Some(audio);
        }
        self.fanout.set_described(StreamDescription { tracks });
        self.described = Some(codec);
        for unit in std::mem::take(&mut self.pending) {
            if let Step::Stop(reason) = self.deliver(&unit) {
                return Step::Stop(reason);
            }
        }
        Step::Go
    }

    /// Packetize one unit of a described stream and hand it on.
    fn deliver(&mut self, unit: &SharedUnit) -> Step {
        match unit.media {
            Media::Video => self.deliver_video(unit),
            Media::Audio => {
                self.deliver_audio(unit);
                Step::Go
            }
        }
    }

    fn deliver_video(&mut self, unit: &SharedUnit) -> Step {
        let Some(video) = self.video.as_mut() else {
            return Step::Go;
        };
        if video.caps != unit.caps {
            match AnnexB::from_caps(&unit.caps) {
                Ok(annexb) if Some(annexb.codec) == self.described => {
                    // Same codec, new size or parameters: they go inline
                    // before every keyframe.
                    video.caps = unit.caps.clone();
                    video.annexb = annexb;
                }
                // Another codec: players have to describe it again.
                Ok(_) => return Step::Stop(None),
                Err(name) => {
                    return Step::Stop(Some(format!(
                        "the camera's video changed to {name}, not H.264 or H.265"
                    )))
                }
            }
        }
        let keyframe = unit.keyframe();
        let Some(au) = bytes_of(unit).and_then(|bytes| video.annexb.convert(&bytes, keyframe))
        else {
            return Step::Go;
        };
        let ts = video.timeline.at(time_of(unit));
        let packets = video.packetizer.packetize(&au, ts);
        video.report = Some((unit.arrived_us, ts));
        if !packets.is_empty() {
            self.fanout.send(Batch::rtp(0, keyframe, packets));
        }
        Step::Go
    }

    fn deliver_audio(&mut self, unit: &SharedUnit) {
        let Some(audio) = self.audio.as_mut() else {
            return;
        };
        let Some(bytes) = bytes_of(unit) else {
            return;
        };
        if audio_format(&unit.caps, &bytes)
            .is_none_or(|format| format.codec.payload() != audio.format.codec.payload())
        {
            // Another kind of sound than described: left out.
            return;
        }
        let frames: Vec<&[u8]> = if audio.format.adts {
            adts_frames(&bytes)
        } else {
            vec![bytes.as_slice()]
        };
        let mut ts = audio.timeline.at(time_of(unit));
        let mut packets = Vec::new();
        for frame in frames {
            packets.extend(audio.packetizer.packetize(frame, ts));
            // An AAC frame holds 1024 samples.
            ts = ts.wrapping_add(1024);
        }
        audio.report = Some((unit.arrived_us, audio.timeline.last()));
        if !packets.is_empty() {
            self.fanout.send(Batch::rtp(1, false, packets));
        }
    }
}

/// Every camera stream's relay, made when first asked for; a relay that is
/// not running holds nothing.
pub struct CameraRelays {
    cameras: Arc<dyn CameraSource>,
    relays: Mutex<HashMap<(String, &'static str), Arc<CameraRelay>>>,
    describe_linger: Duration,
    linger: Duration,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl CameraRelays {
    pub fn new(cameras: Arc<dyn CameraSource>) -> Self {
        Self::with_lingers(cameras, DESCRIBE_LINGER, LINGER)
    }

    /// With other holds after a `DESCRIBE` and after the last player
    /// (tests).
    pub fn with_lingers(
        cameras: Arc<dyn CameraSource>,
        describe_linger: Duration,
        linger: Duration,
    ) -> Self {
        Self {
            cameras,
            relays: Mutex::new(HashMap::new()),
            describe_linger,
            linger,
        }
    }

    /// The relay of `camera_id`'s `stream`.
    pub fn relay(&self, camera_id: &str, stream: &'static str) -> Arc<CameraRelay> {
        let mut relays = lock(&self.relays);
        // Relays of cameras long gone, not running: forgotten.
        if relays.len() > 256 {
            relays.retain(|_, relay| relay.fanout.running() || relay.fanout.clients() > 0);
        }
        Arc::clone(
            relays
                .entry((camera_id.to_owned(), stream))
                .or_insert_with(|| {
                    Arc::new(CameraRelay {
                        camera_id: camera_id.to_owned(),
                        stream,
                        cameras: Arc::clone(&self.cameras),
                        fanout: Fanout::with_linger(self.linger),
                        describe_linger: self.describe_linger,
                        cancel: Arc::new(AtomicBool::new(false)),
                    })
                }),
        )
    }

    /// Relays running now.
    pub fn running(&self) -> usize {
        lock(&self.relays)
            .values()
            .filter(|relay| relay.fanout.running())
            .count()
    }

    /// Players of every relay now.
    pub fn clients(&self) -> usize {
        lock(&self.relays)
            .values()
            .map(|relay| relay.fanout.clients())
            .sum()
    }
}

impl Directory for CameraRelays {
    fn find<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Option<Found>> {
        Box::pin(async move {
            let cameras = self.cameras.cameras().await;
            let Some(Target::Camera { camera_id, stream }) = resolve(path, &cameras) else {
                // Composite views are served elsewhere.
                return None;
            };
            let slug = camera_slugs(&cameras)
                .into_iter()
                .find(|(id, _)| *id == camera_id)
                .map(|(_, slug)| slug)?;
            let name = cameras
                .iter()
                .find(|camera| camera.id == camera_id)
                .map(|camera| camera.name.clone())
                .unwrap_or_default();
            let (key, name) = if stream == SUB_STREAM {
                (
                    format!("/cameras/{slug}/sub"),
                    format!("{name} (sub stream)"),
                )
            } else {
                (format!("/cameras/{slug}"), name)
            };
            let source: Arc<dyn MediaSource> = self.relay(&camera_id, stream);
            Some(Found {
                key,
                name,
                kind: "camera",
                access: None,
                source,
            })
        })
    }
}

#[cfg(test)]
mod tests;
