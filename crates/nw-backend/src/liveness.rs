//! Is the recorder itself still running?
//!
//! Only a process that exits is started again (the supervisor, systemd,
//! Docker). A recorder that is alive and stuck (its task runtime blocked, or
//! its shared state held by something that never lets go) answered nothing
//! and recorded on or not, and nobody noticed; on Windows the tray then
//! could not even restart it. One plain thread, which needs neither the
//! runtime nor the state, checks both every second:
//!
//! * the runtime: a task counts up four times a second;
//! * the shared state: it can be read. The recorder's own jobs hold it for a
//!   moment every second too, so a check that finds it taken looks again a few
//!   times ([`LOOK_AGAIN`]): checks in step with such a job would otherwise
//!   find it taken for two minutes on a healthy recorder.
//!
//! Stuck for [`HANG_LIMIT`], the recorder says why (log, and the "NeuroWatch
//! started" event of the next start) and ends itself, so whatever runs it
//! starts it again. While it is healthy it also writes a sign of life to the
//! file its supervisor named (`NW_ALIVE_FILE`), for a process frozen so
//! completely that this thread does not run either.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;

use crate::app_state::AppState;

/// How long the runtime or the state may be stuck. Requests time out long
/// before; nothing the recorder does holds either for this long.
pub const HANG_LIMIT: Duration = Duration::from_secs(120);
const CHECK_EVERY: Duration = Duration::from_secs(1);
const BEAT_EVERY: Duration = Duration::from_millis(250);
/// The pauses before a check that found the state taken looks again. Uneven,
/// and together far longer than any job holds it (up to ~50 ms measured with
/// 256 cameras), yet well within [`CHECK_EVERY`].
const LOOK_AGAIN: [Duration; 5] = [
    Duration::from_millis(7),
    Duration::from_millis(23),
    Duration::from_millis(61),
    Duration::from_millis(113),
    Duration::from_millis(197),
];
/// The checking thread itself did not run for this long: the machine slept,
/// or the process was stopped. Nothing can be concluded from that gap.
const GAP: Duration = Duration::from_secs(15);
/// How often the sign of life is written.
pub const ALIVE_EVERY: Duration = Duration::from_secs(10);
/// The file the supervisor reads the sign of life from.
pub const ALIVE_FILE_ENV: &str = "NW_ALIVE_FILE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Alive,
    /// What is stuck, and for how long.
    Hung(&'static str, Duration),
}

/// When the runtime and the state last showed life.
#[derive(Debug)]
pub struct Tracker {
    limit: Duration,
    beats: u64,
    checked: Instant,
    runtime_ok: Instant,
    state_ok: Instant,
}

impl Tracker {
    pub fn new(now: Instant, limit: Duration) -> Self {
        Self {
            limit,
            beats: 0,
            checked: now,
            runtime_ok: now,
            state_ok: now,
        }
    }

    /// The runtime's count and whether the state could be read, at `now`.
    pub fn observe(&mut self, beats: u64, state_free: bool, now: Instant) -> Verdict {
        if now.duration_since(self.checked) >= GAP {
            self.runtime_ok = now;
            self.state_ok = now;
        }
        self.checked = now;
        if beats != self.beats {
            self.beats = beats;
            self.runtime_ok = now;
        }
        if state_free {
            self.state_ok = now;
        }
        let runtime = now.duration_since(self.runtime_ok);
        let state = now.duration_since(self.state_ok);
        if runtime >= self.limit {
            Verdict::Hung("its tasks stopped running", runtime)
        } else if state >= self.limit {
            Verdict::Hung("its shared state stayed locked", state)
        } else {
            Verdict::Alive
        }
    }
}

/// Whether the state is free (`free`) now or at one of the looks after it.
fn free_within_a_check(mut free: impl FnMut() -> bool, mut pause: impl FnMut(Duration)) -> bool {
    free()
        || LOOK_AGAIN.into_iter().any(|wait| {
            pause(wait);
            free()
        })
}

/// Start the check. Call inside the runtime, once the state exists.
pub fn spawn(state: Arc<RwLock<AppState>>) {
    let beats = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&beats);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(BEAT_EVERY);
        loop {
            tick.tick().await;
            counter.fetch_add(1, Ordering::Relaxed);
        }
    });
    let alive_file = std::env::var_os(ALIVE_FILE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let spawned = std::thread::Builder::new()
        .name("liveness".into())
        .spawn(move || watch(&state, &beats, alive_file));
    if let Err(error) = spawned {
        tracing::warn!(%error, "Could not start the liveness check");
    }
}

fn watch(state: &RwLock<AppState>, beats: &AtomicU64, alive_file: Option<PathBuf>) {
    let mut tracker = Tracker::new(Instant::now(), HANG_LIMIT);
    let mut signs: u64 = 0;
    let mut last_sign: Option<Instant> = None;
    loop {
        std::thread::sleep(CHECK_EVERY);
        let state_free = free_within_a_check(|| state.try_read().is_ok(), std::thread::sleep);
        let now = Instant::now();
        match tracker.observe(beats.load(Ordering::Relaxed), state_free, now) {
            Verdict::Alive => {
                let due = last_sign.is_none_or(|at| now.duration_since(at) >= ALIVE_EVERY);
                if let (true, Some(path)) = (due, &alive_file) {
                    last_sign = Some(now);
                    signs += 1;
                    // A count, not a time: read by change, whatever the clock does.
                    let _ = std::fs::write(path, signs.to_string());
                }
            }
            Verdict::Hung(what, how_long) => {
                let reason = format!(
                    "it stopped responding ({what} for {} s)",
                    how_long.as_secs()
                );
                tracing::error!(reason = %reason, "NeuroWatch is stuck and ends itself to be started again");
                crate::self_restart::note(&reason);
                // Nothing can be shut down in order: the runtime or the state
                // is what is stuck.
                std::process::abort();
            }
        }
    }
}

/// What a supervisor concludes from its child's sign of life.
#[derive(Debug)]
pub struct SignOfLife {
    stale_after: Duration,
    last: Option<String>,
    changed: Instant,
    checked: Instant,
    seen: bool,
}

impl SignOfLife {
    pub fn new(now: Instant, stale_after: Duration) -> Self {
        Self {
            stale_after,
            last: None,
            changed: now,
            checked: now,
            seen: false,
        }
    }

    /// The file's content as read at `now` (`None`: no file). `Some` with
    /// how long it has not changed once the child, having shown life before,
    /// stopped doing so. A child that never wrote one is never judged.
    pub fn observe(&mut self, content: Option<String>, now: Instant) -> Option<Duration> {
        if now.duration_since(self.checked) >= GAP * 2 {
            // The supervisor itself did not run (the machine slept).
            self.changed = now;
        }
        self.checked = now;
        if content.is_some() && content != self.last {
            self.last = content;
            self.changed = now;
            self.seen = true;
            return None;
        }
        let quiet = now.duration_since(self.changed);
        (self.seen && quiet >= self.stale_after).then_some(quiet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    #[test]
    fn a_running_recorder_is_alive() {
        let start = Instant::now();
        let mut tracker = Tracker::new(start, HANG_LIMIT);
        for second in 1..=600 {
            assert_eq!(
                tracker.observe(second * 4, true, at(start, second)),
                Verdict::Alive
            );
        }
    }

    #[test]
    fn a_runtime_that_stopped_is_a_hang_after_the_limit() {
        let start = Instant::now();
        let mut tracker = Tracker::new(start, HANG_LIMIT);
        assert_eq!(tracker.observe(40, true, at(start, 10)), Verdict::Alive);
        // The count stays at 40; the state can still be read.
        for second in 11..130 {
            assert_eq!(tracker.observe(40, true, at(start, second)), Verdict::Alive);
        }
        assert_eq!(
            tracker.observe(40, true, at(start, 130)),
            Verdict::Hung("its tasks stopped running", Duration::from_secs(120))
        );
    }

    #[test]
    fn a_state_that_stays_locked_is_a_hang_and_a_busy_one_is_not() {
        let start = Instant::now();
        let mut tracker = Tracker::new(start, HANG_LIMIT);
        // Busy: locked at most checks, free now and then.
        for second in 1..=600 {
            let free = second % 30 == 0;
            assert_eq!(
                tracker.observe(second * 4, free, at(start, second)),
                Verdict::Alive,
                "second {second}"
            );
        }
        for second in 601..720 {
            assert_eq!(
                tracker.observe(second * 4, false, at(start, second)),
                Verdict::Alive
            );
        }
        assert_eq!(
            tracker.observe(2880, false, at(start, 720)),
            Verdict::Hung("its shared state stayed locked", Duration::from_secs(120))
        );
    }

    /// Ten minutes of checks one second apart, each in step with a job that
    /// holds the state for the first `held` of every second.
    fn checks_in_step_with_a_job(held: Duration) -> Option<Verdict> {
        let start = Instant::now();
        let mut tracker = Tracker::new(start, HANG_LIMIT);
        (1..=600u64).find_map(|second| {
            let into = std::cell::Cell::new(Duration::ZERO);
            let free =
                free_within_a_check(|| into.get() >= held, |wait| into.set(into.get() + wait));
            assert!(into.get() < CHECK_EVERY, "a check ends before the next");
            let verdict = tracker.observe(second * 4, free, at(start, second));
            (verdict != Verdict::Alive).then_some(verdict)
        })
    }

    /// 2026-12-26: 256 healthy cameras, ended after 71 minutes because every
    /// check fell into the ~20 ms its own job held the state.
    #[test]
    fn checks_in_step_with_a_job_that_holds_the_state_are_not_a_hang() {
        for held in [1, 20, 50, 200] {
            assert_eq!(
                checks_in_step_with_a_job(Duration::from_millis(held)),
                None,
                "held {held} ms"
            );
        }
        // Held all the time: still a hang after the limit.
        assert_eq!(
            checks_in_step_with_a_job(Duration::from_secs(3600)),
            Some(Verdict::Hung(
                "its shared state stayed locked",
                Duration::from_secs(120)
            ))
        );
    }

    #[test]
    fn a_check_looks_again_at_the_real_lock() {
        let state = RwLock::new(());
        let mut guard = state.try_write().ok();
        let mut looks = 0;
        assert!(!free_within_a_check(
            || state.try_read().is_ok(),
            |_| looks += 1
        ));
        assert_eq!(looks, LOOK_AGAIN.len());
        // Let go between two looks: free.
        assert!(free_within_a_check(
            || state.try_read().is_ok(),
            |_| drop(guard.take())
        ));
        // A free state is not waited for.
        assert!(free_within_a_check(
            || state.try_read().is_ok(),
            |_| panic!("no need to look again")
        ));
    }

    /// A laptop that slept for an hour did not hang for an hour.
    #[test]
    fn time_the_check_itself_did_not_run_is_not_a_hang() {
        let start = Instant::now();
        let mut tracker = Tracker::new(start, HANG_LIMIT);
        assert_eq!(tracker.observe(40, true, at(start, 10)), Verdict::Alive);
        assert_eq!(tracker.observe(40, false, at(start, 3610)), Verdict::Alive);
        assert_eq!(tracker.observe(44, true, at(start, 3611)), Verdict::Alive);
    }

    #[test]
    fn a_supervisor_ends_a_child_whose_sign_of_life_stopped() {
        let start = Instant::now();
        let mut sign = SignOfLife::new(start, Duration::from_secs(150));
        // A child that never writes one (an older backend) is never judged.
        for second in (0..3600).step_by(10) {
            assert_eq!(sign.observe(None, at(start, second)), None);
        }
        let mut sign = SignOfLife::new(start, Duration::from_secs(150));
        for tick in 1..=30u64 {
            assert_eq!(
                sign.observe(Some(tick.to_string()), at(start, tick * 10)),
                None
            );
        }
        // It stays at 30 from second 300 on.
        for second in (310..450).step_by(10) {
            assert_eq!(sign.observe(Some("30".into()), at(start, second)), None);
        }
        assert_eq!(
            sign.observe(Some("30".into()), at(start, 450)),
            Some(Duration::from_secs(150))
        );
        // The machine slept: the supervisor did not look either.
        let mut sign = SignOfLife::new(start, Duration::from_secs(150));
        assert_eq!(sign.observe(Some("1".into()), at(start, 10)), None);
        assert_eq!(sign.observe(Some("1".into()), at(start, 7200)), None);
        assert_eq!(sign.observe(Some("2".into()), at(start, 7210)), None);
    }
}
