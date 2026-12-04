//! What a camera's recording actually wrote, as opposed to what its
//! connection received.
//!
//! A camera read "recording" from the moment the first file of a run opened,
//! and nothing looked again (2026-12-04: a camera was not recorded for six
//! hours while shown as recording). The recorder now reports here, per
//! camera: each buffer that reaches a segment file, each file opened and
//! closed, each pass of its loop, and each failure of the recording itself
//! (as opposed to the camera's connection). The status, the health events and
//! the recording watchdog read it.
//!
//! Writers are the recorder's thread and, for [`Progress::wrote`], a
//! GStreamer streaming thread: atomics only there.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Failures of the recording in a row, without it writing in between, from
/// which it counts as failed (as a camera is offline from its third failed
/// connection).
pub const FAILED_AFTER: u32 = 3;

/// A recording that keeps writing for this long has recovered: its failures
/// are forgotten.
pub const RECOVERED_AFTER: Duration = Duration::from_secs(60);

/// Milliseconds on a clock that only moves forward, never 0.
pub fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    u64::try_from(elapsed.as_millis())
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1)
}

/// Why a recording is not working, and how often it failed in a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub reason: String,
    pub failures: u32,
}

impl Problem {
    /// Whether the recording counts as failed (not merely retrying).
    pub fn failed(&self) -> bool {
        self.failures >= FAILED_AFTER
    }
}

#[derive(Debug, Default)]
pub struct Progress {
    /// When the recorder's loop last passed ([`now_ms`]; 0: never).
    heartbeat_ms: AtomicU64,
    /// When a buffer last reached a segment file (0: never).
    last_write_ms: AtomicU64,
    written: AtomicU64,
    files_opened: AtomicU64,
    files_closed: AtomicU64,
    problem: Mutex<Option<Problem>>,
    /// Something wrong with a recording that does record (its stream's
    /// format keeps changing, its timestamps do not advance).
    warning: Mutex<Option<String>>,
}

impl Progress {
    /// The recorder's loop is running.
    pub fn beat(&self) {
        self.heartbeat_ms.store(now_ms(), Ordering::Relaxed);
    }

    /// A buffer reached a segment file. Called on a streaming thread.
    pub fn wrote(&self) {
        self.written.fetch_add(1, Ordering::Relaxed);
        self.last_write_ms.store(now_ms(), Ordering::Relaxed);
    }

    pub fn file_opened(&self) {
        self.files_opened.fetch_add(1, Ordering::Relaxed);
    }

    /// A segment file was completed: the recording works.
    pub fn file_closed(&self) {
        self.files_closed.fetch_add(1, Ordering::Relaxed);
        self.recovered();
    }

    /// Buffers written to segment files so far.
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    pub fn files_opened(&self) -> u64 {
        self.files_opened.load(Ordering::Relaxed)
    }

    pub fn files_closed(&self) -> u64 {
        self.files_closed.load(Ordering::Relaxed)
    }

    /// How long ago a buffer last reached a file; `None`: never.
    pub fn since_write(&self) -> Option<Duration> {
        age(self.last_write_ms.load(Ordering::Relaxed))
    }

    /// How long ago the recorder's loop last passed; `None`: never.
    pub fn since_beat(&self) -> Option<Duration> {
        age(self.heartbeat_ms.load(Ordering::Relaxed))
    }

    /// The recording failed for `reason`; how often in a row now.
    pub fn failed(&self, reason: &str) -> u32 {
        let mut problem = self.lock();
        let failures = problem.as_ref().map_or(0, |p| p.failures).saturating_add(1);
        *problem = Some(Problem {
            reason: reason.to_owned(),
            failures,
        });
        failures
    }

    /// The recording counts as failed for `reason` whatever came before
    /// (the watchdog, after its own steps did not help).
    pub fn give_up(&self, reason: &str) {
        let mut problem = self.lock();
        let failures = problem.as_ref().map_or(0, |p| p.failures).max(FAILED_AFTER);
        *problem = Some(Problem {
            reason: reason.to_owned(),
            failures,
        });
    }

    /// The recording writes again: earlier failures no longer count.
    pub fn recovered(&self) {
        *self.lock() = None;
    }

    pub fn problem(&self) -> Option<Problem> {
        self.lock().clone()
    }

    /// What is wrong with a recording that does record, or `None`.
    pub fn set_warning(&self, warning: Option<String>) {
        *self.warning.lock().unwrap_or_else(|p| p.into_inner()) = warning;
    }

    pub fn warning(&self) -> Option<String> {
        self.warning
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Problem>> {
        self.problem.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn age(at_ms: u64) -> Option<Duration> {
    (at_ms != 0).then(|| Duration::from_millis(now_ms().saturating_sub(at_ms)))
}

/// Whether a run's video reaches its file. Input counted at the recording's
/// tap with nothing written since is "pending"; pending for the limit is a
/// stall. A run's first write waits for its first group of pictures to end
/// (the segment writer cuts at keyframes), so the limit must be longer than
/// the longest wait for a keyframe.
#[derive(Debug)]
pub struct WriteWatch {
    limit: Duration,
    /// Input and output when output last moved.
    taken: u64,
    written: u64,
    pending_since: Option<Instant>,
    /// Since when this run writes without a stall in sight.
    writing_since: Option<Instant>,
}

impl WriteWatch {
    pub fn new(limit: Duration, written: u64) -> Self {
        Self {
            limit,
            taken: 0,
            written,
            pending_since: None,
            writing_since: None,
        }
    }

    /// Take the counters as read at `now`; `true` when the run stalled.
    pub fn stalled(&mut self, taken: u64, written: u64, now: Instant) -> bool {
        if written != self.written {
            self.written = written;
            self.taken = taken;
            self.pending_since = None;
            self.writing_since.get_or_insert(now);
            return false;
        }
        if taken == self.taken {
            // Nothing came in either: nothing to write.
            self.pending_since = None;
            return false;
        }
        let since = *self.pending_since.get_or_insert(now);
        now.duration_since(since) >= self.limit
    }

    /// Whether this run has written for [`RECOVERED_AFTER`].
    pub fn recovered(&self, now: Instant) -> bool {
        self.writing_since
            .is_some_and(|since| now.duration_since(since) >= RECOVERED_AFTER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recording_fails_from_its_third_failure_in_a_row() {
        let progress = Progress::default();
        assert_eq!(progress.problem(), None);
        assert_eq!(progress.failed("the drive is read-only"), 1);
        assert_eq!(progress.failed("the drive is read-only"), 2);
        assert!(!progress.problem().unwrap().failed(), "still retrying");
        assert_eq!(progress.failed("nothing reaches the file"), 3);
        let problem = progress.problem().unwrap();
        assert!(problem.failed());
        assert_eq!(
            problem.reason, "nothing reaches the file",
            "the last reason"
        );
        // Video arriving proves nothing; a completed file does.
        progress.file_closed();
        assert_eq!(progress.problem(), None);
        assert_eq!(progress.failed("again"), 1, "counted from the start");
    }

    #[test]
    fn the_watchdog_can_declare_a_recording_failed() {
        let progress = Progress::default();
        progress.give_up("no video reached a file for 9 minutes");
        assert!(progress.problem().unwrap().failed());
    }

    #[test]
    fn writes_and_loop_passes_are_timed() {
        let progress = Progress::default();
        assert_eq!(progress.since_write(), None, "never written");
        assert_eq!(progress.since_beat(), None);
        progress.wrote();
        progress.beat();
        assert_eq!(progress.written(), 1);
        assert!(progress.since_write().unwrap() < Duration::from_secs(1));
        assert!(progress.since_beat().unwrap() < Duration::from_secs(1));
    }

    #[test]
    fn input_that_reaches_no_file_is_a_stall() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut watch = WriteWatch::new(Duration::from_secs(90), 0);
        // The first group of pictures is held until it ends: 4 s here.
        assert!(!watch.stalled(40, 0, at(4)));
        assert!(!watch.stalled(50, 30, at(5)), "written: no stall");
        // Healthy for minutes.
        for second in 6..200 {
            assert!(!watch.stalled(second * 10, second * 10 - 20, at(second)));
        }
        assert!(watch.recovered(at(200)));
        // Units keep coming and nothing is written any more.
        assert!(!watch.stalled(2000, 1970, at(200)));
        assert!(!watch.stalled(2890, 1970, at(289)));
        assert!(
            watch.stalled(2900, 1970, at(290)),
            "90 s with nothing written"
        );
        // A write ends it.
        assert!(!watch.stalled(2910, 1980, at(291)));
    }

    #[test]
    fn no_input_is_not_a_stall() {
        let start = Instant::now();
        let mut watch = WriteWatch::new(Duration::from_secs(90), 0);
        assert!(!watch.stalled(10, 10, start));
        // The camera went quiet (its connection reports that): the writer
        // has nothing to write and is not to blame.
        assert!(!watch.stalled(10, 10, start + Duration::from_secs(600)));
        assert!(!watch.recovered(start + Duration::from_secs(30)));
    }
}
