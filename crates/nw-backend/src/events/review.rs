//! Review items: a camera's events that happen together, read as one.
//!
//! Events are stored one by one, as before: NeuroWatch Detect reports each
//! kind of object as its own event, the camera's motion is another, and so
//! on. A review item is only how they are read. The activity of one camera
//! (motion, a watched area entered, a line crossed, what a plugin found:
//! [`EventKind::is_activity`]) whose events overlap, or start at most
//! [`JOIN_GAP_MS`] after the item's last one ended, is one item: it spans
//! from its first start to its last end and lists all its members' labels.
//! Other events (a camera offline, tampering, an alarm input, a bookmark)
//! are never grouped.
//!
//! The desktop Events tab and the portal's Events page group the events they
//! list this way (`ui/neurowatch/models/event_groups.py` and the portal's
//! `event-groups.ts` follow the same rule and numbers), so the stored events
//! stay as they were and remain filterable one by one. Alerts follow the
//! items as they happen with [`Tracker`] to send one alert per item
//! (`crate::alerts::review`).
//!
//! **The gap** is Cloud Backup's default post-roll: an event that starts
//! while a backup clip is still going on, its post-roll included, extends
//! that clip (`crate::cloud::backup_events`). So a review item is what one
//! event clip would hold, and its clip (padded as usual) covers all of it.
//! **An item stops taking new events** [`MAX_SPAN_MS`] after its first one
//! started, so a camera that sees something all day (a parked car keeps its
//! event open) is not one endless item.

use std::collections::{HashMap, HashSet};

use nw_core::event::{EventNotice, EventPhase, EventRecord};

/// Events of a camera that start at most this long after the item's last
/// one ended join it (Cloud Backup's default post-roll).
pub const JOIN_GAP_MS: i64 = nw_backup_protocol::ticket::DEFAULT_POST_ROLL_S as i64 * 1000;
/// An item takes no new events this long after its first one started.
pub const MAX_SPAN_MS: i64 = 5 * 60 * 1000;
/// Cameras followed at once; past it, cameras with nothing going on are
/// forgotten first.
const MAX_CAMERAS: usize = 4096;
/// Members remembered per item (an item's events going on are followed
/// while there are fewer).
const MAX_MEMBERS: usize = 1024;

/// Whether `event` may be part of a review item: a camera's activity.
pub fn grouped(event: &EventRecord) -> bool {
    event.camera_id.is_some() && event.kind.is_activity()
}

/// Whether an event starting at `start_ms` joins an item that began at
/// `first_start_ms` and whose members ended by `end_ms` (`None`: one goes on).
pub fn joins(first_start_ms: i64, end_ms: Option<i64>, start_ms: i64) -> bool {
    start_ms - first_start_ms <= MAX_SPAN_MS
        && end_ms.is_none_or(|end| start_ms <= end.saturating_add(JOIN_GAP_MS))
}

/// One camera's latest item.
#[derive(Debug)]
struct Item {
    /// Numbers items, so a later one is never taken for this one.
    number: u64,
    first_start_ms: i64,
    /// The latest end of its finished members.
    end_ms: i64,
    /// Members still going on.
    open: HashSet<i64>,
    members: HashSet<i64>,
}

impl Item {
    /// Whether `event` joins it. One reported late that was over before the
    /// item began (by more than the gap) belongs to an earlier item.
    fn takes(&self, event: &EventRecord) -> bool {
        let before = event
            .end_ms
            .is_some_and(|end| end.saturating_add(JOIN_GAP_MS) < self.first_start_ms);
        !before
            && joins(
                self.first_start_ms,
                (self.open.is_empty()).then_some(self.end_ms),
                event.start_ms,
            )
    }

    fn add(&mut self, event: &EventRecord) {
        if self.members.len() < MAX_MEMBERS {
            self.members.insert(event.id);
        }
        match event.end_ms {
            None if self.members.contains(&event.id) => {
                self.open.insert(event.id);
            }
            None => {}
            Some(end) => {
                self.open.remove(&event.id);
                self.end_ms = self.end_ms.max(end.max(event.start_ms));
            }
        }
    }
}

/// Each camera's current review item, from the hub's notices as they come.
#[derive(Debug, Default)]
pub struct Tracker {
    cameras: HashMap<String, Item>,
    numbers: u64,
}

impl Tracker {
    /// Follow one notice; the number of the item its event is part of
    /// (`None`: not a camera's activity, or not followed).
    pub fn follow(&mut self, notice: &EventNotice) -> Option<u64> {
        let event = &notice.event;
        if !grouped(event) {
            return None;
        }
        let camera = event.camera_id.as_deref()?;
        if let Some(item) = self.cameras.get_mut(camera) {
            if item.members.contains(&event.id) {
                // A member that goes on, changes or ends.
                if notice.phase == EventPhase::End || event.end_ms.is_some() {
                    item.add(event);
                }
                return Some(item.number);
            }
            if item.takes(event) {
                item.add(event);
                return Some(item.number);
            }
        }
        if notice.phase == EventPhase::End && self.cameras.contains_key(camera) {
            // The end of an event this item never had: too late to join it.
            return None;
        }
        if !self.cameras.contains_key(camera) && self.cameras.len() >= MAX_CAMERAS {
            let now = event.start_ms;
            self.cameras.retain(|_, item| {
                !item.open.is_empty() || now <= item.end_ms.saturating_add(JOIN_GAP_MS)
            });
            if self.cameras.len() >= MAX_CAMERAS {
                return None;
            }
        }
        self.numbers += 1;
        let mut item = Item {
            number: self.numbers,
            first_start_ms: event.start_ms,
            end_ms: event.start_ms,
            open: HashSet::new(),
            members: HashSet::new(),
        };
        item.add(event);
        let number = item.number;
        self.cameras.insert(camera.to_owned(), item);
        Some(number)
    }

    /// The number of `camera`'s current item, if it has one.
    pub fn item_of(&self, camera: &str) -> Option<u64> {
        self.cameras.get(camera).map(|item| item.number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_core::event::{EventKind, EventSource};

    fn activity(
        id: i64,
        camera: &str,
        kind: EventKind,
        start_ms: i64,
        end_ms: Option<i64>,
    ) -> EventRecord {
        EventRecord {
            id,
            camera_id: Some(camera.to_owned()),
            kind,
            source: EventSource::Plugin,
            start_ms,
            end_ms,
            topic: Some("nw.detect".into()),
            score: None,
            zones: Vec::new(),
            bbox: None,
            thumbnail: None,
            detail: (kind == EventKind::Object).then(|| "Person".to_owned()),
            acknowledged: false,
            kept: false,
            detection: false,
            legacy: false,
        }
    }

    fn notice(phase: EventPhase, event: EventRecord) -> EventNotice {
        EventNotice {
            seq: 1,
            phase,
            event,
        }
    }

    fn start(tracker: &mut Tracker, event: EventRecord) -> Option<u64> {
        tracker.follow(&notice(EventPhase::Start, event))
    }

    fn end(tracker: &mut Tracker, mut event: EventRecord, end_ms: i64) -> Option<u64> {
        event.end_ms = Some(end_ms);
        tracker.follow(&notice(EventPhase::End, event))
    }

    #[test]
    fn overlapping_and_close_events_of_a_camera_are_one_item() {
        let mut tracker = Tracker::default();
        let person = activity(1, "cam-1", EventKind::Object, 10_000, None);
        let item = start(&mut tracker, person.clone()).unwrap();
        // A car while the person is still there: the same item.
        let car = activity(2, "cam-1", EventKind::Object, 12_000, None);
        assert_eq!(start(&mut tracker, car.clone()), Some(item));
        assert_eq!(end(&mut tracker, person, 20_000), Some(item));
        assert_eq!(end(&mut tracker, car, 25_000), Some(item));
        // Motion that starts within the gap after the last end joins it too.
        let motion = activity(3, "cam-1", EventKind::Motion, 25_000 + JOIN_GAP_MS, None);
        assert_eq!(start(&mut tracker, motion.clone()), Some(item));
        assert_eq!(tracker.item_of("cam-1"), Some(item));
        // One that starts and ends between two looks joins by its times.
        let crossed = activity(
            4,
            "cam-1",
            EventKind::LineCrossing,
            30_000,
            Some(30_000 + 500),
        );
        assert_eq!(end(&mut tracker, crossed, 30_500), Some(item));
    }

    #[test]
    fn distant_events_and_other_cameras_are_items_of_their_own() {
        let mut tracker = Tracker::default();
        let first = start(
            &mut tracker,
            activity(1, "cam-1", EventKind::Motion, 0, Some(4_000)),
        )
        .unwrap();
        // Just past the gap: a new item.
        let later = start(
            &mut tracker,
            activity(2, "cam-1", EventKind::Motion, 4_000 + JOIN_GAP_MS + 1, None),
        )
        .unwrap();
        assert_ne!(first, later);
        // The same moment on another camera is that camera's own item.
        let other = start(
            &mut tracker,
            activity(3, "cam-2", EventKind::Object, 4_000 + JOIN_GAP_MS + 1, None),
        )
        .unwrap();
        assert_ne!(other, later);
        assert_eq!(tracker.item_of("cam-1"), Some(later));
        assert_eq!(tracker.item_of("cam-2"), Some(other));
        // An ending of an event the item never had does not join it.
        assert_eq!(
            end(
                &mut tracker,
                activity(9, "cam-1", EventKind::Motion, 1_000, None),
                2_000
            ),
            None
        );
    }

    #[test]
    fn an_item_takes_no_new_events_after_its_longest_span() {
        let mut tracker = Tracker::default();
        // A parked car keeps its event open for hours.
        let parked = start(
            &mut tracker,
            activity(1, "cam-1", EventKind::Object, 0, None),
        )
        .unwrap();
        let soon = start(
            &mut tracker,
            activity(2, "cam-1", EventKind::Motion, MAX_SPAN_MS, None),
        );
        assert_eq!(soon, Some(parked));
        let later = start(
            &mut tracker,
            activity(3, "cam-1", EventKind::Motion, MAX_SPAN_MS + 1, None),
        );
        assert!(later.is_some_and(|number| number != parked));
    }

    #[test]
    fn other_events_are_never_grouped() {
        let mut tracker = Tracker::default();
        let mut offline = activity(1, "cam-1", EventKind::CameraOffline, 0, None);
        offline.source = EventSource::System;
        assert_eq!(start(&mut tracker, offline), None);
        let mut tamper = activity(2, "cam-1", EventKind::Tamper, 0, None);
        tamper.source = EventSource::Onvif;
        assert_eq!(start(&mut tracker, tamper), None);
        let mut whole_recorder = activity(3, "cam-1", EventKind::Motion, 0, None);
        whole_recorder.camera_id = None;
        assert_eq!(start(&mut tracker, whole_recorder), None);
        assert_eq!(tracker.item_of("cam-1"), None);
    }

    #[test]
    fn the_rule_reads_the_same_for_stored_events() {
        // Overlap, the gap and the longest span: what the clients group by.
        assert!(joins(0, None, MAX_SPAN_MS));
        assert!(!joins(0, None, MAX_SPAN_MS + 1));
        assert!(joins(0, Some(5_000), 5_000 + JOIN_GAP_MS));
        assert!(!joins(0, Some(5_000), 5_001 + JOIN_GAP_MS));
        assert_eq!(JOIN_GAP_MS, 15_000);
    }
}
