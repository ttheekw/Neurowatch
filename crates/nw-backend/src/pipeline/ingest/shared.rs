//! Recording a camera through its shared connection (`crate::streams`).
//!
//! The recorder subscribes to the camera's main stream and pushes the units
//! it receives, as they are, into a recording pipeline that starts at an
//! `appsrc` ([`builder::shared_recording_pipeline`]). Each run (one set of
//! segment files) starts at a keyframe: the hub's cached one when the
//! connection is already open, so recording starts without waiting for the
//! camera's next keyframe. A connection loss ends the run (the hub
//! reconnects by itself); the next run starts with the new stream.
//!
//! Timestamps: a run's times start at its first keyframe's decoding time,
//! and the run's epoch (in its file names) is that keyframe's arrival time,
//! so `epoch + a segment's first timestamp` is when its first picture
//! arrived, as with a dedicated connection.
//!
//! The camera's status follows the hub: its failures are the ingest's
//! (`reconnecting`, then `offline` from the third), and units reaching
//! `ingest_tap` make it `streaming` / `recording_ready` as before.
//!
//! Nothing here waits without a limit (see `crate::recording::progress`). A run whose video stops reaching its file
//! fails after [`super::WRITE_STALL_TIMEOUT`]. A camera that sends no
//! keyframe is the hub's to reconnect (`streams::KEYFRAME_TIMEOUT`), and
//! while the recorder waits for one it no longer reads `recording_ready`.
//! Sound never holds up the picture: when a run's sound stops, or sound
//! appears that the run does not record, a new run starts at the next
//! keyframe; sound the writer does not take is dropped.
//!
//! A USB camera is recorded from the H.264 its shared connection encodes
//! (`crate::streams::local`). Without an encoder that works, its recording
//! fails with the reason while the camera itself is checked as before.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gstreamer::prelude::*;

use super::{
    finalize, tap_stream_info, warn_when_the_writer_falls_behind, Attempt, IngestSupervisor,
    AUDIO_DESCRIBE_GRACE, POLL_SLICE,
};
use crate::pipeline::builder;
use crate::recording::progress::WriteWatch;
use crate::streams::{Delivery, Media, Phase, SharedUnit, SubscriberPolicy, Subscription, Unit};

/// Most bytes waiting inside the recording's `appsrc` before the recorder
/// stops taking units (its subscription queue then absorbs the rest).
const INPUT_LIMIT_BYTES: u64 = 16 * 1024 * 1024;
/// The same for its sound; above it sound is dropped, never the picture.
const SOUND_INPUT_LIMIT_BYTES: u64 = 4 * 1024 * 1024;
/// How long the recorder waits for a keyframe before the camera stops
/// reading `recording_ready` (a format change starts the next run at once).
const KEYFRAME_GRACE: Duration = Duration::from_secs(5);
/// A run's sound missing for this long: the next run records without it
/// (the segment writer holds the picture back while it waits for sound).
const SOUND_TIMEOUT: Duration = Duration::from_secs(10);
/// Sound arriving for this long in a run that records none: the next run
/// records it.
const SOUND_BACK: Duration = Duration::from_secs(5);
/// At most this often a run is restarted to pick up sound.
const SOUND_RETRY: Duration = Duration::from_secs(600);
/// Video stamped before the run's start for this long: the camera's clock
/// went back, and the next run starts on the new one.
const TIMELINE_TIMEOUT: Duration = Duration::from_secs(10);
/// The computer's clock moved by this much against steady time since a run
/// started: its files are named for the wrong time. A run's place on the
/// timeline is the clock's reading when it started (a Raspberry Pi without a
/// clock battery starts in the past and is corrected minutes later; its
/// recordings then sat years off, were archived at once and deleted first).
/// The next run starts on the corrected clock.
const CLOCK_STEP: Duration = Duration::from_secs(60);

/// The computer's clock against steady time, in ms: constant while the clock
/// only ticks, changed when it is set.
fn clock_offset_ms(steady_start: Instant) -> i128 {
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i128);
    wall - steady_start.elapsed().as_millis() as i128
}

/// Whether the clock was set by [`CLOCK_STEP`] or more between two readings
/// of [`clock_offset_ms`].
fn clock_was_set(at_start: i128, now: i128) -> bool {
    (now - at_start).unsigned_abs() >= CLOCK_STEP.as_millis()
}

/// How a run ended.
enum RunEnd {
    Stopped,
    /// The connection was lost; the hub reconnects.
    Discontinuity,
    /// Start a new run: at `first` (a keyframe), else at the next keyframe.
    NewRun {
        first: Option<SharedUnit>,
        why: &'static str,
    },
    /// The recording pipeline itself failed (e.g. the drive).
    Failed(Attempt),
}

/// A run's time base.
struct Timing {
    base_ns: u64,
    /// Stamp units by when they arrived, not by the camera's timestamps
    /// (which do not advance: see [`TIMESTAMPS_STUCK`]).
    by_arrival: bool,
}

/// When `unit` arrived, as a timestamp in ns.
fn arrival_ns(unit: &SharedUnit) -> u64 {
    u64::try_from(unit.arrived_us.max(0))
        .unwrap_or(0)
        .saturating_mul(1000)
}

impl Timing {
    /// The run starting at `first` (a keyframe), and its epoch in ms.
    fn starting_at(first: &SharedUnit, by_arrival: bool) -> (Self, u128) {
        let arrived_ms = u128::try_from(first.arrived_us.max(0) / 1000).unwrap_or(0);
        if by_arrival {
            let base_ns = arrival_ns(first);
            return (
                Self {
                    base_ns,
                    by_arrival,
                },
                arrived_ms,
            );
        }
        let buffer = &first.buffer;
        let pts = buffer.pts().map(gstreamer::ClockTime::nseconds);
        let base_ns = buffer
            .dts()
            .map(gstreamer::ClockTime::nseconds)
            .or(pts)
            .unwrap_or(0);
        // The first picture is shown `pts - base` into the run.
        let lead_ms = pts.map_or(0, |pts| pts.saturating_sub(base_ns) / 1_000_000);
        (
            Self {
                base_ns,
                by_arrival,
            },
            arrived_ms.saturating_sub(u128::from(lead_ms)),
        )
    }

    /// `unit`'s buffer with the run's times; `None` before the run started.
    fn rebase(&self, unit: &SharedUnit, after_gap: bool) -> Option<gstreamer::Buffer> {
        let (pts, dts) = if self.by_arrival {
            (Some(arrival_ns(unit)), None)
        } else {
            (
                unit.buffer.pts().map(gstreamer::ClockTime::nseconds),
                unit.buffer.dts().map(gstreamer::ClockTime::nseconds),
            )
        };
        if pts.is_some_and(|pts| pts < self.base_ns) {
            return None;
        }
        // A shallow copy: new timestamps, the same memory.
        let mut buffer = unit.buffer.copy();
        let writable = buffer.get_mut()?;
        if let Some(pts) = pts {
            writable.set_pts(gstreamer::ClockTime::from_nseconds(pts - self.base_ns));
        }
        if self.by_arrival {
            writable.set_dts(gstreamer::ClockTime::NONE);
        } else if let Some(dts) = dts {
            writable.set_dts(gstreamer::ClockTime::from_nseconds(
                dts.saturating_sub(self.base_ns),
            ));
        }
        if after_gap {
            writable.set_flags(gstreamer::BufferFlags::DISCONT);
        }
        Some(buffer)
    }
}

/// The camera's own timestamps do not advance: nearly every picture has none,
/// or one no later than the latest before it (frozen). The segment writer
/// never reaches a segment's length and writes one file for hours. The next
/// run is stamped by arrival time.
///
/// Judged picture by picture, never against the time that passed: a camera
/// that pauses for seconds and goes on has timestamps that still advance
/// (comparing them with arrival time would take a pausing camera
/// was taken for a frozen one).
const TIMESTAMPS_STUCK: &str = "the camera's timestamps do not advance";
/// How long video must have arrived, and how many pictures, before its
/// timestamps are judged.
const TIMESTAMPS_JUDGED_AFTER_US: i64 = 10_000_000;
const TIMESTAMPS_JUDGED_PICTURES: u32 = 50;

/// The run's pictures: how many, and how many did not advance its time.
#[derive(Debug, Default)]
struct TimestampWatch {
    latest_ns: Option<u64>,
    pictures: u32,
    frozen: u32,
}

impl TimestampWatch {
    /// One more picture, stamped `time_ns` (its decoding time, else its
    /// presentation time), `arrived_us` after the run's first; `true` once
    /// the run's timestamps count as stuck.
    fn picture(&mut self, time_ns: Option<u64>, arrived_us: i64) -> bool {
        self.pictures = self.pictures.saturating_add(1);
        match (time_ns, self.latest_ns) {
            (Some(time), Some(latest)) if time > latest => self.latest_ns = Some(time),
            (Some(time), None) => self.latest_ns = Some(time),
            _ => self.frozen = self.frozen.saturating_add(1),
        }
        arrived_us >= TIMESTAMPS_JUDGED_AFTER_US
            && self.pictures >= TIMESTAMPS_JUDGED_PICTURES
            // Nine in ten: pictures reordered for B-frames (no decoding time)
            // fall behind the latest too, at most two in three.
            && u64::from(self.frozen) * 10 >= u64::from(self.pictures) * 9
    }
}

const FORMAT_CHANGED: &str = "the camera's stream format changed";
/// This many format changes in [`FORMAT_CHURN_WINDOW`] is a stream whose
/// format keeps changing: each change starts new files.
const FORMAT_CHURN: usize = 10;
const FORMAT_CHURN_WINDOW: Duration = Duration::from_secs(600);

impl IngestSupervisor {
    /// Record through the shared connection until stopped, or until the
    /// recording pipeline itself fails (the ingest then backs off and
    /// subscribes again). Connection failures are the hub's to retry.
    pub(super) fn record_shared(&mut self) -> Attempt {
        let failed = |reason: String| Attempt::Failed {
            reason,
            delivered: false,
        };
        let Some((storage_path, segment_minutes)) = self.recording.clone() else {
            return failed("not recording".into());
        };
        if crate::streams::local::is_device(&self.source) {
            if !self.hubs.encodes_capture(&self.source) {
                return self.unencodable();
            }
        } else if !crate::streams::shareable(&self.source) {
            return failed("this source has no compressed video to record".into());
        }
        let subscription = match self.hubs.subscribe(
            &self.source,
            SubscriberPolicy::recorder(),
            self.reachability.clone(),
        ) {
            Ok(subscription) => subscription,
            Err(reason) => return failed(reason),
        };
        let mut seen = u64::MAX;
        let mut next: Option<SharedUnit> = None;
        loop {
            let first = match next.take().filter(SharedUnit::keyframe) {
                Some(first) => first,
                None => match self.await_keyframe(&subscription, &mut seen) {
                    Some(first) => first,
                    None => return self.after_close(&subscription),
                },
            };
            match self.record_run(
                &subscription,
                first,
                &storage_path,
                segment_minutes,
                &mut seen,
            ) {
                RunEnd::Stopped => return self.after_close(&subscription),
                RunEnd::Discontinuity => {}
                RunEnd::NewRun { first, why } => {
                    tracing::info!(cam_id = %self.cam_id, why, "Starting new recording files");
                    if why == FORMAT_CHANGED {
                        self.format_changes.push_back(Instant::now());
                    }
                    self.review_warning(Instant::now());
                    next = first;
                }
                RunEnd::Failed(attempt) => return attempt,
            }
        }
    }

    /// A USB camera that cannot be encoded here: the camera is checked as
    /// one that is not recorded (it may be shown live), and its recording
    /// fails with the reason.
    fn unencodable(&mut self) -> Attempt {
        match self.check() {
            Attempt::Healthy => Attempt::RecordingFailed {
                reason: crate::streams::local::unrecordable(&self.source)
                    .unwrap_or_else(|| crate::streams::local::NO_ENCODER.to_owned()),
            },
            other => other,
        }
    }

    /// How a recording ends whose connection closed: stopped, unless a USB
    /// camera's connection closed because no encoder works for it.
    fn after_close(&mut self, subscription: &Subscription) -> Attempt {
        if !self.stopped()
            && subscription.state().phase == Phase::Closed
            && subscription.state().reason.as_deref() == Some(crate::streams::local::NO_ENCODER)
        {
            return self.unencodable();
        }
        Attempt::Stopped
    }

    /// Say what is wrong with a recording that does record, or that it is
    /// over (`recording::progress::Progress::set_warning`, read into the
    /// `recording_warning` event): timestamps that do not advance, a format
    /// that keeps changing.
    fn review_warning(&mut self, now: Instant) {
        while self
            .format_changes
            .front()
            .is_some_and(|at| now.duration_since(*at) >= FORMAT_CHURN_WINDOW)
        {
            self.format_changes.pop_front();
        }
        let warning = if self.stamp_by_arrival {
            Some(
                "its timestamps do not advance, so it is recorded by the time its video \
                 arrives; playback may be less smooth. A restart of the camera may put it right"
                    .to_owned(),
            )
        } else if self.format_changes.len() >= FORMAT_CHURN {
            Some(format!(
                "its stream's format changed {} times in the last 10 minutes, so it is recorded \
                 in many short files. A restart of the camera may put it right",
                self.format_changes.len()
            ))
        } else {
            None
        };
        if warning != self.warned {
            self.progress.set_warning(warning.clone());
            self.warned = warning;
        }
    }

    /// Mirror the hub's connection state into the camera's status.
    fn follow_hub(&mut self, subscription: &Subscription, seen: &mut u64) {
        let state = subscription.state();
        if state.generation == *seen {
            return;
        }
        *seen = state.generation;
        match state.phase {
            Phase::Connecting => {
                self.failures = state.failures;
                self.announce_attempt();
            }
            Phase::Retrying => {
                self.failures = state.failures;
                let reason = state.reason.unwrap_or_default();
                let status = self.failed_status(&reason);
                tracing::warn!(cam_id = %self.cam_id, attempt = state.failures, reason = %reason, "Ingest attempt failed");
                self.publish_state(status);
                self.notify_state(status, Some(&reason));
            }
            Phase::Streaming => {
                self.failures = 0;
                self.refused = false;
            }
            Phase::Closed => {}
        }
    }

    /// Wait for a video keyframe to start a run at; `None` once stopped.
    fn await_keyframe(
        &mut self,
        subscription: &Subscription,
        seen: &mut u64,
    ) -> Option<SharedUnit> {
        let waiting_since = Instant::now();
        loop {
            if self.stopped() {
                return None;
            }
            self.follow_hub(subscription, seen);
            // Nothing is being recorded while this waits: do not go on
            // reading "recording" (the hub reconnects a camera that sends no
            // keyframe, and says so).
            if waiting_since.elapsed() >= KEYFRAME_GRACE
                && self.state_tx.borrow().as_str() == "recording_ready"
            {
                self.publish_state("streaming");
                self.notify_state("streaming", Some("waiting for a keyframe to record from"));
            }
            match subscription.recv(POLL_SLICE) {
                Some(Delivery::Unit { unit, .. }) if unit.keyframe() => return Some(unit),
                Some(_) => {}
                None if subscription.state().phase == Phase::Closed => return None,
                None => {}
            }
        }
    }

    /// Whether this run records sound: the camera describes a track kept as
    /// it is, and its first unit arrives within the grace after the picture.
    /// Units received meanwhile are returned to be recorded first.
    fn sound_for_run(
        &mut self,
        subscription: &Subscription,
        first: &SharedUnit,
    ) -> (Option<gstreamer::Caps>, Vec<(SharedUnit, bool)>) {
        let label = subscription.audio_label().flatten();
        self.audio = Some(label.clone());
        let wanted = !self.audio_failed
            && label
                .as_deref()
                .is_some_and(crate::pipeline::audio::recordable);
        let mut pending = Vec::new();
        if !wanted {
            return (None, pending);
        }
        let until = Instant::now() + AUDIO_DESCRIBE_GRACE;
        while Instant::now() < until && !self.stopped() {
            match subscription.recv(POLL_SLICE) {
                Some(Delivery::Unit { unit, after_gap }) => {
                    if unit.media == Media::Audio && unit.time_ns() >= first.time_ns() {
                        let caps = unit.caps.clone();
                        pending.push((unit, after_gap));
                        return (Some(caps), pending);
                    }
                    pending.push((unit, after_gap));
                }
                // The connection dropped meanwhile: this run's units are stale.
                Some(Delivery::Discontinuity { .. }) => return (None, Vec::new()),
                None => {}
            }
        }
        tracing::debug!(cam_id = %self.cam_id, "No sound arrived with the picture; recording video only");
        (None, pending)
    }

    fn record_run(
        &mut self,
        subscription: &Subscription,
        first: SharedUnit,
        storage_path: &str,
        segment_minutes: u32,
        seen: &mut u64,
    ) -> RunEnd {
        let failed = |reason: String| RunEnd::Failed(Attempt::RecordingFailed { reason });
        let (audio_caps, pending) = self.sound_for_run(subscription, &first);
        let with_audio = audio_caps.is_some();
        let (timing, epoch_ms) = Timing::starting_at(&first, self.stamp_by_arrival);
        let location = builder::recording_location_at(storage_path, &self.cam_id, epoch_ms);
        let description =
            builder::shared_recording_pipeline(&location, segment_minutes, with_audio);
        let pipeline = match builder::build(&description) {
            Ok(pipeline) => pipeline,
            Err(error) => return failed(error.to_string()),
        };
        // Each segment into the folder of the day it is written (a run can last days).
        builder::file_segments_by_day(&pipeline, self.segment_placement());
        let input = |name: &str| {
            pipeline
                .by_name(name)
                .and_then(|e| e.downcast::<gstreamer_app::AppSrc>().ok())
        };
        let (Some(video_in), Some(tap)) = (
            input(builder::RECORDING_VIDEO_INPUT),
            pipeline.by_name("ingest_tap"),
        ) else {
            return failed("recording pipeline has no input".into());
        };
        video_in.set_caps(Some(&first.caps));
        let audio_in = input(builder::RECORDING_AUDIO_INPUT);
        if let (Some(audio_in), Some(caps)) = (&audio_in, &audio_caps) {
            audio_in.set_caps(Some(caps));
        }
        let units = self.count_at_tap(&tap);
        self.count_written(&pipeline);
        warn_when_the_writer_falls_behind(&pipeline, &self.cam_id);
        self.segment_opened = false;
        let now = Instant::now();
        let sound_recordable = !self.audio_failed
            && self
                .audio
                .as_ref()
                .and_then(Option::as_deref)
                .is_some_and(crate::pipeline::audio::recordable);
        let mut feed = Feed {
            timing,
            video: (video_in, first.caps.clone()),
            audio: audio_in.zip(audio_caps),
            sound_wanted: sound_recordable && now >= self.sound_retry_at,
            last_sound: now,
            unrecorded_sound_since: None,
            skipped_since: None,
            restart: None,
            first_arrived_us: first.arrived_us,
            timestamps: TimestampWatch::default(),
        };
        let mut queued = vec![(first, false)];
        queued.extend(pending);
        let end = self.pump(
            &pipeline,
            &tap,
            &units,
            subscription,
            &mut feed,
            queued,
            seen,
        );
        if matches!(end, RunEnd::NewRun { why, .. } if why == SOUND_IS_BACK) {
            // If the next run gets no sound either, do not try again soon.
            self.sound_retry_at = Instant::now() + SOUND_RETRY;
        }
        if matches!(end, RunEnd::NewRun { why, .. } if why == TIMESTAMPS_STUCK) {
            tracing::warn!(cam_id = %self.cam_id, "The camera's timestamps do not advance; recording by the time its video arrives");
            self.stamp_by_arrival = true;
            self.review_warning(Instant::now());
        }
        if with_audio && !self.segment_opened && matches!(end, RunEnd::Failed(_)) {
            self.audio_failed = true;
            tracing::warn!(cam_id = %self.cam_id, "Recording with audio did not start; recording video only");
        }
        let _ = pipeline.set_state(gstreamer::State::Null);
        let _ = pipeline.state(Some(gstreamer::ClockTime::from_seconds(5)));
        end
    }

    #[allow(clippy::too_many_arguments)]
    fn pump(
        &mut self,
        pipeline: &gstreamer::Pipeline,
        tap: &gstreamer::Element,
        units: &AtomicU64,
        subscription: &Subscription,
        feed: &mut Feed,
        queued: Vec<(SharedUnit, bool)>,
        seen: &mut u64,
    ) -> RunEnd {
        let failed = |reason: String| RunEnd::Failed(Attempt::RecordingFailed { reason });
        if pipeline.set_state(gstreamer::State::Playing).is_err() {
            return failed("recording pipeline would not start".into());
        }
        let Some(bus) = pipeline.bus() else {
            return failed("recording pipeline has no bus".into());
        };
        let mut writes = WriteWatch::new(self.write_stall, self.progress.written());
        let steady = Instant::now();
        let clock_at_start = clock_offset_ms(steady);
        for (unit, after_gap) in queued {
            if let Some(end) = feed.push(&unit, after_gap, Instant::now()) {
                finalize(pipeline, &self.cam_id);
                return end;
            }
        }
        let mut segment_open = false;
        let mut info_complete = false;
        let mut last_units = 0;
        loop {
            if self.stopped() {
                finalize(pipeline, &self.cam_id);
                return RunEnd::Stopped;
            }
            self.follow_hub(subscription, seen);
            let count = units.load(Ordering::Relaxed);
            let now = Instant::now();
            if writes.stalled(count, self.progress.written(), now) {
                // The end of the stream lets a writer that waits for sound
                // finish what it holds.
                finalize(pipeline, &self.cam_id);
                return RunEnd::Failed(self.write_stalled());
            }
            if writes.recovered(now) {
                self.progress.recovered();
            }
            feed.watch_sound(now);
            if !self.format_changes.is_empty() {
                self.review_warning(now);
            }
            if feed.restart.is_none() && clock_was_set(clock_at_start, clock_offset_ms(steady)) {
                feed.restart = Some("the computer's clock was set");
            }
            if count != last_units {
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
                last_units = count;
            }
            if !info_complete {
                if let Some(mut info) = tap_stream_info(tap) {
                    info_complete = info.resolution.is_some();
                    info.audio = self.audio.clone().flatten();
                    self.publish_stream_info(info);
                }
            }
            while let Some(message) = bus.pop() {
                match message.view() {
                    gstreamer::MessageView::Error(error) => {
                        return failed(format!(
                            "{}: {}",
                            error.error(),
                            error.debug().unwrap_or_default()
                        ));
                    }
                    gstreamer::MessageView::Eos(_) => {
                        return failed("Recording ended (EOS)".into());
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
            // The writer is behind: leave units in the subscription, whose
            // own bound decides what is lost; never block the camera. (The
            // stall check above ends a wait that does not end by itself.)
            if feed.video.0.current_level_bytes() > INPUT_LIMIT_BYTES {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            match subscription.recv(POLL_SLICE) {
                Some(Delivery::Unit { unit, after_gap }) => {
                    if let Some(end) = feed.push(&unit, after_gap, Instant::now()) {
                        finalize(pipeline, &self.cam_id);
                        return end;
                    }
                }
                Some(Delivery::Discontinuity { .. }) => {
                    finalize(pipeline, &self.cam_id);
                    return RunEnd::Discontinuity;
                }
                None if subscription.state().phase == Phase::Closed => {
                    finalize(pipeline, &self.cam_id);
                    return RunEnd::Stopped;
                }
                None => {}
            }
        }
    }
}

const SOUND_IS_BACK: &str = "the camera's sound is back";

/// Where a run's units go.
struct Feed {
    timing: Timing,
    video: (gstreamer_app::AppSrc, gstreamer::Caps),
    audio: Option<(gstreamer_app::AppSrc, gstreamer::Caps)>,
    /// The camera has sound this run does not record, and may be restarted
    /// to pick it up.
    sound_wanted: bool,
    /// When this run's sound last arrived.
    last_sound: Instant,
    /// Since when sound arrives that this run does not record.
    unrecorded_sound_since: Option<Instant>,
    /// Since when video arrives stamped before the run's start.
    skipped_since: Option<Instant>,
    /// Start a new run at the next keyframe, and why.
    restart: Option<&'static str>,
    /// When the run's first picture arrived (µs).
    first_arrived_us: i64,
    /// Whether the camera's timestamps advance.
    timestamps: TimestampWatch,
}

impl Feed {
    /// Push `unit` into the recording; `Some` when the run must end here.
    fn push(&mut self, unit: &SharedUnit, after_gap: bool, now: Instant) -> Option<RunEnd> {
        match unit.media {
            Media::Video => self.push_video(unit, after_gap, now),
            Media::Audio => {
                self.push_sound(unit, after_gap, now);
                None
            }
        }
    }

    fn push_video(&mut self, unit: &SharedUnit, after_gap: bool, now: Instant) -> Option<RunEnd> {
        if unit.caps != self.video.1 {
            return Some(RunEnd::NewRun {
                first: unit.keyframe().then(|| unit.clone()),
                why: FORMAT_CHANGED,
            });
        }
        if unit.keyframe() {
            if let Some(why) = self.restart {
                return Some(RunEnd::NewRun {
                    first: Some(unit.clone()),
                    why,
                });
            }
        }
        let stamped = unit
            .buffer
            .dts()
            .or(unit.buffer.pts())
            .map(gstreamer::ClockTime::nseconds);
        if !self.timing.by_arrival
            && self.restart.is_none()
            && self.timestamps.picture(
                stamped,
                unit.arrived_us.saturating_sub(self.first_arrived_us),
            )
        {
            self.restart = Some(TIMESTAMPS_STUCK);
        }
        let Some(buffer) = self.timing.rebase(unit, after_gap) else {
            // Stamped before the run started. A few are sound's and
            // reordered pictures' business; video that stays there means the
            // camera's clock went back, and would be dropped for ever.
            let since = *self.skipped_since.get_or_insert(now);
            return (now.duration_since(since) >= TIMELINE_TIMEOUT).then(|| RunEnd::NewRun {
                first: None,
                why: "the camera's timestamps went back",
            });
        };
        self.skipped_since = None;
        match self.video.0.push_buffer(buffer) {
            Ok(_) => None,
            // Flushing: the pipeline is stopping.
            Err(gstreamer::FlowError::Flushing) => None,
            Err(error) => Some(RunEnd::Failed(Attempt::RecordingFailed {
                reason: format!("the recording did not take the camera's video: {error:?}"),
            })),
        }
    }

    /// Sound never ends a run by itself and never waits: what the run cannot
    /// take is dropped, and a change is picked up at the next keyframe.
    fn push_sound(&mut self, unit: &SharedUnit, after_gap: bool, now: Instant) {
        let Some((input, caps)) = &self.audio else {
            if self.sound_wanted && self.restart.is_none() {
                let since = *self.unrecorded_sound_since.get_or_insert(now);
                if now.duration_since(since) >= SOUND_BACK {
                    self.restart = Some(SOUND_IS_BACK);
                }
            }
            return;
        };
        if unit.caps != *caps {
            self.restart
                .get_or_insert("the camera's sound format changed");
            return;
        }
        self.last_sound = now;
        if input.current_level_bytes() > SOUND_INPUT_LIMIT_BYTES {
            return;
        }
        if let Some(buffer) = self.timing.rebase(unit, after_gap) {
            let _ = input.push_buffer(buffer);
        }
    }

    /// A run records sound and none arrived for [`SOUND_TIMEOUT`]: the
    /// segment writer holds the picture back while it waits for it.
    fn watch_sound(&mut self, now: Instant) {
        if self.audio.is_some()
            && self.restart.is_none()
            && now.duration_since(self.last_sound) >= SOUND_TIMEOUT
        {
            self.restart = Some("the camera's sound stopped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(dts_ms: Option<u64>, pts_ms: u64, arrived_ms: i64) -> SharedUnit {
        gstreamer::init().unwrap();
        let mut buffer = gstreamer::Buffer::from_slice(vec![0u8; 8]);
        {
            let b = buffer.get_mut().unwrap();
            b.set_pts(gstreamer::ClockTime::from_mseconds(pts_ms));
            if let Some(dts) = dts_ms {
                b.set_dts(gstreamer::ClockTime::from_mseconds(dts));
            }
        }
        SharedUnit {
            media: Media::Video,
            buffer,
            caps: gstreamer::Caps::new_empty_simple("video/x-h264"),
            arrived_us: arrived_ms * 1000,
            frame: None,
        }
    }

    fn input() -> gstreamer_app::AppSrc {
        gstreamer::init().unwrap();
        gstreamer::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast()
            .unwrap()
    }

    fn sound(pts_ms: u64, caps: &str) -> SharedUnit {
        let mut unit = unit(None, pts_ms, 0);
        unit.media = Media::Audio;
        unit.caps = gstreamer::Caps::new_empty_simple(caps);
        unit
    }

    fn delta(pts_ms: u64) -> SharedUnit {
        let mut unit = unit(None, pts_ms, 0);
        unit.buffer
            .get_mut()
            .unwrap()
            .set_flags(gstreamer::BufferFlags::DELTA_UNIT);
        unit
    }

    /// A run that started at 1.000 s, with or without sound.
    fn feed(with_sound: bool, now: Instant) -> Feed {
        let first = unit(None, 1_000, 0);
        Feed {
            timing: Timing::starting_at(&first, false).0,
            first_arrived_us: first.arrived_us,
            timestamps: TimestampWatch::default(),
            video: (input(), first.caps.clone()),
            audio: with_sound.then(|| (input(), gstreamer::Caps::new_empty_simple("audio/x-alaw"))),
            sound_wanted: !with_sound,
            last_sound: now,
            unrecorded_sound_since: None,
            skipped_since: None,
            restart: None,
        }
    }

    fn new_run_at(end: Option<RunEnd>) -> Option<(bool, &'static str)> {
        match end {
            Some(RunEnd::NewRun { first, why }) => Some((first.is_some(), why)),
            _ => None,
        }
    }

    /// A camera that stops sending the sound a run records made the segment
    /// writer hold the picture back for ever. The run now ends at the next
    /// keyframe, where the following one starts without a gap.
    #[test]
    fn sound_that_stops_ends_the_run_at_the_next_keyframe() {
        let start = Instant::now();
        let mut feed = feed(true, start);
        feed.push(&sound(1_010, "audio/x-alaw"), false, start);
        feed.watch_sound(start + SOUND_TIMEOUT - Duration::from_secs(1));
        assert!(feed.restart.is_none(), "a pause is not the end of sound");
        let later = start + SOUND_TIMEOUT;
        feed.watch_sound(later);
        // Pictures in between still go to this run.
        assert!(feed.push(&delta(1_040), false, later).is_none());
        assert_eq!(
            new_run_at(feed.push(&unit(None, 1_080, 0), false, later)),
            Some((true, "the camera's sound stopped"))
        );
    }

    #[test]
    fn sound_that_comes_back_is_picked_up_at_the_next_keyframe() {
        let start = Instant::now();
        let mut feed = feed(false, start);
        feed.push(&sound(1_010, "audio/x-alaw"), false, start);
        assert!(feed.push(&unit(None, 1_040, 0), false, start).is_none());
        feed.push(&sound(6_010, "audio/x-alaw"), false, start + SOUND_BACK);
        assert_eq!(
            new_run_at(feed.push(&unit(None, 6_040, 0), false, start + SOUND_BACK)),
            Some((true, SOUND_IS_BACK))
        );
        // Not when the camera's sound cannot be recorded, or was tried lately.
        let mut feed = self::feed(false, start);
        feed.sound_wanted = false;
        feed.push(&sound(1_010, "audio/x-alaw"), false, start);
        feed.push(&sound(9_010, "audio/x-alaw"), false, start + SOUND_BACK * 2);
        assert!(feed.restart.is_none());
    }

    #[test]
    fn a_change_of_sound_format_waits_for_a_keyframe_and_loses_no_picture() {
        let start = Instant::now();
        let mut feed = feed(true, start);
        feed.push(&sound(1_010, "audio/mpeg"), false, start);
        assert!(feed.push(&delta(1_040), false, start).is_none());
        assert_eq!(
            new_run_at(feed.push(&unit(None, 1_080, 0), false, start)),
            Some((true, "the camera's sound format changed"))
        );
    }

    /// Video stamped before the run's start was dropped without a count or
    /// a limit: a camera whose clock went back was never recorded again.
    #[test]
    fn video_from_before_the_run_starts_a_new_run_after_a_while() {
        let start = Instant::now();
        let mut feed = feed(false, start);
        assert!(feed.push(&delta(900), false, start).is_none());
        assert!(feed
            .push(
                &delta(940),
                false,
                start + TIMELINE_TIMEOUT - Duration::from_secs(1)
            )
            .is_none());
        assert_eq!(
            new_run_at(feed.push(&delta(980), false, start + TIMELINE_TIMEOUT)),
            Some((false, "the camera's timestamps went back"))
        );
        // One picture on the run's clock ends the count.
        let mut feed = self::feed(false, start);
        assert!(feed.push(&delta(900), false, start).is_none());
        assert!(feed.push(&delta(1_040), false, start).is_none());
        assert!(feed
            .push(&delta(900), false, start + TIMELINE_TIMEOUT)
            .is_none());
    }

    /// 25 pictures a second for `seconds`, each stamped by `stamp(index)`;
    /// whether the watch called them stuck, and at which picture.
    fn judged(seconds: u32, stamp: impl Fn(u32) -> Option<u64>) -> Option<u32> {
        let mut watch = TimestampWatch::default();
        (0..seconds * 25).find(|&index| watch.picture(stamp(index), i64::from(index) * 40_000))
    }

    /// A camera whose timestamps are frozen or missing made one file grow
    /// for hours: the writer cuts files by the camera's time. Noticed after
    /// 10 s of pictures; the next run is stamped by arrival.
    #[test]
    fn timestamps_that_do_not_advance_are_noticed_and_replaced_by_arrival_time() {
        let ms = |ms: u64| Some(ms * 1_000_000);
        // Frozen, or missing: noticed after 10 s.
        assert_eq!(judged(60, |_| ms(5_000)), Some(250));
        assert_eq!(judged(60, |_| None), Some(250));
        // A normal camera.
        assert_eq!(judged(600, |i| ms(u64::from(i) * 40)), None);
        // B-frames without decoding times: a reordered picture falls behind
        // the latest (I P B B: 0, 120, 40, 80, ...), not stuck.
        assert_eq!(
            judged(600, |i| {
                let group = u64::from(i / 3) * 120;
                ms(match i % 3 {
                    0 => group + 120,
                    1 => group + 40,
                    _ => group + 80,
                })
            }),
            None
        );

        // The run ends at the next keyframe ...
        let start = Instant::now();
        let mut feed = feed(false, start);
        for index in 0..300 {
            let mut frozen = delta(1_000);
            frozen.arrived_us = i64::from(index) * 40_000;
            assert!(feed.push(&frozen, false, start).is_none());
        }
        let mut key = unit(None, 1_000, 0);
        key.arrived_us = 12_000_000;
        assert_eq!(
            new_run_at(feed.push(&key, false, start)),
            Some((true, TIMESTAMPS_STUCK))
        );
        // ... and the next one advances with arrival, whatever the camera says.
        let (timing, epoch_ms) = Timing::starting_at(&key, true);
        assert_eq!(epoch_ms, 12_000);
        let mut later = delta(1_000);
        later.arrived_us = 12_040_000;
        let rebased = timing.rebase(&later, false).unwrap();
        assert_eq!(rebased.pts(), Some(gstreamer::ClockTime::from_mseconds(40)));
        assert_eq!(rebased.dts(), None);
    }

    /// A camera that pauses for seconds and goes on is not one whose
    /// timestamps do not advance: they are judged picture by picture, not
    /// against the time that passed.
    #[test]
    fn a_camera_that_pauses_and_goes_on_is_not_stuck() {
        let mut watch = TimestampWatch::default();
        // One second of pictures, a 15 s pause, then pictures again whose
        // timestamps carry on from where they stopped.
        for index in 0..25u32 {
            assert!(!watch.picture(
                Some(u64::from(index) * 40_000_000),
                i64::from(index) * 40_000
            ));
        }
        for index in 25..300u32 {
            let arrived = 15_000_000 + i64::from(index) * 40_000;
            assert!(
                !watch.picture(Some(u64::from(index) * 40_000_000), arrived),
                "picture {index}"
            );
        }
        // Through the feed too: no new run.
        let start = Instant::now();
        let mut feed = feed(false, start);
        for index in 0..300u32 {
            let mut picture = delta(1_000 + u64::from(index) * 40);
            picture.arrived_us =
                if index < 25 { 0 } else { 15_000_000 } + i64::from(index) * 40_000;
            assert!(
                feed.push(&picture, false, start).is_none(),
                "picture {index}"
            );
        }
        assert!(feed.restart.is_none());
    }

    /// A run is placed on the timeline by the clock's reading at its start.
    #[test]
    fn a_clock_set_while_a_run_records_is_noticed_and_its_ticking_is_not() {
        let start = Instant::now();
        let reading = clock_offset_ms(start);
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            !clock_was_set(reading, clock_offset_ms(start)),
            "it only ticked"
        );
        let minute = 60_000i128;
        assert!(
            !clock_was_set(reading, reading + 59_000),
            "under a minute: drift"
        );
        assert!(clock_was_set(reading, reading + minute), "set forward");
        assert!(clock_was_set(reading, reading - 3 * minute), "set back");
        // A Raspberry Pi that started in 1970 and learnt the time.
        assert!(clock_was_set(
            reading,
            reading + 56 * 365 * 24 * 60 * minute
        ));
    }

    #[test]
    fn a_format_change_starts_a_new_run_at_once_on_a_keyframe() {
        let start = Instant::now();
        let mut feed = feed(false, start);
        let mut changed = unit(None, 1_040, 0);
        changed.caps = gstreamer::Caps::new_empty_simple("video/x-h265");
        assert_eq!(
            new_run_at(feed.push(&changed, false, start)),
            Some((true, FORMAT_CHANGED))
        );
        let mut changed = delta(1_080);
        changed.caps = gstreamer::Caps::new_empty_simple("video/x-h265");
        assert_eq!(
            new_run_at(feed.push(&changed, false, start)),
            Some((false, FORMAT_CHANGED)),
            "not a keyframe: the next run waits for one"
        );
    }

    #[test]
    fn a_run_starts_at_its_first_keyframe_and_keeps_wall_time() {
        // A B-frame stream: the keyframe decodes at 5.000 s and shows at 5.080 s.
        let first = unit(Some(5_000), 5_080, 1_700_000_000_000);
        let (timing, epoch_ms) = Timing::starting_at(&first, false);
        let rebased = timing.rebase(&first, false).unwrap();
        assert_eq!(rebased.dts(), Some(gstreamer::ClockTime::ZERO));
        assert_eq!(rebased.pts(), Some(gstreamer::ClockTime::from_mseconds(80)));
        // epoch + the segment's first timestamp = when the picture arrived.
        assert_eq!(epoch_ms + 80, 1_700_000_000_000);
        // The shared buffer itself is untouched (other subscribers see it).
        assert_eq!(
            first.buffer.pts(),
            Some(gstreamer::ClockTime::from_mseconds(5_080))
        );
        let later = timing.rebase(&unit(Some(5_040), 5_200, 0), true).unwrap();
        assert_eq!(later.pts(), Some(gstreamer::ClockTime::from_mseconds(200)));
        assert!(later.flags().contains(gstreamer::BufferFlags::DISCONT));
        assert!(
            timing.rebase(&unit(None, 4_990, 0), false).is_none(),
            "sound from before the run's first picture is left out"
        );
    }
}
