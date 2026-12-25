//! Which cameras the Smart View brings forward, and when.
//!
//! Cameras with activity are shown large while it lasts, the others stay
//! around them. The view is for watching, so it changes calmly:
//! - nothing changes within [`SETTLE`] of the last change; what happened
//!   meanwhile is taken together;
//! - a camera brought forward stays at least [`HOLD`];
//! - at most [`MAX_FORWARD`] are forward; when more are active, the one
//!   forward longest gives its place to the one that waited longest, at most
//!   every [`ROTATE`].
//!
//! Pure: the time is passed in.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Most cameras shown large at once.
pub const MAX_FORWARD: usize = 4;
/// Least time between two changes of the picture's layout.
pub const SETTLE: Duration = Duration::from_secs(4);
/// Least time a camera stays forward.
pub const HOLD: Duration = Duration::from_secs(8);
/// Least time between two swaps when more are active than fit.
pub const ROTATE: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
pub struct Director {
    /// Forward now, in the order they came, and since when.
    forward: Vec<(String, Instant)>,
    changed: Option<Instant>,
    swapped: Option<Instant>,
    /// When a camera last went back; only cameras still on the view.
    left: HashMap<String, Instant>,
}

impl Director {
    /// The cameras to show large at `now`, given those with activity and all
    /// those on the view.
    pub fn update(&mut self, active: &[String], present: &[&str], now: Instant) -> Vec<String> {
        // A camera that is gone cannot be shown, whatever the calm.
        self.forward
            .retain(|(id, _)| present.contains(&id.as_str()));
        self.left.retain(|id, _| present.contains(&id.as_str()));
        let passed = |since: Option<Instant>, least: Duration| {
            since.is_none_or(|at| now.saturating_duration_since(at) >= least)
        };
        if passed(self.changed, SETTLE) {
            self.change(active, now, passed(self.swapped, ROTATE));
        }
        self.forward.iter().map(|(id, _)| id.clone()).collect()
    }

    fn change(&mut self, active: &[String], now: Instant, may_swap: bool) {
        let before = self.forward.len();
        let left = &mut self.left;
        self.forward.retain(|(id, since)| {
            let stays = active.contains(id) || now.saturating_duration_since(*since) < HOLD;
            if !stays {
                left.insert(id.clone(), now);
            }
            stays
        });
        let mut changed = self.forward.len() != before;
        let mut waiting: Vec<&String> = active
            .iter()
            .filter(|id| !self.forward.iter().any(|(there, _)| there == *id))
            .collect();
        // Never shown first, then the one that went back longest ago.
        waiting.sort_by_key(|id| self.left.get(*id).copied());
        let mut waiting = waiting.into_iter();
        while self.forward.len() < MAX_FORWARD {
            let Some(id) = waiting.next() else { break };
            self.forward.push((id.clone(), now));
            changed = true;
        }
        if let Some(id) = waiting.next().filter(|_| may_swap) {
            let longest = self
                .forward
                .iter_mut()
                .min_by_key(|(_, since)| *since)
                .filter(|(_, since)| now.saturating_duration_since(*since) >= ROTATE);
            if let Some(place) = longest {
                let (gone, _) = std::mem::replace(place, (id.clone(), now));
                self.left.insert(gone, now);
                self.swapped = Some(now);
                changed = true;
            }
        }
        if changed {
            self.changed = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

    fn ids(list: &str) -> Vec<String> {
        list.chars().map(String::from).collect()
    }

    #[test]
    fn activity_is_brought_forward_at_once_and_stays_a_while() {
        let mut director = Director::default();
        let start = Instant::now();
        let at = |s: f32| start + Duration::from_secs_f32(s);
        assert!(director.update(&[], &ALL, at(0.0)).is_empty());
        assert_eq!(director.update(&ids("b"), &ALL, at(1.0)), ids("b"));
        // Over at once: held all the same.
        assert_eq!(director.update(&[], &ALL, at(6.0)), ids("b"));
        assert!(director.update(&[], &ALL, at(9.1)).is_empty());
        // Back right after: the view settles first.
        assert!(director.update(&ids("b"), &ALL, at(10.0)).is_empty());
        assert_eq!(director.update(&ids("b"), &ALL, at(13.2)), ids("b"));
        // A camera taken off the view goes at once.
        assert!(director.update(&ids("b"), &["a"], at(13.3)).is_empty());
        assert!(director.left.is_empty());
    }

    #[test]
    fn a_burst_everywhere_changes_the_layout_seldom_and_everyone_gets_a_turn() {
        let mut director = Director::default();
        let start = Instant::now();
        let (mut last, mut changes, mut seen) = (Vec::new(), Vec::new(), Vec::new());
        // Two minutes at 10 pictures a second, activity flickering all over.
        for tick in 0..1200u32 {
            let now = start + Duration::from_millis(u64::from(tick) * 100);
            let active: Vec<String> = ALL
                .iter()
                .enumerate()
                .filter(|(i, _)| (tick / 7 + *i as u32) % 5 != 0)
                .map(|(_, id)| (*id).to_owned())
                .collect();
            let forward = director.update(&active, &ALL, now);
            assert!(forward.len() <= MAX_FORWARD);
            if forward != last {
                changes.push(now);
                seen.extend(forward.clone());
                last = forward;
            }
        }
        assert!(
            changes.windows(2).all(|pair| pair[1] - pair[0] >= SETTLE),
            "never twice within the settling time"
        );
        assert!(ALL.iter().all(|id| seen.iter().any(|shown| shown == id)));
        assert!(director.left.len() <= ALL.len());
    }
}
