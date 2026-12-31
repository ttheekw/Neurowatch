//! Two-way audio: talking through a camera's speaker over its ONVIF audio
//! backchannel (an RTSP session opened with `Require: www.onvif.org/ver20/backchannel`).
//!
//! The camera describes one or more send-only audio streams (`a=sendonly`),
//! each listing the sound formats its speaker takes. Every format of every
//! such stream is read from the description (`offer`) and one is chosen: the
//! format picked for the camera (`talk.choose`), or by default the one its
//! own microphone uses, since some cameras list formats their speaker stays
//! silent with; else G.711 µ-law, then G.711 A-law (the lowest delay and widest
//! support), then AAC; among equals, the first listed. Only the chosen stream
//! is set up, so no video or sound is received; a camera that takes sound only
//! beside its video gets both, on this connection of its own ([`Way`]). Sound from the chosen source — this computer's
//! microphone, a test tone, or PCM samples a client pushes (the web portal's
//! microphone) — is encoded to that format, packed as RTP with the camera's
//! payload type and pushed into the backchannel (`push-backchannel-sample`).
//! AAC is sent as MPEG4-GENERIC (AAC-hbr) at the sampling rate and channel
//! count the camera asks for.
//!
//! Everything runs on the session's own thread and `rtspsrc`'s; nothing is
//! shared with live viewing or recording, and a failure ends only the talk
//! session.
//!
//! Push-to-talk: one talker at a time per recorder, holding a lease it renews
//! while the button is held ([`LEASE`]); a lapsed lease, `talk.stop` or a
//! failure ends the session and frees the camera's speaker. The talker holds
//! the speaker from the moment they ask for it ([`Starting`]), so of two who
//! ask together one is refused at once. A session counts as started once the
//! camera answered `PLAY`.
//!
//! Which cameras have a speaker is asked in the background and remembered
//! ([`ahead`], [`memory`]).

pub mod ahead;
pub mod memory;
#[cfg(test)]
mod mock_camera;
mod offer;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gstreamer::prelude::*;
use nw_core::camera::CameraConfig;
use serde::{Deserialize, Serialize};

use crate::pipeline::builder;
use memory::{Known, Memory};
use offer::{Backchannel, Codec, Offer, Refusal, Wish};

/// A talk session ends this long after its last renewal.
pub const LEASE: Duration = Duration::from_secs(3);
/// How long starting may take (connect, describe, set up, play).
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a start is waited for, and how long it holds the speaker at most.
const START_WAIT: Duration = Duration::from_secs(START_TIMEOUT.as_secs() + 1);
const START_HOLD: Duration = Duration::from_secs(START_TIMEOUT.as_secs() + 2);
const STOPPED_MEANWHILE: &str = "talking was stopped before the camera was ready";
const POLL: Duration = Duration::from_millis(100);
/// Name of the backchannel `rtspsrc`.
const TALK_SOURCE: &str = "talk_src";
/// Rate of PCM samples a client pushes (`TalkSource::Samples`).
pub const SAMPLE_RATE: u32 = 48_000;

/// How often setting the speaker up is tried. Some cameras now and then answer
/// with a session number GStreamer cannot read, and work on the next try. The
/// last try asks for the camera's video too ([`Way::Automatic`]).
const TRIES: usize = 3;
const BETWEEN_TRIES: Duration = Duration::from_millis(300);

/// The sound format sent to a camera's speaker, as chosen for that camera.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    /// What the camera's own microphone uses, else G.711.
    #[default]
    Automatic,
    /// G.711 µ-law.
    #[serde(alias = "g711")]
    Pcmu,
    /// G.711 A-law.
    Pcma,
    Aac,
}

/// How a camera is sent sound, as chosen for that camera.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Way {
    /// A connection for the sound alone; when the camera refuses it, one with
    /// its video as well.
    #[default]
    Automatic,
    /// Some cameras take sound only on a connection that also carries their
    /// video. It is received while somebody talks, and thrown away.
    Video,
    /// G.711 in packets of 1024 samples, all with timestamp 0: Reolink
    /// doorbells play no other.
    Doorbell,
}

/// Samples in one packet to a doorbell.
const DOORBELL_SAMPLES: u32 = 1024;

/// Why talking, or asking about a speaker, failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// The camera said it has no speaker NeuroWatch can talk to.
    NoSpeaker,
    /// The camera refused to describe a speaker: it has none, or it is in use.
    NoAnswer,
    /// The camera refused the username and password.
    Login,
    /// The camera refused to set the speaker up.
    SetUp,
    Other,
}

#[derive(Debug, Clone)]
struct Failed {
    why: Why,
    message: String,
}

impl From<String> for Failed {
    fn from(message: String) -> Self {
        Self {
            why: Why::Other,
            message,
        }
    }
}

impl From<&str> for Failed {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<Refusal> for Failed {
    fn from(refusal: Refusal) -> Self {
        Self {
            why: Why::NoSpeaker,
            message: refusal.message(),
        }
    }
}

/// What the source's error means; `chosen`: the speaker's stream was being set up.
fn failure(error: &gstreamer::glib::Error, chosen: bool) -> Failed {
    let (why, message) = if error.matches(gstreamer::ResourceError::NotAuthorized) {
        let message = "the camera refused the username and password".to_owned();
        (Why::Login, message)
    } else if chosen {
        let message = "the camera refused the sound (its speaker may be in use)".to_owned();
        (Why::SetUp, message)
    } else if error.matches(gstreamer::ResourceError::Settings) {
        // No description, only when asked for the speaker: its video plays.
        let message = "this camera did not describe a speaker (it may have none, or it is in use)";
        (Why::NoAnswer, message.to_owned())
    } else {
        (Why::Other, error.to_string())
    };
    Failed { why, message }
}

fn is_rtsp(camera: &CameraConfig) -> bool {
    camera.url.starts_with("rtsp://") || camera.url.starts_with("rtsps://")
}

/// Where the sound comes from.
pub enum TalkSource {
    /// This computer's default microphone (desktop mode only).
    Microphone,
    /// A 440 Hz tone (to try a camera's speaker without a microphone).
    Tone,
    /// Mono 16-bit PCM at [`SAMPLE_RATE`], pushed by the caller.
    Samples(std::sync::mpsc::Receiver<Vec<i16>>),
}

impl TalkSource {
    fn launch(&self) -> &'static str {
        match self {
            Self::Microphone => "autoaudiosrc",
            Self::Tone => "audiotestsrc is-live=true wave=sine freq=440 volume=0.3",
            Self::Samples(_) => "appsrc name=talk_in is-live=true format=time do-timestamp=true \
                                 caps=audio/x-raw,format=S16LE,layout=interleaved,rate=48000,channels=1",
        }
    }
}

/// Said when the camera's speaker takes AAC and this installation cannot encode it.
const NO_AAC_ENCODER: &str = "this camera's speaker takes AAC sound, but this NeuroWatch \
                              installation has no AAC encoder; reinstall NeuroWatch or add \
                              GStreamer's libav plugin (avenc_aac)";
/// Said when the chosen stream was never offered for set-up.
const NOT_SET_UP: &str = "the camera's speaker stream could not be set up";
/// How long after the camera's last offered stream its offer counts as complete.
const OFFER_SETTLE: Duration = Duration::from_millis(800);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// The encoder and payloader for the chosen backchannel.
fn encoder(back: &Backchannel) -> Result<String, String> {
    let aac = match back.codec {
        Codec::Aac => aac_encoder(),
        Codec::Pcmu | Codec::Pcma => None,
    };
    encoder_with(back, aac)
}

/// This installation's AAC encoder, when it can also pack AAC for a camera.
fn aac_encoder() -> Option<String> {
    crate::export::installed_aac_encoder_description().filter(|_| {
        ["aacparse", "rtpmp4gpay"]
            .iter()
            .all(|name| gstreamer::ElementFactory::find(name).is_some())
    })
}

/// [`encoder`] with `aac`, the installed AAC encoder's description, if any.
fn encoder_with(back: &Backchannel, aac: Option<String>) -> Result<String, String> {
    Ok(match back.codec {
        Codec::Pcmu => format!("mulawenc ! rtppcmupay pt={}", back.payload),
        Codec::Pcma => format!("alawenc ! rtppcmapay pt={}", back.payload),
        // aacparse and the caps make every encoder's output raw AAC with its
        // codec data, which rtpmp4gpay packs as MPEG4-GENERIC (AAC-hbr).
        Codec::Aac => format!(
            "{} ! aacparse ! audio/mpeg,mpegversion=4,stream-format=raw ! rtpmp4gpay pt={}",
            aac.ok_or(NO_AAC_ENCODER)?,
            back.payload
        ),
    })
}

/// The sound pipeline: `source` encoded with `encode` for `back`.
fn sound_description(source: &TalkSource, back: &Backchannel, encode: &str) -> String {
    let (rate, channels) = match back.codec {
        Codec::Aac => (back.rate, back.channels),
        // Telephone sound: mono, never below 8 kHz.
        Codec::Pcmu | Codec::Pcma => (back.rate.max(8000), 1),
    };
    format!(
        "{} ! audioconvert ! audioresample ! audio/x-raw,rate={rate},channels={channels} ! {encode} \
         ! appsink name=talk_out sync=false max-buffers=50 drop=true",
        source.launch()
    )
}

/// A G.711 `description` with [`DOORBELL_SAMPLES`] in each packet.
fn in_doorbell_packets(description: &str, rate: u32) -> String {
    let ns = u64::from(DOORBELL_SAMPLES) * 1_000_000_000 / u64::from(rate.max(8000));
    let time = format!("min-ptime={ns} max-ptime={ns}");
    description
        .replace("rtppcmupay", &format!("rtppcmupay {time}"))
        .replace("rtppcmapay", &format!("rtppcmapay {time}"))
}

fn sound_pipeline(source: &TalkSource, back: &Backchannel) -> Result<String, String> {
    Ok(sound_description(source, back, &encoder(back)?))
}

struct Active {
    camera_id: String,
    client_id: String,
    until: Instant,
    stop: Arc<AtomicBool>,
}

/// Who talks through which camera, if anyone.
#[derive(Default)]
pub struct TalkService {
    active: Mutex<Option<Active>>,
    memory: Memory,
}

/// A talker holding the speaker while the camera is being connected. Dropped
/// before [`Starting::talking`] (the start failed, timed out or was given up),
/// it ends the attempt and frees the speaker, unless someone else has it by then.
struct Starting<'a> {
    service: &'a TalkService,
    stop: Arc<AtomicBool>,
    started: bool,
}

impl Starting<'_> {
    /// Whether the speaker is still this talker's.
    fn holds(&self, active: &Option<Active>) -> bool {
        active
            .as_ref()
            .is_some_and(|a| Arc::ptr_eq(&a.stop, &self.stop))
    }

    /// The camera takes the sound: hold the speaker by the talk lease from now
    /// on. `false` when it was stopped or taken over meanwhile.
    fn talking(mut self) -> bool {
        let mut active = self.service.lock();
        if !self.holds(&active) || self.stop.load(Ordering::SeqCst) {
            return false;
        }
        if let Some(talk) = active.as_mut() {
            talk.until = Instant::now() + LEASE;
        }
        self.started = true;
        true
    }
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        if self.started {
            return;
        }
        self.stop.store(true, Ordering::SeqCst);
        let mut active = self.service.lock();
        if self.holds(&active) {
            *active = None;
        }
    }
}

impl TalkService {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Active>> {
        self.active.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A talker without a camera connection (tests of who may stop whom).
    #[cfg(test)]
    pub(crate) fn pretend_talking(&self, camera_id: &str, client_id: &str) {
        *self.lock() = Some(Active {
            camera_id: camera_id.into(),
            client_id: client_id.into(),
            until: Instant::now() + LEASE,
            stop: Arc::new(AtomicBool::new(false)),
        });
    }

    /// The current talker: (camera, client), if their lease holds; one whose
    /// camera is still being connected counts.
    pub fn status(&self) -> Option<(String, String)> {
        let mut active = self.lock();
        if active
            .as_ref()
            .is_some_and(|a| a.until < Instant::now() || a.stop.load(Ordering::SeqCst))
        {
            if let Some(old) = active.take() {
                old.stop.store(true, Ordering::SeqCst);
            }
        }
        active
            .as_ref()
            .map(|a| (a.camera_id.clone(), a.client_id.clone()))
    }

    /// Take the speaker for `client_id`, before the camera is asked anything:
    /// refused while another client has it; their own earlier session ends.
    fn reserve(&self, camera_id: &str, client_id: &str) -> Result<Starting<'_>, String> {
        let now = Instant::now();
        let mut active = self.lock();
        if let Some(talk) = active.as_ref() {
            let holds = talk.until >= now && !talk.stop.load(Ordering::SeqCst);
            if holds && talk.client_id != client_id {
                return Err(format!(
                    "someone else is talking through {}; try again when they stop",
                    if talk.camera_id == camera_id {
                        "this camera"
                    } else {
                        "a camera"
                    }
                ));
            }
            talk.stop.store(true, Ordering::SeqCst);
        }
        let stop = Arc::new(AtomicBool::new(false));
        *active = Some(Active {
            camera_id: camera_id.to_owned(),
            client_id: client_id.to_owned(),
            until: now + START_HOLD,
            stop: Arc::clone(&stop),
        });
        Ok(Starting {
            service: self,
            stop,
            started: false,
        })
    }

    /// Start talking through `camera`'s speaker; the codec once the camera
    /// accepted the backchannel.
    pub async fn start(
        self: &Arc<Self>,
        camera: &CameraConfig,
        client_id: &str,
        source: TalkSource,
    ) -> Result<String, String> {
        let starting = self.reserve(&camera.id, client_id)?;
        if !is_rtsp(camera) {
            return Err("talking needs an RTSP camera".into());
        }
        let stop = Arc::clone(&starting.stop);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        {
            let camera = camera.clone();
            let Known { format, way, .. } = self.memory.known(&camera);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("talk".into())
                .spawn(move || run(camera, format, way, Some(source), stop, ready_tx))
                .map_err(|e| e.to_string())?;
        }
        let codec = match tokio::time::timeout(START_WAIT, ready_rx).await {
            Ok(Ok(Ok(codec))) => codec,
            Ok(Ok(Err(error))) => {
                if error.why == Why::NoSpeaker {
                    self.memory.learn(camera, None).await;
                }
                return Err(error.message);
            }
            // The attempt ended without an answer: it was told to stop.
            Ok(Err(_)) => return Err(STOPPED_MEANWHILE.into()),
            Err(_) => return Err("the camera did not answer in time".into()),
        };
        if !starting.talking() {
            return Err(STOPPED_MEANWHILE.into());
        }
        // End the session when its lease lapses.
        let service = Arc::clone(self);
        tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let _ = service.status();
            }
        });
        tracing::info!(cam_id = %camera.id, codec = %codec, "Talking through the camera");
        self.memory.learn(camera, Some(&codec)).await;
        Ok(codec)
    }

    /// What is remembered of `camera`'s speaker; the camera is not asked.
    pub fn known(&self, camera: &CameraConfig) -> Known {
        self.memory.known(camera)
    }

    /// Choose how `camera` is sent sound, from its next session on; what is
    /// `None` stays as it is.
    pub async fn choose(
        &self,
        camera: &CameraConfig,
        format: Option<Format>,
        way: Option<Way>,
    ) -> Result<Known, String> {
        self.memory
            .choose(camera, format, way)
            .await
            .map_err(|error| format!("the choice was not saved: {error}"))?;
        Ok(self.known(camera))
    }

    /// Ask `camera` whether it has a speaker NeuroWatch can talk to (its
    /// codec), and remember the answer.
    pub async fn check(&self, camera: &CameraConfig) -> Result<String, String> {
        self.ask(camera).await.map_err(|error| error.message)
    }

    async fn ask(&self, camera: &CameraConfig) -> Result<String, Failed> {
        let answer = ask(camera, self.memory.known(camera).format).await;
        match &answer {
            Ok(codec) => self.memory.learn(camera, Some(codec)).await,
            Err(error) if error.why == Why::NoSpeaker => self.memory.learn(camera, None).await,
            Err(_) => {}
        }
        answer
    }

    /// [`TalkService::check`] without remembering anything.
    #[cfg(test)]
    async fn probe(camera: &CameraConfig) -> Result<String, String> {
        let answer = ask(camera, Format::Automatic).await;
        answer.map_err(|error| error.message)
    }

    pub fn renew(&self, client_id: &str) -> Result<(), String> {
        let mut active = self.lock();
        match active.as_mut() {
            Some(talk) if talk.client_id == client_id && !talk.stop.load(Ordering::SeqCst) => {
                // Never shorter: a start may hold it longer than the lease.
                talk.until = talk.until.max(Instant::now() + LEASE);
                Ok(())
            }
            _ => Err("not talking (the session ended)".into()),
        }
    }

    /// Stop `client_id`'s session (another client's is left alone).
    pub fn stop(&self, client_id: &str) {
        let mut active = self.lock();
        if active.as_ref().is_some_and(|a| a.client_id == client_id) {
            if let Some(talk) = active.take() {
                talk.stop.store(true, Ordering::SeqCst);
                tracing::info!(cam_id = %talk.camera_id, "Stopped talking");
            }
        }
    }
}

/// Whether `camera` has a speaker NeuroWatch can talk to (its codec), asked
/// without setting it up or sending any sound.
async fn ask(camera: &CameraConfig, format: Format) -> Result<String, Failed> {
    if !is_rtsp(camera) {
        return Err("talking needs an RTSP camera".into());
    }
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let camera = camera.clone();
    let stop = Arc::new(AtomicBool::new(false));
    std::thread::Builder::new()
        .name("talk-probe".into())
        .spawn(move || run(camera, format, Way::Automatic, None, stop, ready_tx))
        .map_err(|e| e.to_string())?;
    match tokio::time::timeout(START_WAIT, ready_rx).await {
        Ok(Ok(result)) => result,
        _ => Err("the camera did not answer in time".into()),
    }
}

/// `fmtp` parameters `rtspsrc` copies into a stream's caps that decide
/// whether NeuroWatch can fill an MPEG4-GENERIC stream.
const CAPS_FMTP: [&str; 6] = [
    "mode",
    "sizelength",
    "indexlength",
    "indexdeltalength",
    "streamtype",
    "config",
];

/// The offer a send-only audio stream's caps make (its first format only):
/// used when the camera's description could not be read.
fn caps_offer(stream: u32, caps: &gstreamer::Caps) -> Option<Offer> {
    let s = caps.structure(0)?;
    if !s.has_field("a-sendonly") || s.get::<String>("media").ok()? != "audio" {
        return None;
    }
    let encoding: String = s
        .get::<String>("encoding-name")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_graphic())
        .take(24)
        .collect();
    let fmtp = CAPS_FMTP
        .iter()
        .filter_map(|key| {
            let value = s.get::<String>(*key).ok()?;
            Some((
                (*key).to_owned(),
                value.chars().take(64).collect::<String>(),
            ))
        })
        .collect();
    Some(Offer {
        stream,
        payload: s.get::<i32>("payload").map_or(0, |p| p.max(0) as u32),
        encoding: encoding.to_ascii_uppercase(),
        rate: s.get::<i32>("clock-rate").map_or(8000, |r| r.max(0) as u32),
        channels: s
            .get::<String>("encoding-params")
            .ok()
            .and_then(|c| c.trim().parse().ok())
            .unwrap_or(1),
        fmtp,
    })
}

/// The choice made from the camera's description (`None` until it came).
type Decision = Option<Result<Backchannel, Refusal>>;

/// Whether `rtspsrc` sets up `stream`: only the chosen speaker stream, once.
/// `from_caps` is the stream's own offer when its caps say it is a send-only
/// audio stream. Without a decision from the description the stream's caps
/// decide, and the first stream NeuroWatch can send to is taken.
fn select(
    decision: &mut Decision,
    selected: &AtomicBool,
    stream: u32,
    from_caps: Option<Offer>,
) -> bool {
    if selected.load(Ordering::SeqCst) {
        return false;
    }
    let chosen = match decision.as_ref() {
        Some(Ok(back)) => Some(back.stream),
        Some(Err(_)) => return false,
        None => None,
    };
    if let Some(chosen) = chosen {
        if chosen != stream {
            return false;
        }
        if from_caps.is_some() {
            selected.store(true, Ordering::SeqCst);
            return true;
        }
        // The stream index did not match the description's line after all.
        tracing::warn!(
            stream,
            "The camera's speaker stream is not the one its description named; \
             its streams decide"
        );
        *decision = None;
    }
    let Some(offer) = from_caps else {
        return false;
    };
    match offer::choose(std::slice::from_ref(&offer)) {
        Ok(back) => {
            *decision = Some(Ok(back));
            selected.store(true, Ordering::SeqCst);
            true
        }
        Err(_) => false,
    }
}

type Answer = Result<String, Failed>;

/// The talk session's thread: connect, push sound until stopped or failed.
/// Without a source it only checks the camera's speaker (`talk.probe`).
fn run(
    camera: CameraConfig,
    format: Format,
    way: Way,
    source: Option<TalkSource>,
    stop: Arc<AtomicBool>,
    ready: tokio::sync::oneshot::Sender<Answer>,
) {
    let talking = source.is_some();
    let mut ready = Some(ready);
    let mut answer = |result: Answer| {
        if let Some(ready) = ready.take() {
            let _ = ready.send(result);
        }
    };
    let outcome = talk(&camera, format, way, source, &stop, &mut answer);
    if let Err(mut error) = outcome {
        error.message = crate::pipeline::sanitize_credentials(&error.message);
        if talking {
            tracing::warn!(cam_id = %camera.id, error = %error.message, "Talking failed");
        }
        answer(Err(error));
    }
    stop.store(true, Ordering::SeqCst);
}

/// The RTSP session to a camera's speaker; closed when dropped.
struct Connection {
    pipeline: gstreamer::Pipeline,
    rtsp: gstreamer::Element,
    back: Backchannel,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

/// What a connection to a camera's speaker is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// Only its format: nothing is set up.
    Ask,
    /// The speaker's stream alone.
    Sound,
    /// The speaker's stream and the camera's video, which is thrown away.
    SoundWithVideo,
}

/// Connect to `camera`'s speaker: until it plays, or to [`Purpose::Ask`] until
/// the format is known. `None`: stopped meanwhile.
fn connect(
    camera: &CameraConfig,
    format: Format,
    way: Way,
    purpose: Purpose,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<Option<Connection>, Failed> {
    let location = builder::url_with_credentials_str(
        &camera.url,
        camera.username.as_deref(),
        camera.password_b64.as_deref(),
    );
    let pipeline = gstreamer::Pipeline::with_name("talk");
    let rtsp = gstreamer::ElementFactory::make("rtspsrc")
        .name(TALK_SOURCE)
        .property("location", &location)
        .property_from_str("backchannel", "onvif")
        .property_from_str("protocols", "tcp")
        .property("latency", 100u32)
        .build()
        .map_err(|_| "the RTSP source is missing".to_owned())?;
    // The camera's `rtsps://` certificate checked as for its video.
    crate::camera_tls::guard_source(&rtsp);
    let decision: Arc<Mutex<Decision>> = Arc::default();
    // The chosen stream was offered for set-up and taken.
    let selected = Arc::new(AtomicBool::new(false));
    // When the camera last offered a stream: its offer is complete a moment
    // after the last one (the source plays at once, long before that).
    let offered: Arc<Mutex<Option<Instant>>> = Arc::default();
    {
        let decision = Arc::clone(&decision);
        let cam_id = camera.id.clone();
        // Every format the camera's speaker takes, read before any stream is
        // set up. The description itself is not logged: a camera may repeat
        // the request address, password included.
        rtsp.connect("on-sdp", false, move |args| {
            let text = args
                .get(1)
                .and_then(|v| v.get::<gstreamer_sdp::SDPMessage>().ok())
                .and_then(|sdp| sdp.as_text().ok());
            let Some(text) = text else {
                tracing::debug!(
                    cam_id = %cam_id,
                    "The camera's description could not be read; its streams decide"
                );
                return None;
            };
            let offers = offer::offers(&text);
            tracing::debug!(cam_id = %cam_id, ?offers, "The camera's speaker formats");
            let wish = Wish {
                format,
                // The doorbells' packets are G.711.
                microphone: offer::microphone(&text).filter(|_| way != Way::Doorbell),
                aac: aac_encoder().is_some(),
            };
            let choice = offer::choose_for(&offers, wish);
            if let Ok(back) = &choice {
                tracing::info!(
                    cam_id = %cam_id,
                    stream = back.stream,
                    payload = back.payload,
                    codec = back.codec.label(),
                    rate = back.rate,
                    channels = back.channels,
                    "Chose the camera's speaker format"
                );
            }
            *lock(&decision) = Some(choice);
            None
        });
    }
    {
        let decision = Arc::clone(&decision);
        let selected = Arc::clone(&selected);
        let offered = Arc::clone(&offered);
        let has_video = AtomicBool::new(false);
        // Only the chosen send-only stream, and the first video stream when
        // the camera wants one: nothing else is received from it.
        rtsp.connect("select-stream", false, move |args| {
            *lock(&offered) = Some(Instant::now());
            let stream = args.get(1).and_then(|v| v.get::<u32>().ok()).unwrap_or(0);
            let caps = args.get(2).and_then(|v| v.get::<gstreamer::Caps>().ok());
            tracing::debug!(stream, caps = ?caps, "Camera offers a stream");
            let video = purpose == Purpose::SoundWithVideo
                && caps.as_ref().is_some_and(is_video)
                && !has_video.swap(true, Ordering::SeqCst);
            let from_caps = caps.and_then(|caps| caps_offer(stream, &caps));
            let speaker = select(&mut lock(&decision), &selected, stream, from_caps);
            Some((video || (speaker && purpose != Purpose::Ask)).to_value())
        });
    }
    pipeline.add(&rtsp).map_err(|e| e.to_string())?;
    if purpose == Purpose::SoundWithVideo {
        let pipeline = pipeline.downgrade();
        rtsp.connect_pad_added(move |_, pad| {
            if let Some(pipeline) = pipeline.upgrade() {
                if let Err(error) = throw_away(&pipeline, pad) {
                    tracing::warn!(%error, "The camera's video was not taken while talking");
                }
            }
        });
    }
    let mut connection = Connection {
        pipeline,
        rtsp,
        back: Backchannel::default(),
    };
    connection
        .pipeline
        .set_state(gstreamer::State::Playing)
        .map_err(|_| "could not connect to the camera".to_owned())?;
    let bus = connection.pipeline.bus().ok_or("no bus")?;
    // The camera answered `PLAY`: it takes the sound now.
    let mut plays = false;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let message = bus.timed_pop(gstreamer::ClockTime::from_mseconds(POLL.as_millis() as u64));
        let mut error = None;
        match message.as_ref().map(|message| message.view()) {
            Some(gstreamer::MessageView::Error(found)) => error = Some(found.error()),
            Some(gstreamer::MessageView::Progress(progress)) => {
                let (kind, code, _) = progress.get();
                plays |= kind == gstreamer::ProgressType::Complete && code == "request";
            }
            _ => {}
        }
        let state = lock(&decision).clone();
        let chosen = selected.load(Ordering::SeqCst);
        match state.clone() {
            // Nothing NeuroWatch can send to: said at once, and before the
            // source's own complaint that no stream was set up.
            Some(Err(refusal)) => return Err(refusal.into()),
            Some(Ok(back)) if chosen && (purpose == Purpose::Ask || (plays && error.is_none())) => {
                connection.back = back;
                return Ok(Some(connection));
            }
            _ => {}
        }
        if let Some(error) = error {
            tracing::debug!(cam_id = %camera.id, %error, chosen, "The camera's speaker session failed");
            return Err(failure(&error, chosen));
        }
        let last_offer = *lock(&offered);
        if !chosen && last_offer.is_some_and(|at| at.elapsed() > OFFER_SETTLE) {
            return Err(match state {
                Some(_) => NOT_SET_UP.into(),
                None => Refusal::NoBackchannel.into(),
            });
        }
        if Instant::now() >= deadline {
            return Err(match state {
                Some(_) => "the camera did not start the audio session".into(),
                None => "the camera did not answer in time".into(),
            });
        }
    }
}

fn is_video(caps: &gstreamer::Caps) -> bool {
    caps.structure(0)
        .and_then(|s| s.get::<String>("media").ok())
        .is_some_and(|media| media == "video")
}

/// Receive what `pad` sends and drop it.
fn throw_away(
    pipeline: &gstreamer::Pipeline,
    pad: &gstreamer::Pad,
) -> Result<(), gstreamer::glib::BoolError> {
    let sink = gstreamer::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()?;
    pipeline.add(&sink)?;
    sink.sync_state_with_parent()?;
    let input = sink
        .static_pad("sink")
        .ok_or_else(|| gstreamer::glib::bool_error!("no sink pad"))?;
    pad.link(&input)
        .map(|_| ())
        .map_err(|error| gstreamer::glib::bool_error!("{error}"))
}

/// `sample`, an RTP packet, as a doorbell takes it: marked, at timestamp 0.
fn for_doorbell(sample: &gstreamer::Sample) -> Option<gstreamer::Sample> {
    let mut buffer = sample.buffer_owned()?;
    {
        let mut packet = buffer.make_mut().map_writable().ok()?;
        *packet.get_mut(1)? |= 0x80;
        packet.get_mut(4..8)?.fill(0);
    }
    let mut changed = gstreamer::Sample::builder().buffer(&buffer);
    let caps = sample.caps_owned();
    if let Some(caps) = &caps {
        changed = changed.caps(caps);
    }
    Some(changed.build())
}

fn talk(
    camera: &CameraConfig,
    format: Format,
    way: Way,
    source: Option<TalkSource>,
    stop: &AtomicBool,
    answer: &mut impl FnMut(Answer),
) -> Result<(), Failed> {
    let deadline = Instant::now() + START_TIMEOUT;
    let mut tries = 0;
    let connection = loop {
        tries += 1;
        let purpose = match way {
            _ if source.is_none() => Purpose::Ask,
            Way::Video => Purpose::SoundWithVideo,
            Way::Automatic if tries == TRIES => Purpose::SoundWithVideo,
            Way::Automatic | Way::Doorbell => Purpose::Sound,
        };
        match connect(camera, format, way, purpose, stop, deadline) {
            Ok(Some(connection)) => break connection,
            Ok(None) => return Ok(()),
            Err(error)
                if error.why == Why::SetUp
                    && tries < TRIES
                    && Instant::now() + BETWEEN_TRIES < deadline =>
            {
                std::thread::sleep(BETWEEN_TRIES);
            }
            Err(error) => return Err(error),
        }
    };
    let back = &connection.back;
    let Some(source) = source else {
        // The camera has a speaker NeuroWatch can talk to (and this
        // installation has the encoder for it).
        encoder(back)?;
        answer(Ok(back.codec.label().to_owned()));
        return Ok(());
    };
    let bus = connection.pipeline.bus().ok_or("no bus")?;
    let doorbell = way == Way::Doorbell && back.codec != Codec::Aac;
    let mut description = sound_pipeline(&source, back)?;
    if doorbell {
        description = in_doorbell_packets(&description, back.rate);
    }
    let sound = builder::build(&description).map_err(|e| e.to_string())?;
    let appsink = sound
        .by_name("talk_out")
        .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
        .ok_or("no sound output")?;
    let rtsp_for_sink = connection.rtsp.clone();
    let stream = back.stream;
    // GStreamer 1.24 added `push-backchannel-sample`, which borrows the
    // sample; the older `push-backchannel-buffer` takes it over, so it is
    // handed a reference of its own (else it is freed twice).
    let borrows = gstreamer::version() >= (1, 24, 0, 0);
    appsink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let mut sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
                if doorbell {
                    sample = for_doorbell(&sample).ok_or(gstreamer::FlowError::Error)?;
                }
                if borrows {
                    let _ = rtsp_for_sink.emit_by_name::<gstreamer::FlowReturn>(
                        "push-backchannel-sample",
                        &[&stream, &sample],
                    );
                } else {
                    let handed_over = sample.clone();
                    let _ = rtsp_for_sink.emit_by_name::<gstreamer::FlowReturn>(
                        "push-backchannel-buffer",
                        &[&stream, &handed_over],
                    );
                    std::mem::forget(handed_over);
                }
                Ok(gstreamer::FlowSuccess::Ok)
            })
            .build(),
    );
    // Samples a client pushes go into the appsrc on their own thread.
    let feeder = if let TalkSource::Samples(samples) = source {
        let appsrc = sound
            .by_name("talk_in")
            .and_then(|e| e.downcast::<gstreamer_app::AppSrc>().ok())
            .ok_or("no sound input")?;
        Some(std::thread::spawn(move || {
            while let Ok(chunk) = samples.recv() {
                let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
                if appsrc
                    .push_buffer(gstreamer::Buffer::from_mut_slice(bytes))
                    .is_err()
                {
                    break;
                }
            }
            let _ = appsrc.end_of_stream();
        }))
    } else {
        None
    };
    sound
        .set_state(gstreamer::State::Playing)
        .map_err(|_| "the microphone could not start".to_owned())?;
    answer(Ok(back.codec.label().to_owned()));
    let sound_bus = sound.bus().ok_or("no bus")?;
    let outcome = 'session: loop {
        if stop.load(Ordering::SeqCst) {
            break Ok(());
        }
        for bus in [&bus, &sound_bus] {
            while let Some(message) = bus.pop() {
                match message.view() {
                    gstreamer::MessageView::Error(error) => {
                        break 'session Err(error.error().to_string().into());
                    }
                    // The pushed samples ended, or the camera closed.
                    gstreamer::MessageView::Eos(_) => break 'session Ok(()),
                    _ => {}
                }
            }
        }
        std::thread::sleep(POLL);
    };
    let _ = sound.set_state(gstreamer::State::Null);
    drop(feeder);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::memory::Speaker;
    use super::mock_camera::{
        mock_camera, padding_camera, recording_camera, video_first_camera, Seen,
    };

    fn back(codec: Codec, payload: u32, rate: u32, channels: u32) -> Backchannel {
        Backchannel {
            stream: 0,
            codec,
            payload,
            rate,
            channels,
        }
    }

    /// The offer a stream's caps make (`rtspsrc`'s view: its first format).
    fn caps(
        media: &str,
        encoding: &str,
        payload: i32,
        rate: i32,
        send_only: bool,
    ) -> gstreamer::Caps {
        let mut caps = gstreamer::Caps::builder("application/x-rtp")
            .field("media", media)
            .field("encoding-name", encoding)
            .field("payload", payload)
            .field("clock-rate", rate)
            .build();
        if send_only {
            caps.make_mut()
                .structure_mut(0)
                .unwrap()
                .set("a-sendonly", "");
        }
        caps
    }

    #[test]
    fn only_a_send_only_audio_stream_is_a_backchannel_and_g711_is_encoded() {
        let _ = gstreamer::init();
        let speaker = caps("audio", "PCMU", 0, 8000, true);
        let found = caps_offer(2, &speaker).unwrap();
        let chosen = offer::choose(&[found]).unwrap();
        assert_eq!(
            chosen,
            Backchannel {
                stream: 2,
                codec: Codec::Pcmu,
                payload: 0,
                rate: 8000,
                channels: 1
            }
        );
        let video = caps("video", "H264", 96, 90000, false);
        assert!(caps_offer(0, &video).is_none());
        let receive = caps("audio", "PCMU", 0, 8000, false);
        assert!(
            caps_offer(1, &receive).is_none(),
            "a camera's own sound is not the speaker"
        );
        let pipeline = sound_pipeline(&TalkSource::Tone, &chosen).unwrap();
        assert!(pipeline.contains("mulawenc ! rtppcmupay pt=0") && pipeline.contains("rate=8000"));
        // AAC: the camera's rate and channels, packed with its payload type.
        let aac = back(Codec::Aac, 97, 16000, 1);
        let encode = encoder_with(&aac, Some("voaacenc".into())).unwrap();
        let pipeline = sound_description(&TalkSource::Tone, &aac, &encode);
        assert!(
            pipeline.contains(
                "audio/x-raw,rate=16000,channels=1 ! voaacenc ! aacparse \
                 ! audio/mpeg,mpegversion=4,stream-format=raw ! rtpmp4gpay pt=97 ! appsink"
            ),
            "{pipeline}"
        );
        let stereo = back(Codec::Aac, 96, 48000, 2);
        let fast = Some("avenc_aac aac-coder=fast".to_owned());
        let encode = encoder_with(&stereo, fast).unwrap();
        let pipeline = sound_description(&TalkSource::Tone, &stereo, &encode);
        assert!(
            pipeline.contains("rate=48000,channels=2 ! avenc_aac aac-coder=fast ! aacparse"),
            "{pipeline}"
        );
        // A format NeuroWatch cannot send is refused by name.
        let opus = caps("audio", "opus", 111, 48000, true);
        let opus = caps_offer(0, &opus).unwrap();
        let refusal = offer::choose(&[opus]).unwrap_err().message();
        assert!(refusal.contains("OPUS"), "{refusal}");
    }

    #[test]
    fn select_stream_caps_still_make_an_offer() {
        let _ = gstreamer::init();
        let mut aac = caps("audio", "MPEG4-GENERIC", 97, 16000, true);
        {
            let s = aac.make_mut().structure_mut(0).unwrap();
            s.set("encoding-params", "2");
            s.set("mode", "AAC-hbr");
            s.set("sizelength", "13");
            s.set("config", "1190");
        }
        let offer = caps_offer(1, &aac).unwrap();
        assert_eq!(
            (offer.stream, offer.payload, offer.rate, offer.channels),
            (1, 97, 16000, 2)
        );
        assert_eq!(offer.encoding, "MPEG4-GENERIC");
        assert!(offer.fmtp.contains(&("mode".into(), "AAC-hbr".into())));
        // The config's 48 kHz stereo is what the camera decodes.
        let chosen = offer::choose(&[offer]).unwrap();
        assert_eq!(
            (chosen.codec, chosen.rate, chosen.channels),
            (Codec::Aac, 48000, 2)
        );
        let lbr = {
            let mut caps = caps("audio", "MPEG4-GENERIC", 97, 16000, true);
            caps.make_mut()
                .structure_mut(0)
                .unwrap()
                .set("mode", "AAC-lbr");
            caps
        };
        let refusal = offer::choose(&[caps_offer(0, &lbr).unwrap()]).unwrap_err();
        assert!(refusal.message().contains("AAC-lbr"));
    }

    #[test]
    fn only_the_chosen_stream_is_set_up_once() {
        let selected = AtomicBool::new(false);
        let audio = |stream: u32, encoding: &str, payload: u32| {
            Some(Offer {
                stream,
                payload,
                encoding: encoding.into(),
                rate: 8000,
                channels: 1,
                fmtp: Vec::new(),
            })
        };
        // The description chose stream 1: stream 0 is passed over.
        let mut decision: Decision = Some(Ok(Backchannel {
            stream: 1,
            ..back(Codec::Pcmu, 0, 8000, 1)
        }));
        let aac_first = audio(0, "MPEG4-GENERIC", 97);
        let aac_second = audio(1, "MPEG4-GENERIC", 97);
        assert!(!select(&mut decision, &selected, 0, aac_first));
        assert!(select(&mut decision, &selected, 1, aac_second));
        assert!(selected.load(Ordering::SeqCst));
        let again = audio(1, "PCMU", 0);
        assert!(!select(&mut decision, &selected, 1, again), "only once");
        // A refusal takes nothing.
        let selected = AtomicBool::new(false);
        let mut refused: Decision = Some(Err(Refusal::NoBackchannel));
        assert!(!select(&mut refused, &selected, 0, audio(0, "PCMU", 0)));
        // Without the description, the first stream NeuroWatch can send to.
        let mut unknown: Decision = None;
        assert!(!select(&mut unknown, &selected, 0, None), "video");
        assert!(!select(&mut unknown, &selected, 1, audio(1, "OPUS", 111)));
        assert!(select(&mut unknown, &selected, 2, audio(2, "PCMA", 8)));
        assert_eq!(
            unknown.and_then(Result::ok).map(|b| (b.stream, b.codec)),
            Some((2, Codec::Pcma))
        );
        // The chosen index turns out not to be a send-only audio stream: its
        // streams decide instead.
        let selected = AtomicBool::new(false);
        let mut wrong: Decision = Some(Ok(back(Codec::Pcmu, 0, 8000, 1)));
        assert!(!select(&mut wrong, &selected, 0, None));
        assert_eq!(wrong, None);
        assert!(select(&mut wrong, &selected, 1, audio(1, "PCMU", 0)));
    }

    #[test]
    fn a_missing_aac_encoder_is_said_plainly() {
        let aac = back(Codec::Aac, 97, 16000, 1);
        let error = encoder_with(&aac, None).unwrap_err();
        assert!(error.contains("no AAC encoder"), "{error}");
        assert!(error.contains("AAC sound") && error.chars().count() <= 300);
        // G.711 does not need it.
        assert_eq!(
            encoder_with(&back(Codec::Pcmu, 0, 8000, 1), None).unwrap(),
            "mulawenc ! rtppcmupay pt=0"
        );
        assert_eq!(
            encoder_with(&back(Codec::Pcma, 8, 8000, 1), None).unwrap(),
            "alawenc ! rtppcmapay pt=8"
        );
    }

    #[tokio::test]
    async fn one_talker_at_a_time_holding_a_lease() {
        let service = Arc::new(TalkService::default());
        let stop = Arc::new(AtomicBool::new(false));
        *service.lock() = Some(Active {
            camera_id: "cam".into(),
            client_id: "desk".into(),
            until: Instant::now() + LEASE,
            stop: Arc::clone(&stop),
        });
        assert_eq!(service.status(), Some(("cam".into(), "desk".into())));
        let camera = CameraConfig::new("Gate", "rtsp://127.0.0.1:1/x");
        let busy = service
            .start(&camera, "web-1", TalkSource::Tone)
            .await
            .unwrap_err();
        assert!(busy.contains("someone else"), "{busy}");
        assert!(service.renew("web-1").is_err());
        assert!(service.renew("desk").is_ok());
        service.stop("web-1");
        assert!(service.status().is_some(), "another client's session stays");
        service.stop("desk");
        assert!(stop.load(Ordering::SeqCst) && service.status().is_none());
        // A lapsed lease frees the speaker.
        let lapsed = Arc::new(AtomicBool::new(false));
        *service.lock() = Some(Active {
            camera_id: "cam".into(),
            client_id: "desk".into(),
            until: Instant::now() - Duration::from_millis(1),
            stop: Arc::clone(&lapsed),
        });
        assert!(service.status().is_none() && lapsed.load(Ordering::SeqCst));
    }

    /// A camera that takes the connection and never answers.
    fn silent_camera() -> CameraConfig {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming().flatten() {
                open.push(stream);
            }
        });
        let url = format!("rtsp://127.0.0.1:{port}/cam");
        CameraConfig::new("Gate", url)
    }

    /// `client` starting on `camera`, once it holds the speaker.
    async fn starting(
        service: &Arc<TalkService>,
        camera: &CameraConfig,
        client: &'static str,
    ) -> tokio::task::JoinHandle<Result<String, String>> {
        let (talk, camera) = (Arc::clone(service), camera.clone());
        let task = tokio::spawn(async move { talk.start(&camera, client, TalkSource::Tone).await });
        let deadline = Instant::now() + Duration::from_secs(5);
        while service.status().is_none_or(|(_, holder)| holder != client) {
            assert!(Instant::now() < deadline, "{client} never got the speaker");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        task
    }

    #[tokio::test]
    async fn of_two_who_ask_together_one_is_refused_and_the_other_talks() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        let (url, seen) = recording_camera(PCMU_SPEAKER);
        let camera = CameraConfig::new("Gate", url);
        let (a, b) = tokio::join!(
            service.start(&camera, "web-1", TalkSource::Tone),
            service.start(&camera, "web-2", TalkSource::Tone),
        );
        assert_eq!(a.as_deref(), Ok("G.711 µ-law"));
        let refused = b.unwrap_err();
        assert!(refused.contains("through this camera"), "{refused}");
        assert_eq!(service.status(), Some((camera.id.clone(), "web-1".into())));
        assert_eq!(seen.lock().unwrap().setups().len(), 1, "one session only");
        service.stop("web-1");
        assert!(service.status().is_none());
    }

    #[tokio::test]
    async fn the_speaker_is_held_while_the_camera_is_connected_and_freed_by_letting_go() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        let camera = silent_camera();
        let first = starting(&service, &camera, "web-1").await;
        // Renewing never shortens the hold, and nobody else gets in or stops it.
        assert!(service.renew("web-1").is_ok());
        let left = service.lock().as_ref().map(|a| a.until - Instant::now());
        assert!(left.is_some_and(|left| left > START_TIMEOUT), "{left:?}");
        let other = CameraConfig::new("Yard", "rtsp://127.0.0.1:1/x");
        let busy = service.start(&other, "desk", TalkSource::Tone).await;
        assert!(busy.unwrap_err().contains("through a camera"));
        service.stop("desk");
        assert!(service.status().is_some());
        // Letting go ends the attempt long before the camera's time is up.
        let asked = Instant::now();
        service.stop("web-1");
        assert!(service.status().is_none());
        assert_eq!(first.await.unwrap().unwrap_err(), STOPPED_MEANWHILE);
        assert!(asked.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn letting_go_just_as_the_camera_is_ready_starts_nothing() {
        let service = TalkService::default();
        let late = service.reserve("cam", "web-1").unwrap();
        service.stop("web-1");
        let next = service.reserve("cam", "web-2").unwrap();
        assert!(!late.talking());
        assert_eq!(service.status(), Some(("cam".into(), "web-2".into())));
        // Once talking, the ordinary lease holds the speaker.
        assert!(next.talking());
        let left = service.lock().as_ref().map(|a| a.until - Instant::now());
        assert!(left.is_some_and(|left| left <= LEASE), "{left:?}");
    }

    #[tokio::test]
    async fn a_start_given_up_or_failed_frees_the_speaker_for_the_next() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        let camera = silent_camera();
        // The viewer left: the task waiting for the start is dropped.
        let gone = starting(&service, &camera, "web-1").await;
        let stop = service.lock().as_ref().map(|a| Arc::clone(&a.stop));
        gone.abort();
        assert!(gone.await.unwrap_err().is_cancelled());
        assert!(service.status().is_none());
        assert!(stop.unwrap().load(Ordering::SeqCst), "the attempt ends");
        // Not a camera with a speaker connection at all.
        let file = CameraConfig::new("Web", "http://127.0.0.1:1/x");
        assert!(service
            .start(&file, "web-1", TalkSource::Tone)
            .await
            .is_err());
        assert!(service.lock().is_none());
        let next = CameraConfig::new("Gate", recording_camera(PCMU_SPEAKER).0);
        assert!(service
            .start(&next, "web-2", TalkSource::Tone)
            .await
            .is_ok());
        service.stop("web-2");
    }

    #[tokio::test]
    async fn a_new_start_by_the_same_talker_ends_their_first_and_keeps_the_speaker() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        let camera = silent_camera();
        let first = starting(&service, &camera, "web-1").await;
        let next = CameraConfig::new("Gate", recording_camera(PCMU_SPEAKER).0);
        let second = service.start(&next, "web-1", TalkSource::Tone).await;
        assert_eq!(second.as_deref(), Ok("G.711 µ-law"));
        assert_eq!(first.await.unwrap().unwrap_err(), STOPPED_MEANWHILE);
        // The first one's end does not take the speaker from the second.
        assert_eq!(service.status(), Some((next.id.clone(), "web-1".into())));
        assert!(service.renew("web-1").is_ok());
        service.stop("web-1");
    }

    const PCMU_SPEAKER: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=audio 0 RTP/AVP 0\r\na=control:trackID=1\r\na=rtpmap:0 PCMU/8000\r\na=sendonly\r\n";
    const PCMA_SPEAKER: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=audio 0 RTP/AVP 8\r\na=control:trackID=1\r\na=rtpmap:8 PCMA/8000\r\na=sendonly\r\n";
    const AAC_SPEAKER: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=audio 0 RTP/AVP 97\r\na=control:trackID=1\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=sendonly\r\n";
    const VIDEO_ONLY: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=control:trackID=1\r\na=rtpmap:96 H264/90000\r\na=recvonly\r\n";
    const OPUS_SPEAKER: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=audio 0 RTP/AVP 111\r\na=control:trackID=1\r\na=rtpmap:111 OPUS/48000/2\r\na=sendonly\r\n";
    /// A video stream, then one speaker line listing AAC first, then G.711.
    const MIXED_SPEAKER: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=control:trackID=1\r\na=rtpmap:96 H264/90000\r\na=recvonly\r\nm=audio 0 RTP/AVP 97 0 8\r\na=control:trackID=2\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=fmtp:97 streamtype=5;profile-level-id=15;mode=AAC-hbr;config=1408;sizelength=13;indexlength=3;indexdeltalength=3\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\na=sendonly\r\n";
    const AAC_OR_ALAW: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=audio 0 RTP/AVP 97 8\r\na=control:trackID=1\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=rtpmap:8 PCMA/8000\r\na=sendonly\r\n";
    /// Two speaker lines: AAC (trackID=1), then G.711 µ-law (trackID=2).
    const AAC_LINE_THEN_G711: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=audio 0 RTP/AVP 97\r\na=control:trackID=1\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=sendonly\r\nm=audio 0 RTP/AVP 0\r\na=control:trackID=2\r\na=rtpmap:0 PCMU/8000\r\na=sendonly\r\n";
    /// Two speaker lines: G.711 µ-law (trackID=1), then AAC (trackID=2).
    const G711_LINE_THEN_AAC: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\nm=audio 0 RTP/AVP 0\r\na=control:trackID=1\r\na=rtpmap:0 PCMU/8000\r\na=sendonly\r\nm=audio 0 RTP/AVP 97\r\na=control:trackID=2\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=sendonly\r\n";

    #[test]
    fn codecs_have_encoders_and_names_and_sources_describe_themselves() {
        let alaw = back(Codec::Pcma, 8, 4000, 1);
        assert_eq!(encoder(&alaw).unwrap(), "alawenc ! rtppcmapay pt=8");
        assert_eq!(
            encoder_with(&back(Codec::Aac, 97, 16000, 1), Some("faac".into())).unwrap(),
            "faac ! aacparse ! audio/mpeg,mpegversion=4,stream-format=raw ! rtpmp4gpay pt=97"
        );
        assert_eq!(Codec::Pcmu.label(), "G.711 µ-law");
        assert_eq!(Codec::Pcma.label(), "G.711 A-law");
        assert_eq!(Codec::Aac.label(), "AAC");
        // Telephone rates are never sent lower than 8 kHz.
        let pipeline = sound_pipeline(&TalkSource::Microphone, &alaw).unwrap();
        assert!(pipeline.starts_with("autoaudiosrc !") && pipeline.contains("rate=8000"));
        let (_tx, rx) = std::sync::mpsc::channel();
        let samples = sound_pipeline(&TalkSource::Samples(rx), &alaw).unwrap();
        assert!(samples.contains("appsrc name=talk_in") && samples.contains("rate=48000"));
        assert!(TalkSource::Tone.launch().contains("440"));
    }

    #[tokio::test]
    async fn talking_needs_an_rtsp_camera_and_replaces_the_same_clients_session() {
        let service = Arc::new(TalkService::default());
        let file = CameraConfig::new("File", "file:///tmp/none.mp4");
        assert_eq!(
            TalkService::probe(&file).await.unwrap_err(),
            "talking needs an RTSP camera"
        );
        let stop = Arc::new(AtomicBool::new(false));
        *service.lock() = Some(Active {
            camera_id: "cam".into(),
            client_id: "desk".into(),
            until: Instant::now() + LEASE,
            stop: Arc::clone(&stop),
        });
        let error = service
            .start(&file, "desk", TalkSource::Tone)
            .await
            .unwrap_err();
        assert_eq!(error, "talking needs an RTSP camera");
        assert!(
            stop.load(Ordering::SeqCst),
            "the old session was ended first"
        );
        assert!(service.status().is_none());
        // Another client's wording does not name a camera it is not using.
        *service.lock() = Some(Active {
            camera_id: "other".into(),
            client_id: "desk".into(),
            until: Instant::now() + LEASE,
            stop: Arc::new(AtomicBool::new(false)),
        });
        let busy = service
            .start(
                &CameraConfig::new("Gate", "rtsp://127.0.0.1:1/x"),
                "web",
                TalkSource::Tone,
            )
            .await
            .unwrap_err();
        assert!(busy.contains("a camera"), "{busy}");
    }

    #[tokio::test]
    async fn a_probe_reports_the_speakers_codec_or_why_there_is_none() {
        let _ = gstreamer::init();
        for (sdp, expected) in [
            (Some(PCMU_SPEAKER), Ok("G.711 µ-law")),
            (Some(PCMA_SPEAKER), Ok("G.711 A-law")),
        ] {
            let camera = CameraConfig::new("Gate", mock_camera(sdp));
            assert_eq!(
                TalkService::probe(&camera).await.as_deref(),
                expected,
                "{sdp:?}"
            );
        }
        let opus = CameraConfig::new("Gate", mock_camera(Some(OPUS_SPEAKER)));
        let error = TalkService::probe(&opus).await.unwrap_err();
        assert!(
            error.contains("takes only OPUS sound") && error.contains("cannot send"),
            "{error}"
        );
        let video = CameraConfig::new("Gate", mock_camera(Some(VIDEO_ONLY)));
        let error = TalkService::probe(&video).await.unwrap_err();
        assert!(error.contains("no ONVIF audio backchannel"), "{error}");
        let missing = CameraConfig::new("Gate", mock_camera(None));
        assert!(TalkService::probe(&missing).await.is_err());
        let aac = CameraConfig::new("Gate", mock_camera(Some(AAC_SPEAKER)));
        let answer = TalkService::probe(&aac).await;
        if aac_here() {
            assert_eq!(answer.as_deref(), Ok("AAC"));
        } else {
            let error = answer.unwrap_err();
            assert!(error.contains("no AAC encoder"), "{error}");
            eprintln!("no AAC encoder here: AAC probe skipped");
        }
    }

    /// Whether this installation can send AAC (else AAC tests are skipped).
    fn aac_here() -> bool {
        let _ = gstreamer::init();
        encoder(&back(Codec::Aac, 97, 16000, 1)).is_ok()
    }

    /// Wait (at most 5 s) until `done`, keeping `client`'s talk lease.
    async fn wait_until(
        service: &TalkService,
        client: &str,
        what: &str,
        mut done: impl FnMut() -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            let _ = service.renew(client);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn a_line_listing_aac_first_uses_g711_and_aac_alone_uses_aac() {
        let _ = gstreamer::init();
        for (sdp, expected) in [
            (MIXED_SPEAKER, Ok("G.711 µ-law")),
            (AAC_OR_ALAW, Ok("G.711 A-law")),
        ] {
            let camera = CameraConfig::new("Gate", mock_camera(Some(sdp)));
            assert_eq!(
                TalkService::probe(&camera).await.as_deref(),
                expected,
                "{sdp}"
            );
        }
        if !aac_here() {
            eprintln!("no AAC encoder here: skipped");
            return;
        }
        let aac = CameraConfig::new("Gate", mock_camera(Some(AAC_SPEAKER)));
        assert_eq!(TalkService::probe(&aac).await.as_deref(), Ok("AAC"));
    }

    #[tokio::test]
    async fn separate_send_only_lines_use_g711_in_either_order() {
        let _ = gstreamer::init();
        for (sdp, g711_track) in [
            (AAC_LINE_THEN_G711, "trackID=2"),
            (G711_LINE_THEN_AAC, "trackID=1"),
        ] {
            let camera = CameraConfig::new("Gate", mock_camera(Some(sdp)));
            assert_eq!(
                TalkService::probe(&camera).await.as_deref(),
                Ok("G.711 µ-law"),
                "{sdp}"
            );
            // Only the G.711 line is set up (rtspsrc's stream id is the line's index).
            let service = Arc::new(TalkService::default());
            let (url, seen) = recording_camera(sdp);
            let camera = CameraConfig::new("Gate", url);
            let codec = service
                .start(&camera, "desk", TalkSource::Tone)
                .await
                .unwrap();
            assert_eq!(codec, "G.711 µ-law");
            wait_until(&service, "desk", "PLAY", || {
                seen.lock()
                    .unwrap()
                    .requests
                    .iter()
                    .any(|(method, _)| method == "PLAY")
            })
            .await;
            service.stop("desk");
            let setups = seen.lock().unwrap().setups();
            assert_eq!(setups.len(), 1, "{setups:?}");
            assert!(
                setups.iter().all(|url| url.ends_with(g711_track)),
                "{setups:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_aac_session_sends_the_cameras_payload_type() {
        let _ = gstreamer::init();
        if !aac_here() {
            eprintln!("no AAC encoder here: skipped");
            return;
        }
        let service = Arc::new(TalkService::default());
        let (url, seen) = recording_camera(AAC_SPEAKER);
        let camera = CameraConfig::new("Gate", url);
        let codec = service
            .start(&camera, "desk", TalkSource::Tone)
            .await
            .unwrap();
        assert_eq!(codec, "AAC");
        wait_until(&service, "desk", "5 AAC packets", || {
            seen.lock().unwrap().sound().len() >= 5
        })
        .await;
        let packets = seen.lock().unwrap().sound();
        for packet in &packets {
            assert_eq!(packet.pt, 97, "{packet:?}");
            // One whole AU each: AU-headers-length 16 bits, then a 13-bit
            // AU-size and a 3-bit AU-index.
            let header = packet.payload.get(..4).unwrap();
            assert_eq!(header.get(..2).unwrap(), [0x00, 0x10], "{packet:?}");
            let size = (usize::from(header[2]) << 5) | (usize::from(header[3]) >> 3);
            assert_eq!(size, packet.len - 12 - 4, "{packet:?}");
            assert!(packet.marker, "{packet:?}");
        }
        for pair in packets.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            let step = b.seq.wrapping_sub(a.seq);
            assert!((1..100).contains(&step), "{a:?} {b:?}");
            // One AAC frame is 1024 samples at the camera's 16 kHz clock.
            assert_eq!(
                b.timestamp.wrapping_sub(a.timestamp) % 1024,
                0,
                "{a:?} {b:?}"
            );
        }
        {
            let seen = seen.lock().unwrap();
            let setups = seen.setups();
            assert_eq!(setups.len(), 1, "{setups:?}");
            assert!(setups[0].ends_with("trackID=1"), "{setups:?}");
            let methods: Vec<&str> = seen.requests.iter().map(|(m, _)| m.as_str()).collect();
            let setup = methods.iter().position(|m| *m == "SETUP").unwrap();
            let play = methods.iter().position(|m| *m == "PLAY").unwrap();
            assert!(setup < play, "{methods:?}");
        }
        service.stop("desk");
        assert!(service.status().is_none());
    }

    #[tokio::test]
    async fn g711_from_a_mixed_line_is_sent_with_its_own_payload_type() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        let (url, seen) = recording_camera(MIXED_SPEAKER);
        let camera = CameraConfig::new("Gate", url);
        let codec = service
            .start(&camera, "desk", TalkSource::Tone)
            .await
            .unwrap();
        assert_eq!(codec, "G.711 µ-law");
        wait_until(&service, "desk", "5 G.711 packets", || {
            seen.lock().unwrap().sound().len() >= 5
        })
        .await;
        let packets = seen.lock().unwrap().sound();
        assert!(packets.iter().all(|p| p.pt == 0), "{packets:?}");
        let setups = seen.lock().unwrap().setups();
        assert_eq!(setups.len(), 1, "{setups:?}");
        assert!(setups[0].ends_with("trackID=2"), "{setups:?}");
        service.stop("desk");
    }

    #[tokio::test]
    async fn portal_samples_reach_an_aac_speaker() {
        let _ = gstreamer::init();
        if !aac_here() {
            eprintln!("no AAC encoder here: skipped");
            return;
        }
        let service = Arc::new(TalkService::default());
        let (url, seen) = recording_camera(AAC_SPEAKER);
        let camera = CameraConfig::new("Gate", url);
        let (samples, input) = std::sync::mpsc::channel();
        let codec = service
            .start(&camera, "web-1", TalkSource::Samples(input))
            .await
            .unwrap();
        assert_eq!(codec, "AAC");
        // About a second of 48 kHz mono, in 20 ms chunks.
        for n in 0..50i16 {
            let chunk: Vec<i16> = (0..960i16).map(|i| (i % 64 - 32) * 200 + n).collect();
            samples.send(chunk).unwrap();
            let _ = service.renew("web-1");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        wait_until(&service, "web-1", "AAC packets from pushed samples", || {
            seen.lock().unwrap().sound().len() >= 5
        })
        .await;
        assert!(seen.lock().unwrap().sound().iter().all(|p| p.pt == 97));
        // The portal closing its side ends the session.
        drop(samples);
        let deadline = Instant::now() + Duration::from_secs(10);
        while service.status().is_some() {
            assert!(Instant::now() < deadline, "the session never ended");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn a_talk_failure_ends_only_that_session() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        // A camera NeuroWatch cannot send to, one that hangs up at once and one
        // with no speaker: each start fails with its reason and leaves nothing behind.
        let hang_up = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    drop(stream);
                }
            });
            format!("rtsp://127.0.0.1:{port}/cam")
        };
        for url in [
            mock_camera(Some(OPUS_SPEAKER)),
            hang_up,
            mock_camera(Some(VIDEO_ONLY)),
        ] {
            let camera = CameraConfig::new("Gate", url);
            let error = service
                .start(&camera, "desk", TalkSource::Tone)
                .await
                .unwrap_err();
            assert!(!error.is_empty());
            assert!(service.status().is_none(), "{error}");
        }
        // The service still talks to the next camera.
        let camera = CameraConfig::new("Gate", recording_camera(PCMU_SPEAKER).0);
        let codec = service
            .start(&camera, "desk", TalkSource::Tone)
            .await
            .unwrap();
        assert_eq!(codec, "G.711 µ-law");
        service.stop("desk");
        assert!(service.status().is_none());
    }

    #[tokio::test]
    async fn a_talk_session_starts_renews_and_stops_on_the_clients_say_so() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        let camera = CameraConfig::new("Gate", recording_camera(PCMU_SPEAKER).0);
        let codec = service
            .start(&camera, "desk", TalkSource::Tone)
            .await
            .unwrap();
        assert_eq!(codec, "G.711 µ-law");
        assert!(service.renew("desk").is_ok());
        service.stop("desk");
        assert!(service.status().is_none());
        assert!(service.renew("desk").is_err());
    }

    #[tokio::test]
    async fn pushed_samples_end_the_session_when_the_sender_closes() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        let camera = CameraConfig::new("Gate", recording_camera(PCMA_SPEAKER).0);
        let (samples, input) = std::sync::mpsc::channel();
        let codec = service
            .start(&camera, "web-1", TalkSource::Samples(input))
            .await
            .unwrap();
        assert_eq!(codec, "G.711 A-law");
        samples.send(vec![0i16; 960]).unwrap();
        samples.send(vec![100i16; 960]).unwrap();
        drop(samples);
        // End of the pushed sound ends the session.
        let deadline = Instant::now() + Duration::from_secs(10);
        while service.status().is_some() {
            assert!(Instant::now() < deadline, "the session never ended");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn talking_starts_only_once_the_camera_takes_the_sound() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        // It describes a speaker and refuses to set it up.
        let camera = CameraConfig::new("Gate", mock_camera(Some(PCMU_SPEAKER)));
        let error = service
            .start(&camera, "desk", TalkSource::Tone)
            .await
            .unwrap_err();
        assert!(error.contains("refused the sound"), "{error}");
        assert!(service.status().is_none());
        assert_eq!(service.known(&camera).speaker, Speaker::Unknown);
        // When it does start, the camera has answered PLAY.
        let (url, seen) = recording_camera(PCMU_SPEAKER);
        let camera = CameraConfig::new("Gate", url);
        service
            .start(&camera, "desk", TalkSource::Tone)
            .await
            .unwrap();
        let played = |seen: &Seen| seen.requests.iter().any(|(m, _)| m == "PLAY");
        assert!(played(&seen.lock().unwrap()));
        service.stop("desk");
    }

    #[tokio::test]
    async fn a_session_number_with_a_space_is_tried_again() {
        let _ = gstreamer::init();
        let service = Arc::new(TalkService::default());
        let (url, seen) = padding_camera(PCMU_SPEAKER, 2);
        let camera = CameraConfig::new("Gate", url);
        let codec = service
            .start(&camera, "desk", TalkSource::Tone)
            .await
            .unwrap();
        assert_eq!(codec, "G.711 µ-law");
        wait_until(&service, "desk", "sound", || {
            !seen.lock().unwrap().sound().is_empty()
        })
        .await;
        service.stop("desk");
    }

    #[tokio::test]
    async fn asking_sets_nothing_up_and_the_answer_is_remembered() {
        let _ = gstreamer::init();
        let service = TalkService::default();
        let (url, seen) = recording_camera(PCMU_SPEAKER);
        let camera = CameraConfig::new("Gate", url);
        assert_eq!(service.known(&camera).speaker, Speaker::Unknown);
        assert_eq!(service.check(&camera).await.as_deref(), Ok("G.711 µ-law"));
        assert!(seen.lock().unwrap().setups().is_empty());
        let known = service.known(&camera);
        assert_eq!(known.speaker, Speaker::Yes);
        assert_eq!(known.codec.as_deref(), Some("G.711 µ-law"));
        let video = CameraConfig::new("Yard", mock_camera(Some(VIDEO_ONLY)));
        assert!(service.check(&video).await.is_err());
        assert_eq!(service.known(&video).speaker, Speaker::No);
        // A camera that is not there says nothing about its speaker.
        let gone = CameraConfig::new("Gone", "rtsp://127.0.0.1:1/x");
        assert!(service.check(&gone).await.is_err());
        assert_eq!(service.known(&gone).speaker, Speaker::Unknown);
    }

    #[tokio::test]
    async fn the_format_chosen_for_a_camera_is_the_one_sent() {
        let _ = gstreamer::init();
        if !aac_here() {
            eprintln!("no AAC encoder here: skipped");
            return;
        }
        let service = Arc::new(TalkService::default());
        let (url, seen) = recording_camera(MIXED_SPEAKER);
        let camera = CameraConfig::new("Gate", url);
        let known = service
            .choose(&camera, Some(Format::Aac), None)
            .await
            .unwrap();
        assert_eq!(known.format, Format::Aac);
        let codec = service
            .start(&camera, "desk", TalkSource::Tone)
            .await
            .unwrap();
        assert_eq!(codec, "AAC");
        wait_until(&service, "desk", "AAC packets", || {
            seen.lock().unwrap().sound().len() >= 3
        })
        .await;
        assert!(seen.lock().unwrap().sound().iter().all(|p| p.pt == 97));
        service.stop("desk");
    }

    #[tokio::test]
    async fn a_camera_that_takes_sound_only_beside_its_video_gets_both() {
        let _ = gstreamer::init();
        for way in [Way::Automatic, Way::Video] {
            let service = Arc::new(TalkService::default());
            let (url, seen) = video_first_camera(MIXED_SPEAKER);
            let camera = CameraConfig::new("Gate", url);
            service.choose(&camera, None, Some(way)).await.unwrap();
            service
                .start(&camera, "desk", TalkSource::Tone)
                .await
                .unwrap();
            // It goes on while the camera's video arrives and is thrown away.
            wait_until(&service, "desk", "a second of sound", || {
                let seen = seen.lock().unwrap();
                seen.rtp.iter().filter(|p| p.pt == 0).count() >= 40
            })
            .await;
            assert!(service.status().is_some(), "{way:?}");
            service.stop("desk");
            let setups = seen.lock().unwrap().setups();
            let last: Vec<bool> = setups
                .iter()
                .rev()
                .take(2)
                .map(|url| url.ends_with("trackID=2"))
                .collect();
            assert_eq!(last, [true, false], "video, then the speaker: {setups:?}");
            // Chosen, it is not refused first.
            assert_eq!(setups.len() == 2, way == Way::Video, "{setups:?}");
        }
    }

    #[tokio::test]
    async fn a_doorbell_gets_1024_samples_a_packet_at_timestamp_0() {
        let _ = gstreamer::init();
        for (format, pt) in [(Format::Automatic, 0), (Format::Pcma, 8)] {
            let service = Arc::new(TalkService::default());
            let (url, seen) = recording_camera(MIXED_SPEAKER);
            let camera = CameraConfig::new("Door", url);
            let chosen = service.choose(&camera, Some(format), Some(Way::Doorbell));
            assert_eq!(chosen.await.unwrap().way, Way::Doorbell);
            service
                .start(&camera, "desk", TalkSource::Tone)
                .await
                .unwrap();
            wait_until(&service, "desk", "3 packets", || {
                seen.lock().unwrap().sound().len() >= 3
            })
            .await;
            service.stop("desk");
            let packets = seen.lock().unwrap().sound();
            for packet in &packets {
                assert_eq!((packet.pt, packet.timestamp), (pt, 0), "{packet:?}");
                assert!(packet.marker, "{packet:?}");
            }
            for packet in packets.iter().take(3) {
                assert_eq!(packet.len, 12 + 1024, "{packet:?}");
            }
        }
    }
}
