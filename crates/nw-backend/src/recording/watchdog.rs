//! The recording watchdog: every camera that should be recording is checked
//! every [`TICK`] for video that reached a file, whatever its status says.
//!
//! The recorder's own thread ends a run that stops writing
//! ([`crate::pipeline::ingest`], `WRITE_STALL_TIMEOUT`), and a camera
//! connection that sends nothing usable is reconnected by its hub
//! (`streams::KEYFRAME_TIMEOUT`). This is the check from outside for
//! whatever those miss (a thread that hangs or died, a wait nobody thought
//! of): it does not trust what they report, only what was written.
//!
//! Steps, smallest first, for a camera that should record and wrote nothing:
//!
//! | Nothing written for | Step |
//! |---|---|
//! | [`RESTART_AFTER`] | restart that camera's recording |
//! | [`RECONNECT_AFTER`] | drop and open again that camera's connection |
//! | [`GIVE_UP_AFTER`] | its recording is failed, with the reason (an event) |
//! | then every [`RETRY_EVERY`] | reconnect and restart again |
//!
//! A recorder thread that stopped running its loop ([`HUNG_AFTER`]) is
//! replaced at once. A write ends the count.
//!
//! Last resort: when three or more cameras, and more than half of those
//! that should record, were given up on, the cause is probably the recorder
//! itself, and it restarts ([`crate::self_restart`]: once a day at most for
//! this, never during an export).
//!
//! What it leaves alone: a camera not asked to record (stopped by hand, a
//! schedule that says off), a recording location that is missing (the
//! storage guard's), and a camera that is offline or refuses the password
//! (its own event; retrying a refused password locks accounts).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nw_core::camera::CameraId;
use tokio::sync::{broadcast, RwLock};

use crate::app_state::AppState;
use crate::recording::progress::Progress;

pub const TICK: Duration = Duration::from_secs(30);
/// Longer than the recorder's own limits, so it acts first and says why.
pub const RESTART_AFTER: Duration = Duration::from_secs(180);
pub const RECONNECT_AFTER: Duration = Duration::from_secs(360);
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(540);
pub const RETRY_EVERY: Duration = Duration::from_secs(300);
/// A recorder's loop passes several times a second; its longest blocking
/// steps (finishing a file, stopping a pipeline) are bounded well below this.
pub const HUNG_AFTER: Duration = Duration::from_secs(60);

/// One camera as the watchdog sees it at a tick.
#[derive(Debug, Clone)]
pub struct Sample {
    pub id: CameraId,
    /// Asked to record, to a location that is there, from a source that can
    /// be recorded.
    pub should_record: bool,
    /// The camera is offline or refuses the password.
    pub camera_down: bool,
    /// Buffers written to its files so far.
    pub written: u64,
    /// How long ago its recorder's loop last passed (`None`: never yet).
    pub since_beat: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Stop the camera's recorder and start a new one.
    RestartRecording { id: CameraId, reason: String },
    /// Drop and open again the camera's connection.
    ReconnectCamera { id: CameraId, reason: String },
    /// The steps did not help: the recording is failed for `reason`.
    GiveUp { id: CameraId, reason: String },
}

#[derive(Debug)]
struct Watched {
    /// Since when it should record and nothing was written.
    quiet_since: Instant,
    written: u64,
    restarted: bool,
    reconnected: bool,
    /// Given up at; retried from then on.
    gave_up: Option<Instant>,
    last_retry: Option<Instant>,
    /// When a hung recorder was last replaced.
    replaced: Option<Instant>,
}

impl Watched {
    fn new(now: Instant, written: u64) -> Self {
        Self {
            quiet_since: now,
            written,
            restarted: false,
            reconnected: false,
            gave_up: None,
            last_retry: None,
            replaced: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Watchdog {
    cameras: HashMap<CameraId, Watched>,
}

fn minutes(quiet: Duration) -> String {
    let minutes = quiet.as_secs() / 60;
    format!(
        "no video reached a file for {minutes} minute{}",
        if minutes == 1 { "" } else { "s" }
    )
}

impl Watchdog {
    /// Cameras given up on, of those watched (the ones that should record).
    pub fn given_up(&self) -> (usize, usize) {
        let given_up = self
            .cameras
            .values()
            .filter(|watched| watched.gave_up.is_some())
            .count();
        (given_up, self.cameras.len())
    }

    /// Whether so many cameras are unrecorded that the recorder itself is
    /// the likely cause.
    pub fn recorder_suspected(&self) -> bool {
        let (given_up, watched) = self.given_up();
        given_up >= 3 && given_up * 2 > watched
    }

    /// Take the cameras as read at `now`; what to do about them.
    pub fn observe(&mut self, samples: &[Sample], now: Instant) -> Vec<Action> {
        self.cameras
            .retain(|id, _| samples.iter().any(|sample| &sample.id == id));
        let mut actions = Vec::new();
        for sample in samples {
            if !sample.should_record || sample.camera_down {
                // Not this watchdog's: start counting again when it is.
                self.cameras.remove(&sample.id);
                continue;
            }
            let watched = self
                .cameras
                .entry(sample.id.clone())
                .or_insert_with(|| Watched::new(now, sample.written));
            if sample.written != watched.written {
                let replaced = watched.replaced;
                *watched = Watched::new(now, sample.written);
                watched.replaced = replaced;
                continue;
            }
            let id = sample.id.clone();
            let hung = sample.since_beat.is_some_and(|age| age >= HUNG_AFTER);
            if hung
                && watched
                    .replaced
                    .is_none_or(|at| now.duration_since(at) >= HUNG_AFTER)
            {
                watched.replaced = Some(now);
                actions.push(Action::RestartRecording {
                    id,
                    reason: format!(
                        "its recorder stopped responding {} s ago",
                        sample.since_beat.unwrap_or_default().as_secs()
                    ),
                });
                continue;
            }
            let quiet = now.duration_since(watched.quiet_since);
            if let Some(gave_up) = watched.gave_up {
                let last = watched.last_retry.unwrap_or(gave_up);
                if now.duration_since(last) >= RETRY_EVERY {
                    watched.last_retry = Some(now);
                    actions.push(Action::ReconnectCamera {
                        id: id.clone(),
                        reason: minutes(quiet),
                    });
                    actions.push(Action::RestartRecording {
                        id,
                        reason: minutes(quiet),
                    });
                }
            } else if quiet >= GIVE_UP_AFTER {
                watched.gave_up = Some(now);
                actions.push(Action::GiveUp {
                    id,
                    reason: format!(
                        "{}, after restarting its recording and its connection",
                        minutes(quiet)
                    ),
                });
            } else if quiet >= RECONNECT_AFTER && !watched.reconnected {
                watched.reconnected = true;
                actions.push(Action::ReconnectCamera {
                    id,
                    reason: minutes(quiet),
                });
            } else if quiet >= RESTART_AFTER && !watched.restarted {
                watched.restarted = true;
                actions.push(Action::RestartRecording {
                    id,
                    reason: minutes(quiet),
                });
            }
        }
        actions
    }
}

/// The cameras as the watchdog reads them, with each one's progress.
fn samples(st: &AppState) -> Vec<(Sample, Arc<Progress>)> {
    let states = st.supervisor_states();
    st.config
        .cameras
        .iter()
        .map(|cam| {
            let progress = Arc::clone(&st.stream_health.counters_for(&cam.id).recording);
            let state = states.get(&cam.id).map(String::as_str);
            let sample = Sample {
                id: cam.id.clone(),
                should_record: st.recording.wants_recording(&cam.id)
                    && st.storage_blocked(&cam.id).is_none()
                    && !st.recording_unsupported(&cam.id),
                camera_down: matches!(
                    state,
                    Some(
                        "offline"
                            | crate::pipeline::supervisor::UNAUTHORIZED
                            | crate::pipeline::supervisor::CERTIFICATE_CHANGED
                    )
                ),
                written: progress.written(),
                since_beat: progress.since_beat(),
            };
            (sample, progress)
        })
        .collect()
}

/// Carry out `actions`.
async fn act(state: &Arc<RwLock<AppState>>, actions: Vec<Action>) {
    if actions.is_empty() {
        return;
    }
    let mut st = state.write().await;
    for action in actions {
        let (id, reason) = match &action {
            Action::RestartRecording { id, reason }
            | Action::ReconnectCamera { id, reason }
            | Action::GiveUp { id, reason } => (id, reason),
        };
        let Some(cam) = st.config.cameras.iter().find(|cam| &cam.id == id).cloned() else {
            continue;
        };
        match &action {
            Action::RestartRecording { .. } => {
                tracing::warn!(cam_id = %id, reason = %reason, "Recording watchdog: restarting the camera's recording");
                st.restart_ingest(&cam);
            }
            Action::ReconnectCamera { .. } => {
                let open = st.streams.reconnect(&cam, reason);
                tracing::warn!(cam_id = %id, reason = %reason, open, "Recording watchdog: reconnecting the camera");
            }
            Action::GiveUp { .. } => {
                tracing::error!(cam_id = %id, reason = %reason, "Recording watchdog: the camera is not being recorded");
                st.stream_health.counters_for(id).recording.give_up(reason);
            }
        }
    }
}

/// Check every camera's recording every [`TICK`] until shutdown.
pub async fn run(
    state: Arc<RwLock<AppState>>,
    shutdown_tx: broadcast::Sender<()>,
    mut shutdown: broadcast::Receiver<()>,
) {
    let mut watchdog = Watchdog::default();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shutdown.recv() => return,
        }
        let read: Vec<Sample> = {
            let st = state.read().await;
            samples(&st).into_iter().map(|(sample, _)| sample).collect()
        };
        let actions = watchdog.observe(&read, Instant::now());
        let gave_up = actions
            .iter()
            .any(|action| matches!(action, Action::GiveUp { .. }));
        act(&state, actions).await;
        if gave_up && watchdog.recorder_suspected() {
            let (given_up, watched) = watchdog.given_up();
            let reason = format!(
                "{given_up} of {watched} cameras were not being recorded after their \
                 recordings and connections were restarted"
            );
            crate::self_restart::request(
                &state,
                &shutdown_tx,
                crate::self_restart::Kind::Recording,
                &reason,
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(written: u64) -> Sample {
        Sample {
            id: "cam".into(),
            should_record: true,
            camera_down: false,
            written,
            since_beat: Some(Duration::from_millis(50)),
        }
    }

    fn kinds(actions: &[Action]) -> Vec<&'static str> {
        actions
            .iter()
            .map(|action| match action {
                Action::RestartRecording { .. } => "restart",
                Action::ReconnectCamera { .. } => "reconnect",
                Action::GiveUp { .. } => "give up",
            })
            .collect()
    }

    /// Every tick for `minutes`, the camera as `sample`; what was done, with
    /// the minute it was done in.
    fn watch(
        watchdog: &mut Watchdog,
        start: Instant,
        from_tick: u64,
        ticks: u64,
        sample: impl Fn(u64) -> Sample,
    ) -> Vec<(u64, &'static str)> {
        let mut done = Vec::new();
        for tick in from_tick..from_tick + ticks {
            let now = start + TICK * u32::try_from(tick).unwrap();
            for kind in kinds(&watchdog.observe(&[sample(tick)], now)) {
                done.push((tick * TICK.as_secs() / 60, kind));
            }
        }
        done
    }

    /// The camera reads fine and nothing is written.
    #[test]
    fn a_camera_that_writes_nothing_is_restarted_reconnected_and_then_reported() {
        let start = Instant::now();
        let mut watchdog = Watchdog::default();
        // 20 minutes of ticks, the written count never moving.
        let done = watch(&mut watchdog, start, 0, 40, |_| sample(1_000));
        assert_eq!(
            done,
            vec![
                (3, "restart"),
                (6, "reconnect"),
                (9, "give up"),
                (14, "reconnect"),
                (14, "restart"),
                (19, "reconnect"),
                (19, "restart"),
            ]
        );
    }

    #[test]
    fn a_camera_that_writes_is_left_alone() {
        let start = Instant::now();
        let mut watchdog = Watchdog::default();
        let done = watch(&mut watchdog, start, 0, 240, |tick| sample(tick * 700));
        assert_eq!(done, vec![]);
    }

    #[test]
    fn a_write_ends_the_count() {
        let start = Instant::now();
        let mut watchdog = Watchdog::default();
        // Quiet for 5 minutes: restarted once.
        let done = watch(&mut watchdog, start, 0, 11, |_| sample(10));
        assert_eq!(done, vec![(3, "restart")]);
        // It writes again, then goes quiet again: the steps start over.
        let done = watch(&mut watchdog, start, 11, 1, |_| sample(500));
        assert_eq!(done, vec![]);
        let done = watch(&mut watchdog, start, 12, 9, |_| sample(500));
        assert_eq!(done, vec![(8, "restart")]);
    }

    #[test]
    fn the_message_says_how_long_and_what_was_tried() {
        let start = Instant::now();
        let mut watchdog = Watchdog::default();
        let mut reasons = Vec::new();
        for tick in 0..19u32 {
            for action in watchdog.observe(&[sample(1)], start + TICK * tick) {
                if let Action::GiveUp { reason, .. } = action {
                    reasons.push(reason);
                }
            }
        }
        assert_eq!(
            reasons,
            vec!["no video reached a file for 9 minutes, after restarting its recording and its connection"]
        );
    }

    /// Stopped by hand, a schedule that says off, a missing drive, an
    /// offline camera, a refused password: someone else's, or nobody's.
    #[test]
    fn a_camera_that_should_not_record_or_is_down_is_never_touched() {
        let start = Instant::now();
        for (should_record, camera_down) in [(false, false), (true, true), (false, true)] {
            let mut watchdog = Watchdog::default();
            let done = watch(&mut watchdog, start, 0, 60, |_| Sample {
                should_record,
                camera_down,
                ..sample(1)
            });
            assert_eq!(done, vec![], "{should_record} {camera_down}");
        }
        // Coming back starts the count from then, not from before.
        let mut watchdog = Watchdog::default();
        let done = watch(&mut watchdog, start, 0, 20, |_| Sample {
            camera_down: true,
            ..sample(1)
        });
        assert_eq!(done, vec![]);
        let done = watch(&mut watchdog, start, 20, 5, |_| sample(1));
        assert_eq!(done, vec![], "2 minutes after it came back");
        let done = watch(&mut watchdog, start, 25, 2, |_| sample(1));
        assert_eq!(done, vec![(13, "restart")]);
    }

    #[test]
    fn a_recorder_that_stopped_running_is_replaced_at_once_but_not_in_a_loop() {
        let start = Instant::now();
        let mut watchdog = Watchdog::default();
        let hung = |tick: u64| Sample {
            since_beat: Some(Duration::from_secs(60 + tick * 30)),
            ..sample(1)
        };
        let done = watch(&mut watchdog, start, 0, 5, hung);
        assert_eq!(
            done,
            vec![(0, "restart"), (1, "restart"), (2, "restart")],
            "once a minute while it stays hung"
        );
        let mut watchdog = Watchdog::default();
        let actions = watchdog.observe(&[hung(0)], start);
        assert!(
            matches!(&actions[0], Action::RestartRecording { reason, .. }
                if reason == "its recorder stopped responding 60 s ago"),
            "{actions:?}"
        );
    }

    #[test]
    fn the_recorder_is_suspected_only_when_most_cameras_are_unrecorded() {
        let start = Instant::now();
        let cameras = |quiet: usize, writing: usize, tick: u64| -> Vec<Sample> {
            (0..quiet + writing)
                .map(|index| Sample {
                    id: format!("cam-{index}"),
                    ..sample(if index < quiet { 1 } else { tick * 700 })
                })
                .collect()
        };
        let run = |quiet: usize, writing: usize| {
            let mut watchdog = Watchdog::default();
            for tick in 0..20u32 {
                watchdog.observe(
                    &cameras(quiet, writing, u64::from(tick)),
                    start + TICK * tick,
                );
            }
            (watchdog.given_up(), watchdog.recorder_suspected())
        };
        // One camera with a stream nothing can use: its own fault, and a
        // restart of everything would not help.
        assert_eq!(run(1, 4), ((1, 5), false));
        assert_eq!(run(2, 0), ((2, 2), false), "fewer than three");
        assert_eq!(run(3, 5), ((3, 8), false), "most cameras record");
        assert_eq!(run(3, 2), ((3, 5), true));
        assert_eq!(run(6, 0), ((6, 6), true));
    }

    #[test]
    fn removed_cameras_are_forgotten() {
        let start = Instant::now();
        let mut watchdog = Watchdog::default();
        watchdog.observe(&[sample(1)], start);
        watchdog.observe(&[], start + TICK);
        assert!(watchdog.cameras.is_empty());
    }
}
