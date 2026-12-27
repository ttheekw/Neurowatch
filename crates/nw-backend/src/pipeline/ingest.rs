//! Per-camera ingest: the camera's status and its recording, never decoding.
//!
//! One [`IngestSupervisor`] runs for every configured camera, independent of
//! the desktop view ([`super::supervisor`], which decodes only while a desktop
//! view shows the camera) and of browser live view:
//!
//! - **Recording**: the camera's main stream is received, depayloaded and
//!   parsed, and written as it is to segmented Matroska files. By default
//!   the recorder subscribes to the camera's shared connection
//!   (`crate::streams`, [`shared`]); `NW_STREAM_HUB=0` records on a
//!   connection of its own ([`super::builder::encoded_recording_pipeline`]).
//!   Access units counted at `ingest_tap` are the camera's liveness, and its
//!   caps give codec and size. The camera's audio track, when Matroska
//!   stores it as it is, is recorded next to the video. If a recording with
//!   audio fails before any segment opened (a camera that describes audio
//!   but never sends it stalls the muxer), the next attempts record video
//!   only.
//! - **Not recording**: no media is received. Every
//!   [`METADATA_INTERVAL`] a metadata check asks the camera to describe its
//!   stream (RTSP DESCRIBE and SETUP, no PLAY), or checks that a non-RTSP
//!   source's port, device or file is there.
//!
//! Published status keeps the camera status contract: `connecting`,
//! `streaming`, `recording_ready` (a recording segment is open),
//! `reconnecting`, and `offline` from the third consecutive failure on.
//!
//! The status is the camera's. Whether its video reaches a file is reported
//! apart, in [`crate::recording::progress`]: every buffer written, every
//! file opened and completed, and each failure of the recording itself (the
//! drive, a writer that takes video and writes nothing). Such a failure
//! leaves the camera `streaming` and makes its recording `failed` from the
//! third in a row.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer::prelude::*;
use nw_core::camera::{CameraConfig, CameraId, Transport};
use nw_core::event::NeuroEvent;
use nw_core::traits::EventBus;
use tokio::sync::watch;

use super::builder;
use super::capture::{capture_device, CaptureDevice};
use super::supervisor::{
    backoff_slice, codec_from_structure, failure_status, probe_source, refused_credentials,
    resolution_from_structure, retry_delay, StreamInfo, CERTIFICATE_CHANGED, NO_FRAME_TIMEOUT,
    OFFLINE_AFTER_FAILURES, UNAUTHORIZED,
};
use crate::recording::progress::{Progress, WriteWatch};
use crate::stats::HealthCounters;

mod shared;

/// Longest a recording may take video in while nothing reaches its file.
/// Longer than the longest wait for a keyframe (the camera connection's
/// `KEYFRAME_TIMEOUT`, which asserts it): a run's first write waits for its
/// first group of pictures to end.
pub(crate) const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(90);

/// How often a camera that nobody records is asked to describe its stream.
pub const METADATA_INTERVAL: Duration = Duration::from_secs(30);
/// Longest wait for a camera to describe its stream.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(10);
/// After the video track, how long to wait for an audio track to be described.
const AUDIO_DESCRIBE_GRACE: Duration = Duration::from_millis(1500);
/// Bound on finishing the open recording segment when stopping.
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest single sleep, so a stop is observed promptly.
const POLL_SLICE: Duration = Duration::from_millis(100);

enum Attempt {
    Stopped,
    /// The camera answered; check again after the metadata interval.
    Healthy,
    Failed {
        reason: String,
        delivered: bool,
    },
    /// The recording itself failed while the camera delivered video: the
    /// drive, or a writer that takes video in and writes nothing.
    RecordingFailed {
        reason: String,
    },
}

pub struct IngestSupervisor {
    cam_id: CameraId,
    /// The camera with its main stream URL: what is recorded and checked.
    source: CameraConfig,
    recording: Option<(String, u32)>,
    event_bus: Arc<dyn EventBus>,
    stop_rx: watch::Receiver<bool>,
    state_tx: watch::Sender<String>,
    stream_info_tx: watch::Sender<StreamInfo>,
    health: Option<Arc<HealthCounters>>,
    /// Optional consumer of the recorded keyframes (see [`crate::taps`]).
    keyframes: Option<Arc<dyn crate::taps::KeyframeSink>>,
    /// Shared with the camera's desktop view: whoever gets data first ends
    /// the other's backoff.
    reachability: Option<Arc<super::reachability::Reachability>>,
    metadata_interval: Duration,
    failures: u32,
    /// The last attempt failed on the username or password: the status stays
    /// "unauthorized" while it retries, until the camera lets it in.
    refused: bool,
    /// The camera's audio track label, once described (`Some(None)`: none).
    audio: Option<Option<String>>,
    /// Recording with audio failed before a segment opened: record video only.
    audio_failed: bool,
    /// Whether the current recording attempt opened a segment.
    segment_opened: bool,
    /// Shared camera connections (the recording subscribes to one).
    hubs: Arc<crate::streams::StreamHubs>,
    /// Record through the shared connection (else a dedicated one).
    shared: bool,
    /// A run without sound is not restarted to pick sound up before this.
    sound_retry_at: Instant,
    /// The camera's timestamps do not advance: runs are stamped by arrival.
    stamp_by_arrival: bool,
    /// When the stream's format changed lately (a format that keeps changing).
    format_changes: std::collections::VecDeque<Instant>,
    /// The warning last reported about this recording.
    warned: Option<String>,
    /// What the recording wrote, for the status and the watchdog.
    progress: Arc<Progress>,
    /// Instead of [`WRITE_STALL_TIMEOUT`] (tests).
    write_stall: Duration,
    /// Where each segment goes with several recording drives
    /// (`crate::recording::pool`).
    placement: Option<Arc<crate::recording::pool::Placement>>,
}

impl IngestSupervisor {
    pub fn new(
        source: CameraConfig,
        event_bus: Arc<dyn EventBus>,
        stop_rx: watch::Receiver<bool>,
        state_tx: watch::Sender<String>,
        stream_info_tx: watch::Sender<StreamInfo>,
    ) -> Self {
        // A camera with privacy masks is recorded from its shared connection
        // (the only one that masks it) whatever `NW_STREAM_HUB` says.
        let shared = crate::streams::enabled_for(&source);
        Self {
            cam_id: source.id.clone(),
            source,
            recording: None,
            event_bus,
            stop_rx,
            state_tx,
            stream_info_tx,
            health: None,
            keyframes: None,
            reachability: None,
            metadata_interval: METADATA_INTERVAL,
            failures: 0,
            refused: false,
            audio: None,
            audio_failed: false,
            segment_opened: false,
            hubs: Arc::default(),
            shared,
            sound_retry_at: Instant::now(),
            stamp_by_arrival: false,
            format_changes: std::collections::VecDeque::new(),
            warned: None,
            progress: Arc::default(),
            write_stall: WRITE_STALL_TIMEOUT,
            placement: None,
        }
    }

    #[cfg(test)]
    fn with_write_stall(mut self, limit: Duration) -> Self {
        self.write_stall = limit;
        self
    }

    #[cfg(test)]
    fn with_shared_connection(mut self, shared: bool) -> Self {
        self.shared = shared;
        self
    }

    /// Share camera connections through `hubs` (the backend's registry).
    pub fn with_stream_hubs(mut self, hubs: Arc<crate::streams::StreamHubs>) -> Self {
        self.hubs = hubs;
        self
    }

    /// Record the main stream into `storage_path` in `segment_minutes` segments.
    pub fn with_recording(mut self, storage_path: String, segment_minutes: u32) -> Self {
        self.recording = Some((storage_path, segment_minutes));
        self
    }

    /// Follow the camera's place among several recording drives at each segment.
    pub fn with_placement(mut self, placement: Arc<crate::recording::pool::Placement>) -> Self {
        self.placement = Some(placement);
        self
    }

    /// The segment writers' view of the camera's place (`builder::file_segments_by_day`).
    pub(crate) fn segment_placement(
        &self,
    ) -> Option<(Arc<crate::recording::pool::Placement>, String)> {
        self.placement
            .as_ref()
            .map(|placement| (Arc::clone(placement), self.cam_id.to_string()))
    }

    pub fn with_health_counters(mut self, counters: Arc<HealthCounters>) -> Self {
        self.progress = Arc::clone(&counters.recording);
        self.health = Some(counters);
        self
    }

    /// Keep each recorded keyframe (a reference, not a copy) in `store`, so a
    /// portal thumbnail decodes one picture instead of running a decoder.
    /// Share "the camera answered" with the camera's desktop view.
    pub fn with_reachability(
        mut self,
        reachability: Arc<super::reachability::Reachability>,
    ) -> Self {
        self.reachability = Some(reachability);
        self
    }

    pub fn with_keyframes(mut self, store: Arc<dyn crate::taps::KeyframeSink>) -> Self {
        self.keyframes = Some(store);
        self
    }

    #[cfg(test)]
    pub fn with_metadata_interval(mut self, interval: Duration) -> Self {
        self.metadata_interval = interval;
        self
    }

    /// Entry point; runs on a dedicated blocking thread until stopped.
    pub fn run(mut self) {
        tracing::info!(cam_id = %self.cam_id, recording = self.recording.is_some(), "Ingest started");
        self.publish_state("connecting");
        loop {
            if self.stopped() {
                break;
            }
            let attempt = if self.recording.is_some() && self.shared {
                self.record_shared()
            } else if self.recording.is_some() {
                self.record()
            } else {
                self.check()
            };
            let (wait, after_failure) = match attempt {
                Attempt::Stopped => break,
                Attempt::Healthy => {
                    self.failures = 0;
                    self.refused = false;
                    (self.metadata_interval, false)
                }
                Attempt::Failed { reason, delivered } => {
                    // The file could not be written (a full disk): not the
                    // camera's fault. Its video reaching the tap is no
                    // success, and its answering must not end the wait.
                    let storage = super::supervisor::storage_write_failed(&reason);
                    if delivered && !storage {
                        self.failures = 0;
                    }
                    if storage {
                        self.progress
                            .failed(&super::supervisor::storage_failure_text(
                                &super::sanitize_credentials(&reason),
                            ));
                    }
                    let attempt = self.failures;
                    self.failures = self.failures.saturating_add(1);
                    let status = self.failed_status(&reason);
                    tracing::warn!(cam_id = %self.cam_id, attempt = self.failures, reason = %super::sanitize_credentials(&reason), "Ingest attempt failed");
                    self.publish_state(status);
                    self.notify_state(status, Some(&super::sanitize_credentials(&reason)));
                    if storage {
                        (super::supervisor::STORAGE_RETRY, false)
                    } else {
                        (retry_delay(attempt, &reason, &self.cam_id), true)
                    }
                }
                Attempt::RecordingFailed { reason } => {
                    let reason = super::sanitize_credentials(&reason);
                    let storage = super::supervisor::storage_write_failed(&reason);
                    let failures = self.progress.failed(&if storage {
                        super::supervisor::storage_failure_text(&reason)
                    } else {
                        reason.clone()
                    });
                    tracing::warn!(cam_id = %self.cam_id, attempt = failures, reason = %reason, "Recording attempt failed");
                    // The camera delivered video: its status is not the
                    // recording's, and its answering must not end the wait.
                    self.publish_state("streaming");
                    self.notify_state("streaming", Some(&reason));
                    let wait = if storage {
                        super::supervisor::STORAGE_RETRY
                    } else {
                        retry_delay(failures.saturating_sub(1), &reason, &self.cam_id)
                    };
                    (wait, false)
                }
            };
            if !self.rest(wait, after_failure) {
                break;
            }
        }
        self.publish_state("offline");
        tracing::info!(cam_id = %self.cam_id, "Ingest stopped");
    }

    /// Whether to stop. Every loop of the recorder asks this, so it is also
    /// its heartbeat: a thread that hangs stops asking.
    fn stopped(&self) -> bool {
        self.progress.beat();
        *self.stop_rx.borrow() || self.stop_rx.has_changed().is_err()
    }

    /// Count each buffer that reaches a segment file of `pipeline`. The
    /// writer announces every file sink it makes (one per segment).
    fn count_written(&self, pipeline: &gstreamer::Pipeline) {
        let Some(writer) = pipeline.by_name(builder::RECORDING_MUX) else {
            return;
        };
        let progress = Arc::clone(&self.progress);
        writer.connect("sink-added", false, move |values| {
            let sink = values.get(1)?.get::<gstreamer::Element>().ok()?;
            let pad = sink.static_pad("sink")?;
            let progress = Arc::clone(&progress);
            pad.add_probe(
                gstreamer::PadProbeType::BUFFER | gstreamer::PadProbeType::BUFFER_LIST,
                move |_, _| {
                    progress.wrote();
                    gstreamer::PadProbeReturn::Ok
                },
            );
            None
        });
    }

    /// A message from the segment writer: a file opened or was completed.
    /// `true` when it was the run's first file.
    fn segment_message(&mut self, element: &gstreamer::message::Element, open: bool) -> bool {
        match element.structure().map(|s| s.name().as_str()) {
            Some("splitmuxsink-fragment-opened") => {
                self.progress.file_opened();
                if !open {
                    self.segment_opened = true;
                    tracing::info!(cam_id = %self.cam_id, "Recording segment opened");
                    return true;
                }
            }
            Some("splitmuxsink-fragment-closed") => self.progress.file_closed(),
            _ => {}
        }
        false
    }

    /// The failure of a run whose video no longer reaches its file.
    fn write_stalled(&self) -> Attempt {
        Attempt::RecordingFailed {
            reason: format!(
                "Recording is not being written: the camera's video arrives and \
                 nothing reached the file for {} s",
                self.write_stall.as_secs()
            ),
        }
    }

    /// Sleep for `wait` in slices; `false` once stopped. A backoff after a
    /// failure (`after_failure`) ends early when the camera's desktop view
    /// gets data: the camera is back, so retry now.
    fn rest(&self, wait: Duration, after_failure: bool) -> bool {
        let until = Instant::now() + wait;
        let answers = self
            .reachability
            .as_ref()
            .filter(|_| after_failure)
            .map(|r| (r, r.mark()));
        while let Some(slice) = backoff_slice(until, Instant::now()) {
            if self.stopped() {
                return false;
            }
            if answers.is_some_and(|(r, mark)| r.answered_since(mark)) {
                tracing::info!(cam_id = %self.cam_id, "Camera answered its desktop view; retrying now");
                break;
            }
            std::thread::sleep(slice);
        }
        !self.stopped()
    }

    fn publish_state(&self, state: &str) {
        let changed = self.state_tx.send_if_modified(|current| {
            if current == state {
                return false;
            }
            *current = state.to_owned();
            true
        });
        if changed && matches!(state, "streaming" | "recording_ready") {
            if let Some(reachability) = &self.reachability {
                reachability.answered();
            }
        }
        if let Some(health) = &self.health {
            health.set_state(state);
        }
    }

    fn publish_stream_info(&self, info: StreamInfo) {
        self.stream_info_tx.send_if_modified(|current| {
            if *current == info {
                return false;
            }
            *current = info;
            true
        });
    }

    fn notify_state(&self, state: &str, detail: Option<&str>) {
        self.event_bus.publish(NeuroEvent::PipelineState {
            cam_id: self.cam_id.clone(),
            state: state.into(),
            detail: detail.map(String::from),
        });
    }

    /// The status after a failed attempt for `reason`.
    fn failed_status(&mut self, reason: &str) -> &'static str {
        let changed_certificate = crate::camera_tls::certificate_changed(reason);
        self.refused = changed_certificate || refused_credentials(reason);
        if changed_certificate {
            CERTIFICATE_CHANGED
        } else if self.refused {
            UNAUTHORIZED
        } else {
            failure_status(self.failures)
        }
    }

    fn announce_attempt(&self) {
        // A refused password stays shown while it retries.
        if !self.refused && self.failures < OFFLINE_AFTER_FAILURES {
            // Once offline, stay offline until the camera answers again.
            self.publish_state(if self.failures > 0 {
                "reconnecting"
            } else {
                "connecting"
            });
        }
    }

    // -- recording ---------------------------------------------------------------

    fn record(&mut self) -> Attempt {
        let failed = |reason: String| Attempt::Failed {
            reason,
            delivered: false,
        };
        if let Err(reason) = probe_source(&self.source.url) {
            return failed(reason);
        }
        let Some((storage_path, segment_minutes)) = self.recording.clone() else {
            return failed("not recording".into());
        };
        let with_audio = self.recordable_audio();
        let Some(description) = builder::encoded_recording_pipeline(
            &self.source,
            &self.cam_id,
            &storage_path,
            segment_minutes,
            with_audio,
        ) else {
            return failed("this source has no compressed video to record".into());
        };
        self.announce_attempt();
        self.segment_opened = false;
        let attempt = match builder::build(&description) {
            Ok(pipeline) => {
                // Each segment into the folder of the day it is written (a run can last days).
                builder::file_segments_by_day(&pipeline, self.segment_placement());
                self.run_recording(&pipeline)
            }
            Err(error) => failed(error.to_string()),
        };
        if with_audio
            && !self.segment_opened
            && matches!(
                attempt,
                Attempt::Failed { .. } | Attempt::RecordingFailed { .. }
            )
        {
            self.audio_failed = true;
            tracing::warn!(cam_id = %self.cam_id, "Recording with audio did not start; recording video only");
        }
        attempt
    }

    /// Whether to record the camera's audio: an RTSP camera that describes
    /// an audio track Matroska stores as it is, unless that failed before.
    fn recordable_audio(&mut self) -> bool {
        let url = &self.source.url;
        if self.audio_failed || !(url.starts_with("rtsp://") || url.starts_with("rtsps://")) {
            return false;
        }
        if self.audio.is_none() {
            // A camera that cannot describe itself is still recorded (video).
            match describe(&self.source) {
                Ok(info) => {
                    if let Some(label) = &info.audio {
                        tracing::info!(cam_id = %self.cam_id, audio = %label, "Camera sends audio");
                    }
                    self.audio = Some(info.audio);
                }
                Err(reason) => {
                    tracing::debug!(cam_id = %self.cam_id, reason = %super::sanitize_credentials(&reason), "Could not describe the camera's audio");
                    return false;
                }
            }
        }
        self.audio
            .as_ref()
            .and_then(Option::as_deref)
            .is_some_and(super::audio::recordable)
    }

    /// Run a built recording pipeline until it fails or the ingest stops.
    fn run_recording(&mut self, pipeline: &gstreamer::Pipeline) -> Attempt {
        let Some(tap) = pipeline.by_name("ingest_tap") else {
            return Attempt::Failed {
                reason: "recording pipeline has no ingest tap".into(),
                delivered: false,
            };
        };
        let units = self.count_at_tap(&tap);
        self.count_written(pipeline);
        warn_when_the_writer_falls_behind(pipeline, &self.cam_id);
        let outcome = self.watch_recording(pipeline, &tap, &units);
        let _ = pipeline.set_state(gstreamer::State::Null);
        let _ = pipeline.state(Some(gstreamer::ClockTime::from_seconds(5)));
        outcome
    }

    /// Count units reaching the writer (the camera's liveness), and hand
    /// each keyframe on (a reference, not a copy).
    fn count_at_tap(&self, tap: &gstreamer::Element) -> Arc<AtomicU64> {
        let units = Arc::new(AtomicU64::new(0));
        if let Some(src) = tap.static_pad("src") {
            let (counter, health) = (Arc::clone(&units), self.health.clone());
            // Kept under the camera's masks too, so a picture cached before
            // they changed is never served after (`privacy::picture_cache_id`).
            let (keyframes, cam_id) = (
                self.keyframes.clone(),
                crate::streams::privacy::picture_cache_id(&self.source),
            );
            src.add_probe(gstreamer::PadProbeType::BUFFER, move |pad, info| {
                counter.fetch_add(1, Ordering::Relaxed);
                if let Some(health) = &health {
                    health.record_ingested();
                }
                if let (Some(store), Some(buffer)) = (&keyframes, info.buffer()) {
                    if !buffer.flags().contains(gstreamer::BufferFlags::DELTA_UNIT) {
                        if let Some(caps) = pad.current_caps() {
                            store.record(&cam_id, caps, buffer.to_owned());
                        }
                    }
                }
                gstreamer::PadProbeReturn::Ok
            });
        }
        units
    }

    fn watch_recording(
        &mut self,
        pipeline: &gstreamer::Pipeline,
        tap: &gstreamer::Element,
        units: &AtomicU64,
    ) -> Attempt {
        let failed = |reason: &str, units: &AtomicU64| Attempt::Failed {
            reason: reason.to_owned(),
            delivered: units.load(Ordering::Relaxed) > 0,
        };
        if pipeline.set_state(gstreamer::State::Playing).is_err() {
            return failed("recording pipeline would not start", units);
        }
        let Some(bus) = pipeline.bus() else {
            return failed("recording pipeline has no bus", units);
        };
        let mut segment_open = false;
        let mut info_complete = false;
        let mut last_units = 0;
        let mut last_progress = Instant::now();
        let mut writes = WriteWatch::new(self.write_stall, self.progress.written());
        loop {
            if self.stopped() {
                finalize(pipeline, &self.cam_id);
                return Attempt::Stopped;
            }
            let delivered = units.load(Ordering::Relaxed);
            let now = Instant::now();
            if writes.stalled(delivered, self.progress.written(), now) {
                finalize(pipeline, &self.cam_id);
                return self.write_stalled();
            }
            if writes.recovered(now) {
                self.progress.recovered();
            }
            if delivered != last_units {
                if last_units == 0 {
                    self.failures = 0;
                    let status = if segment_open {
                        "recording_ready"
                    } else {
                        "streaming"
                    };
                    self.publish_state(status);
                    self.notify_state(status, None);
                }
                last_units = delivered;
                last_progress = Instant::now();
            } else if last_progress.elapsed() >= NO_FRAME_TIMEOUT {
                finalize(pipeline, &self.cam_id);
                return failed(
                    if delivered == 0 {
                        "No video received from camera"
                    } else {
                        "Video stopped arriving from camera"
                    },
                    units,
                );
            }
            if !info_complete {
                if let Some(mut info) = tap_stream_info(tap) {
                    info_complete = info.resolution.is_some();
                    info.audio = self.audio.clone().flatten();
                    self.publish_stream_info(info);
                }
            }
            let Some(message) = bus.timed_pop(gstreamer::ClockTime::from_mseconds(
                POLL_SLICE.as_millis() as u64 * 5,
            )) else {
                continue;
            };
            match message.view() {
                gstreamer::MessageView::Error(error) => {
                    return failed(
                        &format!("{}: {}", error.error(), error.debug().unwrap_or_default()),
                        units,
                    );
                }
                gstreamer::MessageView::Eos(_) => {
                    // A file source ended (it restarts at once) or a camera
                    // closed the stream (it reconnects with backoff).
                    return failed("Stream ended (EOS)", units);
                }
                // A file opened or was completed; the guard is true for the
                // run's first file.
                gstreamer::MessageView::Element(element)
                    if self.segment_message(element, segment_open) =>
                {
                    segment_open = true;
                    if last_units > 0 {
                        self.publish_state("recording_ready");
                        self.notify_state("recording_ready", None);
                    }
                }
                _ => {}
            }
        }
    }

    // -- metadata check ------------------------------------------------------------

    /// Before a metadata check: [`Self::announce_attempt`], except for the
    /// routine re-check of a camera that answered the last one. It stays
    /// `streaming`: every 30 s it read `connecting` for as long as the camera
    /// took to describe itself, which the portal showed (a remote camera:
    /// seconds, and a report lasts 10 s at least).
    fn announce_check(&self) {
        if self.failures == 0 && self.state_tx.borrow().as_str() == "streaming" {
            return;
        }
        self.announce_attempt();
    }

    fn check(&mut self) -> Attempt {
        let url = self.source.url.clone();
        let failed = |reason: String| Attempt::Failed {
            reason,
            delivered: false,
        };
        let outcome = if url.starts_with("rtsp://") || url.starts_with("rtsps://") {
            if let Err(reason) = probe_source(&url) {
                return failed(reason);
            }
            self.announce_check();
            describe(&self.source).map(Some)
        } else if url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("rtmp://")
        {
            probe_source(&url).map(|()| None)
        } else if let Some(device @ CaptureDevice::MediaFoundation(_)) = capture_device(&url) {
            // Not a path: a Windows USB camera is checked by its address.
            device.check().map(|()| None)
        } else if std::path::Path::new(&url).exists() {
            Ok(None)
        } else {
            Err("Camera device or file not found".to_owned())
        };
        match outcome {
            Ok(info) => {
                if let Some(info) = info {
                    self.publish_stream_info(info);
                }
                if self.state_tx.borrow().as_str() != "streaming" {
                    self.notify_state("streaming", None);
                }
                self.publish_state("streaming");
                Attempt::Healthy
            }
            Err(reason) => failed(reason),
        }
    }
}

/// Codec and size from the caps reaching the recording's tap, once known.
fn tap_stream_info(tap: &gstreamer::Element) -> Option<StreamInfo> {
    let caps = tap.static_pad("sink")?.current_caps()?;
    let structure = caps.structure(0)?;
    Some(StreamInfo {
        codec: codec_from_structure(structure)?,
        resolution: resolution_from_structure(structure),
        audio: None,
    })
}

/// Give `splitmuxsink` a bounded chance to finish the open segment, so the
/// last file keeps its index and duration.
fn finalize(pipeline: &gstreamer::Pipeline, cam_id: &str) {
    if !pipeline.send_event(gstreamer::event::Eos::new()) {
        return;
    }
    let Some(bus) = pipeline.bus() else {
        return;
    };
    let deadline = Instant::now() + FINALIZE_TIMEOUT;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Some(message) = bus.timed_pop(gstreamer::ClockTime::from_nseconds(
            u64::try_from(remaining.as_nanos()).unwrap_or(u64::MAX),
        )) else {
            break;
        };
        match message.view() {
            gstreamer::MessageView::Eos(_) | gstreamer::MessageView::Error(_) => return,
            _ => {}
        }
    }
    tracing::warn!(cam_id, "Timed out finishing the recording segment");
}

/// Ask an RTSP camera to describe and set up its video stream, without
/// playing it: no media is received and nothing is decoded. Returns the
/// stream's codec (its size is not part of the description) and its audio
/// track, if it has one.
pub(crate) fn describe(camera: &CameraConfig) -> Result<StreamInfo, String> {
    let location = builder::gst_quote(&builder::url_with_credentials_str(
        &camera.url,
        camera.username.as_deref(),
        camera.password_b64.as_deref(),
    ));
    let protocols = match camera.transport {
        Transport::Tcp => "tcp",
        Transport::Udp => "udp",
    };
    let pipeline = builder::build(&format!(
        "rtspsrc name=describe location=\"{location}\" protocols={protocols} latency=100 ! fakesink"
    ))
    .map_err(|error| error.to_string())?;
    let found: Arc<Mutex<Option<String>>> = Arc::default();
    let audio: Arc<Mutex<Option<String>>> = Arc::default();
    if let Some(source) = pipeline.by_name("describe") {
        let found = Arc::clone(&found);
        let audio = Arc::clone(&audio);
        // Emitted for each stream the camera describes, with its RTP caps;
        // pads only appear once media is played.
        source.connect("select-stream", false, move |values| {
            let caps = values
                .get(2)
                .and_then(|value| value.get::<gstreamer::Caps>().ok());
            if let Some(structure) = caps.as_ref().and_then(|caps| caps.structure(0)) {
                if let Some(label) = super::audio::audio_from_rtp(structure) {
                    if let Ok(mut audio) = audio.lock() {
                        audio.get_or_insert(label);
                    }
                }
                if structure.get::<String>("media").ok().as_deref() == Some("video") {
                    let codec = codec_from_structure(structure).unwrap_or_else(|| "CODEC?".into());
                    if let Ok(mut found) = found.lock() {
                        found.get_or_insert(codec);
                    }
                }
            }
            Some(true.to_value())
        });
    }
    // PAUSED connects and describes; only PLAYING would start media.
    let outcome = (|| {
        pipeline
            .set_state(gstreamer::State::Paused)
            .map_err(|_| "Camera did not accept the connection".to_owned())?;
        let bus = pipeline.bus().ok_or("no bus")?;
        let deadline = Instant::now() + DESCRIBE_TIMEOUT;
        let mut video_seen: Option<Instant> = None;
        while Instant::now() < deadline {
            if let Some(codec) = found.lock().ok().and_then(|found| found.clone()) {
                // Streams are selected one after another (each is set up in
                // between), so an audio track listed after the video comes a
                // moment later: wait for it briefly.
                let seen = *video_seen.get_or_insert_with(Instant::now);
                let audio = audio.lock().ok().and_then(|audio| audio.clone());
                if audio.is_some() || seen.elapsed() >= AUDIO_DESCRIBE_GRACE {
                    return Ok(StreamInfo {
                        codec,
                        resolution: None,
                        audio,
                    });
                }
            }
            if let Some(message) = bus.timed_pop(gstreamer::ClockTime::from_mseconds(100)) {
                if let gstreamer::MessageView::Error(error) = message.view() {
                    return Err(error.error().to_string());
                }
            }
        }
        Err("Camera did not describe a video stream".to_owned())
    })();
    let _ = pipeline.set_state(gstreamer::State::Null);
    outcome
}

/// Log when the segment writer stalled long enough to fill the recording
/// queue (`builder::RECORDING_STALL_NS`): from then on the camera connection
/// waits and video is lost. At most once a minute per recording.
fn warn_when_the_writer_falls_behind(pipeline: &gstreamer::Pipeline, cam_id: &str) {
    let Some(queue) = pipeline.by_name(super::builder::RECORDING_QUEUE) else {
        return;
    };
    let cam_id = cam_id.to_owned();
    let last_warned = std::sync::Mutex::new(None::<std::time::Instant>);
    queue.connect("overrun", false, move |_| {
        let now = std::time::Instant::now();
        if let Ok(mut last) = last_warned.lock() {
            let due = match *last {
                Some(at) => now.duration_since(at) >= std::time::Duration::from_secs(60),
                None => true,
            };
            if due {
                *last = Some(now);
                tracing::warn!(
                    cam_id = %cam_id,
                    stall_s = super::builder::RECORDING_STALL_NS / 1_000_000_000,
                    "Recording fell behind writing to disk; video may be missing. \
                     A slow or busy drive, or an antivirus scanning recordings, can cause this"
                );
            }
        }
        None
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_core::traits::LogEventBus;

    /// The latest keyframe handed on, and whose it was.
    #[derive(Default)]
    struct LatestKeyframe(std::sync::Mutex<Option<(String, gstreamer::Caps, gstreamer::Buffer)>>);

    impl crate::taps::KeyframeSink for LatestKeyframe {
        fn record(&self, camera_id: &str, caps: gstreamer::Caps, buffer: gstreamer::Buffer) {
            *self.0.lock().unwrap() = Some((camera_id.to_owned(), caps, buffer));
        }
    }

    struct Harness {
        stop: watch::Sender<bool>,
        states: watch::Receiver<String>,
        infos: watch::Receiver<StreamInfo>,
        task: std::thread::JoinHandle<()>,
    }

    fn start(
        supervisor: impl FnOnce(IngestSupervisor) -> IngestSupervisor,
        camera: CameraConfig,
    ) -> Harness {
        let (stop, stop_rx) = watch::channel(false);
        let (state_tx, states) = watch::channel(String::new());
        let (info_tx, infos) = watch::channel(StreamInfo::default());
        let ingest = supervisor(IngestSupervisor::new(
            camera,
            Arc::new(LogEventBus),
            stop_rx,
            state_tx,
            info_tx,
        ));
        Harness {
            stop,
            states,
            infos,
            task: std::thread::spawn(move || ingest.run()),
        }
    }

    #[test]
    fn a_refused_password_is_shown_as_such_until_the_camera_lets_it_in() {
        let (_stop, stop_rx) = watch::channel(false);
        let (state_tx, states) = watch::channel(String::new());
        let (info_tx, _infos) = watch::channel(StreamInfo::default());
        let mut ingest = IngestSupervisor::new(
            CameraConfig::new("Door", "rtsp://127.0.0.1:9/unreachable"),
            Arc::new(LogEventBus),
            stop_rx,
            state_tx,
            info_tx,
        );
        // What rtspsrc reports for a 401 (seen from a Hikvision camera).
        let refused = "Unauthorized: ../gst/rtsp/gstrtspsrc.c(7071): gst_rtspsrc_send (): \
            /GstPipeline:pipeline0/GstRTSPSrc:recording_src:\nUnauthorized (401)";
        ingest.failures = 1;
        let status = ingest.failed_status(refused);
        assert_eq!(status, UNAUTHORIZED);
        ingest.publish_state(status);
        // The next attempt does not flip it back to "reconnecting".
        ingest.announce_attempt();
        assert_eq!(states.borrow().as_str(), UNAUTHORIZED);

        // Any other failure is a connection problem again.
        assert_eq!(
            ingest.failed_status("Could not read from resource."),
            "reconnecting"
        );
        ingest.announce_attempt();
        assert_eq!(states.borrow().as_str(), "reconnecting");
    }

    /// A Windows USB camera is not a path: its check says why it cannot be
    /// opened here, not "not found".
    #[test]
    fn a_windows_usb_camera_is_checked_by_its_address() {
        let (_stop, stop_rx) = watch::channel(false);
        let (state_tx, _states) = watch::channel(String::new());
        let (info_tx, _infos) = watch::channel(StreamInfo::default());
        let mut ingest = IngestSupervisor::new(
            CameraConfig::new("USB", crate::pipeline::capture::tests::mf_address()),
            Arc::new(LogEventBus),
            stop_rx,
            state_tx,
            info_tx,
        );
        let attempt = ingest.check();
        if cfg!(windows) {
            assert!(matches!(attempt, Attempt::Healthy));
        } else {
            let Attempt::Failed { reason, .. } = attempt else {
                panic!("an unusable camera fails its check");
            };
            assert_eq!(reason, crate::pipeline::capture::WINDOWS_ONLY);
        }
    }

    #[test]
    fn a_changed_certificate_is_shown_as_such_while_it_retries() {
        let (_stop, stop_rx) = watch::channel(false);
        let (state_tx, states) = watch::channel(String::new());
        let (info_tx, _infos) = watch::channel(StreamInfo::default());
        let mut ingest = IngestSupervisor::new(
            CameraConfig::new("Door", "rtsps://127.0.0.1:9/unreachable"),
            Arc::new(LogEventBus),
            stop_rx,
            state_tx,
            info_tx,
        );
        // The error `camera_tls` posts, as the bus loop words it.
        let refused = format!(
            "{}: camera c: presented certificate SHA-256 AA, pinned BB",
            crate::camera_tls::CERTIFICATE_CHANGED_MESSAGE
        );
        ingest.failures = 1;
        let status = ingest.failed_status(&refused);
        assert_eq!(status, CERTIFICATE_CHANGED);
        ingest.publish_state(status);
        ingest.announce_attempt();
        assert_eq!(states.borrow().as_str(), CERTIFICATE_CHANGED);
        assert_eq!(
            ingest.failed_status("Could not read from resource."),
            "reconnecting"
        );
    }

    #[test]
    fn a_healthy_camera_stays_streaming_while_it_is_checked_again() {
        let (_stop, stop_rx) = watch::channel(false);
        let (state_tx, states) = watch::channel(String::new());
        let (info_tx, _infos) = watch::channel(StreamInfo::default());
        let mut ingest = IngestSupervisor::new(
            CameraConfig::new("Door", "rtsp://127.0.0.1:9/unreachable"),
            Arc::new(LogEventBus),
            stop_rx,
            state_tx,
            info_tx,
        );
        // The first check says it is connecting.
        ingest.announce_check();
        assert_eq!(states.borrow().as_str(), "connecting");
        // A camera that answered stays live through the next check.
        ingest.publish_state("streaming");
        ingest.announce_check();
        assert_eq!(states.borrow().as_str(), "streaming");
        // After a failure the retry says so, as before.
        ingest.failures = 1;
        ingest.publish_state("reconnecting");
        ingest.announce_check();
        assert_eq!(states.borrow().as_str(), "reconnecting");
        ingest.failures = 3;
        ingest.publish_state("offline");
        ingest.announce_check();
        assert_eq!(
            states.borrow().as_str(),
            "offline",
            "offline until it answers"
        );
    }

    #[test]
    fn a_backoff_ends_when_the_camera_answers_its_desktop_view() {
        let reach = Arc::new(crate::pipeline::reachability::Reachability::default());
        let (_stop, stop_rx) = watch::channel(false);
        let (state_tx, _states) = watch::channel(String::new());
        let (info_tx, _infos) = watch::channel(StreamInfo::default());
        let ingest = IngestSupervisor::new(
            CameraConfig::new("Door", "rtsp://127.0.0.1:9/unreachable"),
            Arc::new(LogEventBus),
            stop_rx,
            state_tx,
            info_tx,
        )
        .with_reachability(Arc::clone(&reach));

        // A backoff after a failure ends as soon as the view gets data.
        let waker = {
            let reach = Arc::clone(&reach);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                reach.answered();
            })
        };
        let started = Instant::now();
        assert!(ingest.rest(Duration::from_secs(30), true));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        waker.join().unwrap();

        // A healthy ingest's wait between checks is not cut short.
        let started = Instant::now();
        reach.answered();
        assert!(ingest.rest(Duration::from_millis(400), false));
        assert!(started.elapsed() >= Duration::from_millis(400));

        // Going live tells the view.
        let mark = reach.mark();
        ingest.publish_state("streaming");
        assert!(reach.answered_since(mark));
        let mark = reach.mark();
        ingest.publish_state("streaming");
        assert!(!reach.answered_since(mark), "only a change to live counts");
    }

    fn wait_for(states: &watch::Receiver<String>, wanted: &str, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if states.borrow().as_str() == wanted {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_missing_local_source_goes_offline_after_three_failures() {
        let camera = CameraConfig::new("Cam", "/nonexistent/neurowatch-camera.mp4");
        let harness = start(|s| s, camera);
        // 1 s + 2 s of backoff (±20%) between the three failed checks.
        assert!(wait_for(
            &harness.states,
            "reconnecting",
            Duration::from_secs(2)
        ));
        assert!(wait_for(&harness.states, "offline", Duration::from_secs(6)));
        harness.stop.send(true).unwrap();
        harness.task.join().unwrap();
    }

    #[test]
    fn a_present_device_is_reported_streaming_without_receiving_media() {
        let file = std::env::temp_dir().join(format!("nw-ingest-{}.mp4", uuid::Uuid::new_v4()));
        std::fs::write(&file, b"not opened").unwrap();
        let camera = CameraConfig::new("Cam", file.to_str().unwrap());
        let harness = start(
            |s| s.with_metadata_interval(Duration::from_millis(50)),
            camera,
        );
        assert!(wait_for(
            &harness.states,
            "streaming",
            Duration::from_secs(2)
        ));
        harness.stop.send(true).unwrap();
        harness.task.join().unwrap();
        assert_eq!(
            harness.states.borrow().as_str(),
            "offline",
            "stopped ingest reads offline"
        );
        std::fs::remove_file(file).unwrap();
    }

    /// Every video unit of a Matroska file: payload and timestamps.
    fn units_of(path: &std::path::Path) -> Vec<(Vec<u8>, Option<u64>, Option<u64>)> {
        let pipeline = builder::build(&format!(
            "filesrc location=\"{}\" ! matroskademux ! video/x-h264 ! appsink name=out sync=false",
            path.display()
        ))
        .unwrap();
        let sink = pipeline
            .by_name("out")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let mut units = Vec::new();
        while let Ok(sample) = sink.pull_sample() {
            let buffer = sample.buffer().unwrap();
            let map = buffer.map_readable().unwrap();
            units.push((
                map.to_vec(),
                buffer.pts().map(gstreamer::ClockTime::mseconds),
                buffer.dts().map(gstreamer::ClockTime::mseconds),
            ));
        }
        pipeline.set_state(gstreamer::State::Null).unwrap();
        units
    }

    /// The camera stand-in for recording tests: 2 s of H.264 with B-frames
    /// (encoded once, here) in a Matroska file.
    fn camera_file(dir: &std::path::Path) -> std::path::PathBuf {
        let source = dir.join("camera.mkv");
        let make = builder::build(&format!(
            "videotestsrc num-buffers=50 ! video/x-raw,width=320,height=240,framerate=25/1 \
             ! x264enc key-int-max=25 bframes=2 b-adapt=false ! h264parse \
             ! matroskamux ! filesink location=\"{}\"",
            source.display()
        ))
        .unwrap();
        make.set_state(gstreamer::State::Playing).unwrap();
        make.bus()
            .unwrap()
            .timed_pop_filtered(
                gstreamer::ClockTime::from_seconds(20),
                &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
            )
            .unwrap();
        make.set_state(gstreamer::State::Null).unwrap();
        source
    }

    /// Record `source` (one pass of the file) shared or on a dedicated
    /// connection; the first run's file, its epoch (from its name), and when
    /// recording started.
    fn record_once(
        source: &std::path::Path,
        dir: &std::path::Path,
        shared: bool,
    ) -> (std::path::PathBuf, i64, i64) {
        let recordings = dir.join(if shared { "shared" } else { "dedicated" });
        std::fs::create_dir_all(&recordings).unwrap();
        let hubs = Arc::new(crate::streams::StreamHubs::default());
        let camera = CameraConfig::new("Cam", source.to_str().unwrap());
        let cam_id = camera.id.clone();
        let started_ms = builder_now_ms();
        let recorder = start(
            |s| {
                s.with_recording(recordings.to_string_lossy().into(), 1)
                    .with_stream_hubs(Arc::clone(&hubs))
                    .with_shared_connection(shared)
            },
            camera,
        );
        assert!(wait_for(
            &recorder.states,
            "recording_ready",
            Duration::from_secs(10)
        ));
        assert_eq!(
            hubs.open_count(),
            usize::from(shared),
            "one shared connection"
        );
        // The file plays at its own pace (2 s) and ends: the run is finished.
        std::thread::sleep(Duration::from_millis(3500));
        recorder.stop.send(true).unwrap();
        recorder.task.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while hubs.open_count() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            hubs.open_count(),
            0,
            "the last subscriber leaving closes it"
        );
        let mut files: Vec<_> = std::fs::read_dir(&recordings)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        files.sort();
        let first = files.first().expect("a recording").clone();
        let name = first.file_name().unwrap().to_string_lossy().to_string();
        let epoch_ms = name
            .strip_prefix(&format!("{cam_id}_"))
            .and_then(|rest| rest.split('_').next())
            .and_then(|epoch| epoch.parse().ok())
            .expect("{camera}_{epoch}_{run}_{fragment}.mkv");
        (first, epoch_ms, started_ms)
    }

    /// Stage 1 gate of the shared-streams plan: a recording made through the
    /// shared connection is the same, unit for unit and byte for byte, as one
    /// made on a dedicated connection, and both are the camera's bitstream
    /// (here H.264 with B-frames). The run's epoch plus the segment's first
    /// timestamp is when that picture arrived.
    #[test]
    fn a_recording_through_the_shared_connection_is_the_cameras_bitstream() {
        gstreamer::init().unwrap();
        let dir =
            std::env::temp_dir().join(format!("nw-hub-rec-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = camera_file(&dir);
        let sent = units_of(&source);
        assert_eq!(sent.len(), 50);
        assert!(
            sent.iter().any(|(_, pts, dts)| pts != dts),
            "the stand-in has reordered (B) frames"
        );

        let (dedicated, _, _) = record_once(&source, &dir, false);
        let (shared_run, epoch_ms, started_ms) = record_once(&source, &dir, true);
        let before = units_of(&dedicated);
        let recorded = units_of(&shared_run);
        assert_eq!(recorded.len(), sent.len(), "every unit, no more");
        assert!(
            recorded == before,
            "identical to the dedicated connection's recording"
        );
        for (index, ((got, got_pts, got_dts), (want, want_pts, want_dts))) in
            recorded.iter().zip(&sent).enumerate()
        {
            // The parser repeats the stream's headers (SPS/PPS) in front of
            // the first keyframe, as it always did; nothing else changes.
            let same = if index == 0 {
                got.ends_with(want)
            } else {
                got == want
            };
            assert!(
                same,
                "unit {index} differs: {} bytes recorded, {} sent",
                got.len(),
                want.len()
            );
            // Same spacing of presentation and decoding times.
            let shift =
                |a: &Option<u64>, b: &Option<u64>| a.zip(*b).map(|(a, b)| a as i64 - b as i64);
            assert_eq!(
                shift(got_pts, want_pts),
                shift(&recorded[0].1, &sent[0].1),
                "pts of unit {index}"
            );
            assert_eq!(
                shift(got_dts, want_dts),
                shift(&recorded[0].2, &sent[0].2),
                "dts of unit {index}"
            );
        }
        let timing = crate::recording::mkv_timing::read(&shared_run).expect("segment timing");
        let first_picture_ms = epoch_ms + timing.start_ms;
        assert!(
            (started_ms..started_ms + 3000).contains(&first_picture_ms),
            "the first picture is placed when it arrived: {first_picture_ms} vs start {started_ms}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Every status the ingest announced, with its reason.
    #[derive(Default)]
    struct Announced(Mutex<Vec<(String, Option<String>)>>);

    impl EventBus for Announced {
        fn publish(&self, event: NeuroEvent) {
            if let NeuroEvent::PipelineState { state, detail, .. } = event {
                self.0.lock().unwrap().push((state, detail));
            }
        }
    }

    fn start_with(
        bus: Arc<dyn EventBus>,
        supervisor: impl FnOnce(IngestSupervisor) -> IngestSupervisor,
        camera: CameraConfig,
    ) -> Harness {
        let (stop, stop_rx) = watch::channel(false);
        let (state_tx, states) = watch::channel(String::new());
        let (info_tx, infos) = watch::channel(StreamInfo::default());
        let ingest = supervisor(IngestSupervisor::new(
            camera, bus, stop_rx, state_tx, info_tx,
        ));
        Harness {
            stop,
            states,
            infos,
            task: std::thread::spawn(move || ingest.run()),
        }
    }

    fn recordings_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait_until(within: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Every Matroska file under `dir`.
    fn recorded_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(recorded_files(&path));
            } else if path.extension().is_some_and(|ext| ext == "mkv") {
                found.push(path);
            }
        }
        found.sort();
        found
    }

    /// The luma (brightness) of the pictures of a recorded file, its codec,
    /// and the pictures' size: up to `pictures` of them.
    fn recorded_luma(
        file: &std::path::Path,
        pictures: usize,
    ) -> (String, Vec<Vec<u8>>, (usize, usize)) {
        use gstreamer_video::prelude::VideoFrameExt;
        let pipeline = builder::build(&format!(
            "filesrc location=\"{}\" ! matroskademux ! identity name=coded ! decodebin ! videoconvert ! \
             video/x-raw,format=GRAY8 ! appsink name=out sync=false",
            file.display()
        ))
        .unwrap();
        let sink = pipeline
            .by_name("out")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let mut planes = Vec::new();
        let mut size = (0, 0);
        while planes.len() < pictures {
            let Some(sample) = sink.try_pull_sample(gstreamer::ClockTime::from_seconds(5)) else {
                break;
            };
            let info = gstreamer_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
            let frame = gstreamer_video::VideoFrame::from_buffer_readable(
                sample.buffer_owned().unwrap(),
                &info,
            )
            .unwrap();
            let (width, height) = (info.width() as usize, info.height() as usize);
            let stride = frame.plane_stride()[0] as usize;
            let data = frame.plane_data(0).unwrap();
            planes.push(
                (0..height)
                    .flat_map(|y| data[y * stride..y * stride + width].to_vec())
                    .collect(),
            );
            size = (width, height);
        }
        let codec = pipeline
            .by_name("coded")
            .and_then(|e| e.static_pad("src"))
            .and_then(|pad| pad.current_caps())
            .and_then(|caps| caps.structure(0).map(|s| s.name().to_string()))
            .unwrap_or_default();
        pipeline.set_state(gstreamer::State::Null).unwrap();
        (codec, planes, size)
    }

    /// The whole path of a camera with a privacy mask, on real GStreamer: its
    /// shared connection decodes, masks and encodes the camera's video, the
    /// recorder writes that to Matroska, and the recorded file, decoded
    /// again, is black where the mask is and as the camera sent it
    /// elsewhere. The camera here is a white MJPEG file; the encoder is
    /// `x264enc` where installed, else `vp8enc` (a test computer may have
    /// no hardware encoder; the product only uses hardware ones).
    #[test]
    fn a_masked_camera_is_recorded_black_where_its_mask_is() {
        gstreamer::init().unwrap();
        let chain = if gstreamer::ElementFactory::find("x264enc").is_some() {
            "x264enc speed-preset=ultrafast tune=zerolatency name=hub_mask_enc ! h264parse config-interval=-1"
        } else if gstreamer::ElementFactory::find("vp8enc").is_some() {
            "vp8enc deadline=1 name=hub_mask_enc"
        } else {
            eprintln!("skipping: neither x264enc nor vp8enc is installed");
            return;
        };
        let source = std::env::temp_dir().join(format!(
            "nw-masked-camera-{}.mkv",
            uuid::Uuid::new_v4().simple()
        ));
        let make = builder::build(&format!(
            "videotestsrc num-buffers=150 pattern=white ! \
             video/x-raw,width=320,height=240,framerate=25/1 ! jpegenc ! matroskamux ! \
             filesink location=\"{}\"",
            source.display()
        ))
        .unwrap();
        make.set_state(gstreamer::State::Playing).unwrap();
        let done = make.bus().unwrap().timed_pop_filtered(
            gstreamer::ClockTime::from_seconds(30),
            &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
        );
        make.set_state(gstreamer::State::Null).unwrap();
        assert_eq!(done.unwrap().type_(), gstreamer::MessageType::Eos);

        let mut camera = CameraConfig::new("Masked", source.to_str().unwrap());
        // The left half, and a triangle in the top right corner.
        camera.privacy_masks = vec![
            nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 1.0),
            nw_core::privacy::PrivacyMask::polygon(vec![[0.75, 0.0], [1.0, 0.0], [1.0, 0.25]]),
        ];
        let dir = recordings_dir("masked");
        let hubs = Arc::new(crate::streams::StreamHubs::default().with_mask_encoder(chain));
        let health = Arc::new(HealthCounters::default());
        let recorder = start(
            |s| {
                s.with_recording(dir.to_string_lossy().into(), 1)
                    .with_stream_hubs(Arc::clone(&hubs))
                    .with_health_counters(Arc::clone(&health))
            },
            camera.clone(),
        );
        assert!(
            wait_until(Duration::from_secs(20), || health.recording.written() > 50),
            "the masked camera is recorded (status {:?})",
            recorder.states.borrow().as_str()
        );
        recorder.stop.send(true).unwrap();
        recorder.task.join().unwrap();
        hubs.shutdown();

        let files = recorded_files(&dir);
        assert!(!files.is_empty(), "a recording was written");
        let (codec, pictures, (width, height)) = recorded_luma(&files[0], 25);
        assert!(!pictures.is_empty(), "the recording decodes");
        assert_ne!(
            codec, "image/jpeg",
            "the camera's own pictures are not kept"
        );
        assert_eq!((width, height), (320, 240));
        let at = |picture: &Vec<u8>, x: usize, y: usize| picture[y * width + x];
        for (index, picture) in pictures.iter().enumerate() {
            let masked = [(0, 0), (80, 120), (159, 239), (310, 5)];
            let open = [(170, 120), (300, 200), (240, 10)];
            let masked_luma: Vec<u8> = masked.iter().map(|&(x, y)| at(picture, x, y)).collect();
            let open_luma: Vec<u8> = open.iter().map(|&(x, y)| at(picture, x, y)).collect();
            if index == 0 {
                eprintln!(
                    "{codec}, {} pictures checked; picture 0: masked luma at {masked:?} = {masked_luma:?}, \
                     unmasked luma at {open:?} = {open_luma:?}",
                    pictures.len()
                );
            }
            assert!(
                masked_luma.iter().all(|&y| y <= 24),
                "picture {index}: {masked_luma:?}"
            );
            assert!(
                open_luma.iter().all(|&y| y >= 200),
                "picture {index}: {open_luma:?}"
            );
            // Every pixel of the left half is black.
            let left_max = (0..height)
                .flat_map(|y| (0..width / 2).map(move |x| (x, y)))
                .map(|(x, y)| at(picture, x, y))
                .max()
                .unwrap();
            assert!(
                left_max <= 24,
                "picture {index}: brightest masked pixel {left_max}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
        let _ = std::fs::remove_file(source);
    }

    /// The recording of a camera with a privacy mask, played back, has the
    /// camera's own colours outside the mask and black inside it, on every
    /// picture checked (not a green picture with the mask on it).
    #[test]
    fn a_masked_camera_is_recorded_in_its_own_colours_outside_the_mask() {
        use crate::streams::testing::{mask_test_encoder, CameraFile, Rgb};
        let Some(encoder) = mask_test_encoder() else {
            eprintln!("skipping: neither x264enc nor vp8enc is installed");
            return;
        };
        let fixture = CameraFile::orange_mjpeg(150);
        let mut camera = fixture.camera.clone();
        camera.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 1.0)];
        let dir = recordings_dir("masked-colours");
        let hubs = Arc::new(crate::streams::StreamHubs::default().with_mask_encoder(encoder));
        let health = Arc::new(HealthCounters::default());
        let recorder = start(
            |s| {
                s.with_recording(dir.to_string_lossy().into(), 1)
                    .with_stream_hubs(Arc::clone(&hubs))
                    .with_health_counters(Arc::clone(&health))
            },
            camera,
        );
        assert!(
            wait_until(Duration::from_secs(20), || health.recording.written() > 50),
            "the masked camera is recorded"
        );
        recorder.stop.send(true).unwrap();
        recorder.task.join().unwrap();
        hubs.shutdown();

        let files = recorded_files(&dir);
        assert!(!files.is_empty(), "a recording was written");
        let pipeline = builder::build(&format!(
            "filesrc location=\"{}\" ! matroskademux ! decodebin ! videoconvert ! \
             appsink name=out sync=false",
            files[0].display()
        ))
        .unwrap();
        let sink = pipeline
            .by_name("out")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let mut checked = 0;
        while checked < 25 {
            let Some(sample) = sink.try_pull_sample(gstreamer::ClockTime::from_seconds(5)) else {
                break;
            };
            Rgb::of(&sample)
                .assert_orange_masked_on_the_left(&format!("recorded picture {checked}"));
            checked += 1;
        }
        pipeline.set_state(gstreamer::State::Null).unwrap();
        assert_eq!(checked, 25, "the recording plays back");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A USB camera is recorded: its shared connection encodes the pictures
    /// its device sends (raw YUY2 or NV12, MJPEG, H.264), and the recorded
    /// files hold those pictures, decodable from the first one of the first
    /// file, placed when recording started. A live test source stands in
    /// for the device; the encoder is `x264enc` where installed, else
    /// `vp8enc` (a test computer may have no hardware encoder; the product
    /// only uses hardware ones). If every encoder then stops working, the
    /// recorder does not end: it goes on, saying why it does not record.
    #[test]
    fn a_usb_camera_is_recorded_from_its_first_pictures() {
        use crate::streams::local::testing;
        gstreamer::init().unwrap();
        let Some(chain) = testing::encoder_chain() else {
            eprintln!("skipping: neither x264enc nor vp8enc is installed");
            return;
        };
        for (form, stand_in) in testing::stand_ins() {
            let camera = testing::camera();
            let dir = recordings_dir("usb");
            let hubs = Arc::new(
                crate::streams::StreamHubs::default()
                    .with_mask_encoder(chain)
                    .with_capture_source(&stand_in),
            );
            // As `AppState` notes it for a USB camera given a folder.
            hubs.set_capture_recorded(&camera.id, true);
            let health = Arc::new(HealthCounters::default());
            let started_ms = builder_now_ms();
            let recorder = start(
                |s| {
                    s.with_recording(dir.to_string_lossy().into(), 1)
                        .with_stream_hubs(Arc::clone(&hubs))
                        .with_health_counters(Arc::clone(&health))
                },
                camera.clone(),
            );
            assert!(
                wait_until(Duration::from_secs(20), || health.recording.written() > 50),
                "{form}: the USB camera is recorded (status {:?})",
                recorder.states.borrow().as_str()
            );
            assert_eq!(
                recorder.states.borrow().as_str(),
                "recording_ready",
                "{form}"
            );
            assert_eq!(hubs.open_count(), 1, "{form}: one reader of the device");

            // Every encoder stops working: the recording says so and the
            // recorder goes on (the camera may still be shown live).
            crate::streams::local::give_up(&camera.url);
            assert!(hubs.reconnect(&camera, "test"));
            assert!(
                wait_until(Duration::from_secs(10), || hubs.open_count() == 0),
                "{form}: the connection closes"
            );
            std::thread::sleep(Duration::from_millis(500));
            assert!(!recorder.task.is_finished(), "{form}: the recorder goes on");
            assert_ne!(
                recorder.states.borrow().as_str(),
                "recording_ready",
                "{form}"
            );
            recorder.stop.send(true).unwrap();
            recorder.task.join().unwrap();
            hubs.shutdown();

            let files = recorded_files(&dir);
            assert!(!files.is_empty(), "{form}: a recording was written");
            let (codec, pictures, size) = recorded_luma(&files[0], 25);
            eprintln!(
                "{form}: {} files, the first one {codec} {size:?}, {} pictures checked",
                files.len(),
                pictures.len()
            );
            assert_eq!(size, (320, 240), "{form}");
            assert!(pictures.len() >= 10, "{form}: the first file plays");
            for (index, picture) in pictures.iter().enumerate() {
                let mean =
                    picture.iter().map(|&y| u64::from(y)).sum::<u64>() / picture.len() as u64;
                assert!(
                    mean >= 200,
                    "{form}: picture {index} is the camera's (white), mean luma {mean}"
                );
            }
            let name = files[0].file_name().unwrap().to_string_lossy().to_string();
            let epoch_ms: i64 = name
                .strip_prefix(&format!("{}_", camera.id))
                .and_then(|rest| rest.split('_').next())
                .and_then(|epoch| epoch.parse().ok())
                .expect("{camera}_{epoch}_{run}_{fragment}.mkv");
            assert!(
                (started_ms..started_ms + 5000).contains(&epoch_ms),
                "{form}: the first file starts when recording started: {epoch_ms} vs {started_ms}"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// A camera is being recorded and its keyframes stop while video keeps
    /// arriving: its connection fails with the reason within the keyframe
    /// limit, and it no longer reads "recording_ready".
    #[test]
    fn a_camera_whose_keyframes_stop_no_longer_reads_recording() {
        // Keyframes every second for 3 s, then 10 s of video with none.
        let camera = crate::streams::testing::CameraFile::keyframes_stop(75, 250);
        let dir = recordings_dir("keyframes-stop");
        let hubs = Arc::new(
            crate::streams::StreamHubs::default().with_keyframe_timeout(Duration::from_secs(2)),
        );
        let announced = Arc::new(Announced::default());
        let bus: Arc<dyn EventBus> = announced.clone();
        let health = Arc::new(HealthCounters::default());
        let recorder = start_with(
            bus,
            |s| {
                s.with_recording(dir.to_string_lossy().into(), 1)
                    .with_stream_hubs(Arc::clone(&hubs))
                    .with_health_counters(Arc::clone(&health))
                    .with_shared_connection(true)
            },
            camera.camera.clone(),
        );
        assert!(wait_for(
            &recorder.states,
            "recording_ready",
            Duration::from_secs(10)
        ));
        assert!(
            wait_until(Duration::from_secs(4), || health.recording.written() > 0),
            "the pictures with keyframes reach the file"
        );
        // The keyframes stop 3 s in; the video goes on until 13 s.
        assert!(
            wait_for(&recorder.states, "reconnecting", Duration::from_secs(7)),
            "status stayed {:?}",
            recorder.states.borrow().as_str()
        );
        let reasons: Vec<String> = announced
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, detail)| detail.clone())
            .collect();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("No complete picture (keyframe)")),
            "{reasons:?}"
        );
        recorder.stop.send(true).unwrap();
        recorder.task.join().unwrap();
        hubs.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The segment writer takes the camera's video in and writes nothing (here: one keyframe, so its first group
    /// of pictures never ends; the writer holds every unit in a queue
    /// without a limit). The run fails with the reason instead of holding
    /// video for ever; the camera itself stays "streaming", and from the
    /// third failure in a row its recording counts as failed.
    #[test]
    fn a_recording_that_writes_nothing_fails_with_the_reason() {
        let camera = crate::streams::testing::CameraFile::one_keyframe(500);
        let dir = recordings_dir("write-stall");
        let hubs = Arc::new(crate::streams::StreamHubs::default());
        let health = Arc::new(HealthCounters::default());
        let recorder = start(
            |s| {
                s.with_recording(dir.to_string_lossy().into(), 1)
                    .with_stream_hubs(Arc::clone(&hubs))
                    .with_health_counters(Arc::clone(&health))
                    .with_shared_connection(true)
                    .with_write_stall(Duration::from_secs(1))
            },
            camera.camera.clone(),
        );
        assert!(
            wait_until(Duration::from_secs(8), || health
                .recording
                .problem()
                .is_some()),
            "the run fails: status {:?}",
            recorder.states.borrow().as_str()
        );
        let problem = health.recording.problem().unwrap();
        assert!(
            problem.reason.contains("Recording is not being written"),
            "{problem:?}"
        );
        assert!(!problem.failed(), "one failure is a retry");
        // Ending the run lets the writer finish: the video it held is kept.
        assert!(
            wait_until(Duration::from_secs(3), || health.recording.written() > 0),
            "what the writer held reaches the file when the run ends"
        );
        // The failure is counted just before the status is published.
        let streaming = || {
            wait_until(Duration::from_secs(2), || {
                recorder.states.borrow().as_str() == "streaming"
            })
        };
        assert!(
            streaming(),
            "the camera delivers video: it is not offline, and not recording: {:?}",
            recorder.states.borrow().as_str()
        );
        // It keeps failing the same way: the recording is failed, the camera not.
        assert!(
            wait_until(Duration::from_secs(15), || health
                .recording
                .problem()
                .is_some_and(|p| p.failed())),
            "{:?}",
            health.recording.problem()
        );
        assert!(
            streaming(),
            "neither offline nor recording: {:?}",
            recorder.states.borrow().as_str()
        );
        recorder.stop.send(true).unwrap();
        recorder.task.join().unwrap();
        hubs.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A healthy recording reports what it writes, and a file completed
    /// clears earlier failures.
    #[test]
    fn a_recording_reports_what_reaches_its_file() {
        let camera = crate::streams::testing::CameraFile::new(150);
        let dir = recordings_dir("progress");
        let hubs = Arc::new(crate::streams::StreamHubs::default());
        let health = Arc::new(HealthCounters::default());
        health.recording.failed("an earlier failure");
        let recorder = start(
            |s| {
                s.with_recording(dir.to_string_lossy().into(), 1)
                    .with_stream_hubs(Arc::clone(&hubs))
                    .with_health_counters(Arc::clone(&health))
                    .with_shared_connection(true)
            },
            camera.camera.clone(),
        );
        assert!(wait_for(
            &recorder.states,
            "recording_ready",
            Duration::from_secs(10)
        ));
        assert!(wait_until(Duration::from_secs(5), || {
            health.recording.written() > 20
        }));
        assert!(health.recording.files_opened() >= 1);
        assert!(health.recording.since_write().unwrap() < Duration::from_secs(2));
        assert!(health.recording.since_beat().unwrap() < Duration::from_secs(1));
        recorder.stop.send(true).unwrap();
        recorder.task.join().unwrap();
        hubs.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn builder_now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    /// Against a real RTSP server (`NW_RTSP_TEST_URL`, e.g. MediaMTX fed by
    /// ffmpeg): records without decoding, and checks status by DESCRIBE only.
    #[test]
    #[ignore = "requires an RTSP H.264 stream at NW_RTSP_TEST_URL"]
    fn rtsp_recording_and_metadata_checks_against_a_real_server() {
        gstreamer::init().unwrap();
        let url = std::env::var("NW_RTSP_TEST_URL").expect("NW_RTSP_TEST_URL");
        let camera = CameraConfig::new("Cam", &url);

        let info = describe(&camera).expect("the camera describes its stream");
        assert_eq!(info.codec, "H264");
        let missing = CameraConfig::new("Cam", format!("{}-missing", url.trim_end_matches('/')));
        assert!(describe(&missing).is_err());

        let monitor = start(|s| s, camera.clone());
        assert!(wait_for(
            &monitor.states,
            "streaming",
            Duration::from_secs(10)
        ));
        assert_eq!(monitor.infos.borrow().codec, "H264");
        monitor.stop.send(true).unwrap();
        monitor.task.join().unwrap();

        let dir =
            std::env::temp_dir().join(format!("nw-ingest-rec-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let health = Arc::new(HealthCounters::default());
        let counters = Arc::clone(&health);
        let keyframes = Arc::new(LatestKeyframe::default());
        let store: Arc<dyn crate::taps::KeyframeSink> = keyframes.clone();
        let cam_id = camera.id.clone();
        let hubs = Arc::new(crate::streams::StreamHubs::default());
        let recorder = start(
            |s| {
                s.with_recording(dir.to_string_lossy().into(), 1)
                    .with_health_counters(counters)
                    .with_keyframes(store)
                    .with_stream_hubs(Arc::clone(&hubs))
            },
            camera,
        );
        assert!(wait_for(
            &recorder.states,
            "recording_ready",
            Duration::from_secs(15)
        ));
        std::thread::sleep(Duration::from_secs(3));
        assert!(hubs.open_count() <= 1, "at most one shared connection");
        assert_eq!(
            recorder.infos.borrow().audio,
            info.audio,
            "the camera's sound is named"
        );
        assert!(
            recorder.infos.borrow().resolution.is_some(),
            "size from the parser's caps"
        );
        let (camera_seen, caps, keyframe) = keyframes
            .0
            .lock()
            .unwrap()
            .clone()
            .expect("the recording hands its keyframes on");
        assert_eq!(camera_seen, cam_id);
        assert!(
            caps.structure(0)
                .is_some_and(|s| s.name().starts_with("video/")),
            "{caps}"
        );
        assert!(
            !keyframe
                .flags()
                .contains(gstreamer::BufferFlags::DELTA_UNIT)
                && keyframe.size() > 0,
            "only keyframes are handed on"
        );
        recorder.stop.send(true).unwrap();
        recorder.task.join().unwrap();
        assert!(health.ingested_units.load(Ordering::Relaxed) > 30);
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(files.len(), 1);
        assert!(
            files[0].metadata().unwrap().len() > 10_000,
            "a finalized segment"
        );
        let tracks = tracks_of(&files[0].path());
        let recordable = info
            .audio
            .as_deref()
            .is_some_and(crate::pipeline::audio::recordable);
        assert_eq!(
            tracks.iter().any(|t| t.starts_with("audio")),
            recordable,
            "the camera's sound is recorded when Matroska keeps it as it is: {tracks:?}"
        );
        assert!(tracks.iter().any(|t| t.starts_with("video")), "{tracks:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The tracks (demuxer pads) of a Matroska file.
    fn tracks_of(path: &std::path::Path) -> Vec<String> {
        let pipeline = builder::build(&format!(
            "filesrc location=\"{}\" ! matroskademux name=demux",
            path.display()
        ))
        .unwrap();
        let tracks: Arc<Mutex<Vec<String>>> = Arc::default();
        let demux = pipeline.by_name("demux").unwrap();
        {
            let tracks = Arc::clone(&tracks);
            demux.connect_pad_added(move |_, pad| {
                tracks.lock().unwrap().push(pad.name().to_string());
            });
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        demux.connect_no_more_pads(move |_| {
            let _ = done_tx.send(());
        });
        let _ = pipeline.set_state(gstreamer::State::Paused);
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
        pipeline.set_state(gstreamer::State::Null).unwrap();
        let found = tracks.lock().unwrap().clone();
        found
    }
}
