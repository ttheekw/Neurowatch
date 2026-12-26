//! When each camera is checked: every interval, spread out so cameras are
//! not checked in a burst, the most overdue streaming camera first; again a
//! few minutes after it reconnects; later and later while checks fail. Pure:
//! times are milliseconds on the worker's own clock.

use std::collections::BTreeMap;

use nw_core::camera::CameraId;

/// A camera that starts streaming again is checked this soon…
pub const RECONNECT_DELAY_MS: i64 = 3 * 60 * 1000;
/// …when its last check is older than this.
pub const RECONNECT_GAP_MS: i64 = 10 * 60 * 1000;
/// Failing checks are tried again at most this far apart.
pub const MAX_BACKOFF_MS: i64 = 4 * 60 * 60 * 1000;

/// Checks start at least this far apart, however many cameras there are.
pub const LEAST_PERIOD_MS: i64 = 1_000;

#[derive(Debug, Clone, Default, PartialEq)]
struct Entry {
    due_ms: i64,
    last_check_ms: Option<i64>,
    failures: u32,
    streaming: bool,
    streaming_since_ms: Option<i64>,
    /// Due to be looked at again soon: before the cameras' ordinary checks,
    /// or many cameras would hold up a finding for an interval.
    again: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Scheduler {
    interval_ms: i64,
    entries: BTreeMap<CameraId, Entry>,
}

impl Scheduler {
    pub fn new(interval_ms: i64) -> Self {
        Self {
            interval_ms: interval_ms.max(1),
            entries: BTreeMap::new(),
        }
    }

    pub fn interval_ms(&self) -> i64 {
        self.interval_ms
    }

    /// A new interval: no camera waits longer than it from `now`.
    pub fn set_interval(&mut self, interval_ms: i64, now: i64) {
        let interval_ms = interval_ms.max(1);
        if interval_ms == self.interval_ms {
            return;
        }
        self.interval_ms = interval_ms;
        for entry in self.entries.values_mut() {
            if entry.failures == 0 {
                entry.due_ms = entry.due_ms.min(now.saturating_add(interval_ms));
            }
        }
    }

    /// The cameras as they are now, with whether each streams. New ones are
    /// spread over one interval; removed ones forgotten; one that starts
    /// streaming again after a while is checked soon.
    pub fn sync(&mut self, now: i64, cameras: &[(CameraId, bool)]) {
        self.entries
            .retain(|id, _| cameras.iter().any(|(camera, _)| camera == id));
        let new: Vec<&(CameraId, bool)> = cameras
            .iter()
            .filter(|(id, _)| !self.entries.contains_key(id))
            .collect();
        let count = i64::try_from(new.len()).unwrap_or(i64::MAX).max(1);
        for (i, (id, streaming)) in new.into_iter().enumerate() {
            let i = i64::try_from(i).unwrap_or(0);
            let offset = self.interval_ms.saturating_mul(i) / count;
            self.entries.insert(
                id.clone(),
                Entry {
                    due_ms: now.saturating_add(offset),
                    streaming: *streaming,
                    streaming_since_ms: streaming.then_some(now),
                    ..Entry::default()
                },
            );
        }
        for (id, streaming) in cameras {
            let Some(entry) = self.entries.get_mut(id) else {
                continue;
            };
            if *streaming && !entry.streaming {
                entry.streaming_since_ms = Some(now);
                let stale = entry
                    .last_check_ms
                    .is_none_or(|last| now.saturating_sub(last) > RECONNECT_GAP_MS);
                if stale {
                    entry.due_ms = entry.due_ms.min(now.saturating_add(RECONNECT_DELAY_MS));
                }
            }
            if !*streaming {
                entry.streaming_since_ms = None;
            }
            entry.streaming = *streaming;
        }
    }

    /// The camera to check now: one to look at again first, else the most
    /// overdue; streaming, and one `eligible` lets through.
    pub fn next_due(&self, now: i64, eligible: impl Fn(&str) -> bool) -> Option<CameraId> {
        self.entries
            .iter()
            .filter(|(id, entry)| entry.streaming && entry.due_ms <= now && eligible(id))
            .min_by_key(|(_, entry)| (!entry.again, entry.due_ms))
            .map(|(id, _)| id.clone())
    }

    /// A check of `id` finished: the next one an interval later.
    pub fn checked(&mut self, id: &str, now: i64) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.last_check_ms = Some(now);
            entry.failures = 0;
            entry.again = false;
            entry.due_ms = now.saturating_add(self.interval_ms);
        }
    }

    /// A check of `id` got no picture: tried again later each time.
    pub fn failed(&mut self, id: &str, now: i64) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.failures = entry.failures.saturating_add(1);
            entry.again = false;
            let factor = 1i64 << entry.failures.min(16);
            let wait = self.interval_ms.saturating_mul(factor).min(MAX_BACKOFF_MS);
            entry.due_ms = now.saturating_add(wait);
        }
    }

    /// Check `id` again no later than `at`.
    pub fn recheck(&mut self, id: &str, at: i64) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.due_ms = entry.due_ms.min(at);
            entry.again = true;
        }
    }

    pub fn forget(&mut self, id: &str) {
        self.entries.remove(id);
    }

    /// How often a check must start for every streaming camera to have its own
    /// each interval, with half as many to spare; `most` at most.
    pub fn period_ms(&self, most: i64) -> i64 {
        let streaming = self.entries.values().filter(|e| e.streaming).count();
        let streaming = i64::try_from(streaming).unwrap_or(i64::MAX).max(1);
        (self.interval_ms.saturating_mul(2) / streaming.saturating_mul(3))
            .max(LEAST_PERIOD_MS)
            .min(most)
    }

    /// How long `id` has streamed without a break, as far as seen.
    pub fn streaming_for(&self, id: &str, now: i64) -> Option<i64> {
        self.entries
            .get(id)
            .and_then(|entry| entry.streaming_since_ms)
            .map(|since| now.saturating_sub(since))
    }

    pub fn streaming(&self, id: &str) -> bool {
        self.entries.get(id).is_some_and(|entry| entry.streaming)
    }

    pub fn due_ms(&self, id: &str) -> Option<i64> {
        self.entries.get(id).map(|entry| entry.due_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60 * 1000;

    fn cams(list: &[(&str, bool)]) -> Vec<(CameraId, bool)> {
        list.iter().map(|(id, s)| ((*id).to_owned(), *s)).collect()
    }

    #[test]
    fn first_checks_are_spread_over_one_interval() {
        let mut s = Scheduler::new(20 * MIN);
        s.sync(
            1000,
            &cams(&[("a", true), ("b", true), ("c", true), ("d", true)]),
        );
        let dues: Vec<i64> = ["a", "b", "c", "d"]
            .iter()
            .map(|id| s.due_ms(id).unwrap())
            .collect();
        assert_eq!(
            dues,
            vec![1000, 1000 + 5 * MIN, 1000 + 10 * MIN, 1000 + 15 * MIN]
        );
    }

    #[test]
    fn the_most_overdue_streaming_eligible_camera_goes_first() {
        let mut s = Scheduler::new(20 * MIN);
        s.sync(0, &cams(&[("a", true), ("b", true), ("c", false)]));
        assert_eq!(s.next_due(0, |_| true).as_deref(), Some("a"));
        s.checked("a", 0);
        assert_eq!(s.next_due(0, |_| true), None);
        assert_eq!(s.next_due(10 * MIN, |_| true).as_deref(), Some("b"));
        assert_eq!(s.next_due(10 * MIN, |id| id != "b"), None);
        // Not streaming: never due.
        assert!(!s.streaming("c"));
        assert_eq!(s.next_due(100 * MIN, |id| id == "c"), None);
        // Round robin: after b, a again.
        s.checked("b", 10 * MIN);
        assert_eq!(s.next_due(25 * MIN, |_| true).as_deref(), Some("a"));
    }

    #[test]
    fn every_camera_has_its_turn_and_a_suspect_one_goes_first() {
        let tick = 30_000;
        let many: Vec<(CameraId, bool)> = (0..256).map(|n| (format!("c{n:03}"), true)).collect();
        let mut s = Scheduler::new(20 * MIN);
        s.sync(0, &many[..1]);
        assert_eq!(s.period_ms(tick), tick);
        s.sync(0, &many);
        let period = s.period_ms(tick);
        assert!(
            period * 256 <= 20 * MIN && period >= LEAST_PERIOD_MS,
            "{period}"
        );
        // All overdue: the one seen covered is looked at again first.
        s.checked("c200", 30 * MIN);
        s.recheck("c200", 32 * MIN);
        assert_eq!(s.next_due(33 * MIN, |_| true).as_deref(), Some("c200"));
        s.checked("c200", 33 * MIN);
        assert_eq!(s.next_due(33 * MIN, |_| true).as_deref(), Some("c000"));
    }

    #[test]
    fn a_reconnect_is_checked_three_minutes_later() {
        let mut s = Scheduler::new(20 * MIN);
        s.sync(0, &cams(&[("a", true)]));
        s.checked("a", 0);
        s.sync(5 * MIN, &cams(&[("a", false)]));
        assert_eq!(s.streaming_for("a", 5 * MIN), None);
        s.sync(8 * MIN, &cams(&[("a", true)]));
        // Checked 8 minutes ago: not again yet.
        assert_eq!(s.due_ms("a"), Some(20 * MIN));
        s.sync(12 * MIN, &cams(&[("a", false)]));
        s.checked("a", 0);
        s.sync(15 * MIN, &cams(&[("a", true)]));
        assert_eq!(s.due_ms("a"), Some(18 * MIN));
        assert_eq!(s.streaming_for("a", 16 * MIN), Some(MIN));
    }

    #[test]
    fn failures_back_off_to_four_hours() {
        let mut s = Scheduler::new(20 * MIN);
        s.sync(0, &cams(&[("a", true)]));
        s.failed("a", 0);
        assert_eq!(s.due_ms("a"), Some(40 * MIN));
        s.failed("a", 0);
        assert_eq!(s.due_ms("a"), Some(80 * MIN));
        for _ in 0..10 {
            s.failed("a", 0);
        }
        assert_eq!(s.due_ms("a"), Some(MAX_BACKOFF_MS));
        s.checked("a", 0);
        assert_eq!(s.due_ms("a"), Some(20 * MIN));
    }

    #[test]
    fn a_recheck_comes_early_and_removed_cameras_are_forgotten() {
        let mut s = Scheduler::new(20 * MIN);
        s.sync(0, &cams(&[("a", true), ("b", true)]));
        s.checked("a", 0);
        s.recheck("a", 2 * MIN);
        assert_eq!(s.due_ms("a"), Some(2 * MIN));
        s.recheck("a", 30 * MIN);
        assert_eq!(s.due_ms("a"), Some(2 * MIN), "never later");
        s.sync(MIN, &cams(&[("b", true)]));
        assert_eq!(s.due_ms("a"), None);
        s.forget("b");
        assert_eq!(s.due_ms("b"), None);
        // A shorter interval brings checks forward.
        let mut s = Scheduler::new(60 * MIN);
        s.sync(0, &cams(&[("a", true)]));
        s.checked("a", 0);
        s.set_interval(10 * MIN, MIN);
        assert_eq!(s.due_ms("a"), Some(11 * MIN));
        assert_eq!(s.interval_ms(), 10 * MIN);
    }
}
