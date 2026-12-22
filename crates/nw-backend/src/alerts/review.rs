//! One alert for a review item ([`crate::events::review`]): two people and
//! a car on one camera send one alert naming them all, not one an object.
//!
//! - **A short hold.** An alert about a camera's activity (motion, a watched
//!   area entered, a line crossed, what a plugin found) waits [`HOLD`] after
//!   the first one. What else starts on that camera meanwhile and fires a
//!   rule joins it, and each channel then gets one alert with every label
//!   ("Person, Car · Driveway"). A rule already holding an alert for the
//!   camera joins without its cooldown, so the car is not lost to the
//!   person's quiet time. Alone, an event's alert reads as it always did.
//! - **Once an item.** While the camera's item goes on (its events overlap
//!   or follow within the review gap), a rule does not alert again for a
//!   label it already alerted in that item. A new label still alerts, after
//!   its rule's cooldown as before, so nothing new is kept from anyone.
//! - **Nothing is lost.** Held alerts go out when their time comes, when the
//!   recorder stops, and at once when too many cameras hold one
//!   ([`MAX_HELD`]). Other events (problems, tampering, alarm inputs,
//!   bookmarks) are not held. Rules, hours, cooldowns and channels work as
//!   they did.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use nw_core::event::{EventKind, EventNotice, EventRecord};

use super::config::{AlertChannel, AlertRule};
use super::{label, local_time, Alert};
use crate::events::review::Tracker;

/// How long an alert about a camera's activity waits for others on that
/// camera to join it: about as long as a detector takes to name what a
/// camera's motion showed.
pub const HOLD: Duration = Duration::from_secs(3);
/// Cameras holding an alert at once; past it, alerts go out at once.
pub const MAX_HELD: usize = 256;
/// Events one held alert names.
const MAX_EVENTS: usize = 64;
/// Cameras whose alerted labels are remembered before those of finished
/// items are forgotten.
const MAX_TOLD: usize = 4096;

/// What a rule does with an event of a camera's activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// Fire if its cooldown allows (as for any event).
    Take,
    /// Join the alert it holds for this camera (its cooldown already began).
    Join,
    /// Already alerted (or holds) this label in this item.
    Skip,
}

/// The name an event goes by in an alert: a plugin's class ("Car"), else
/// its kind ("Motion").
pub fn event_label(event: &EventRecord) -> String {
    match event.detail.as_deref().map(str::trim) {
        Some(class) if event.kind == EventKind::Object && !class.is_empty() => class.to_owned(),
        _ => label(event.kind).to_owned(),
    }
}

/// One channel's held alert.
struct Batch {
    channel: AlertChannel,
    /// The first event's alert (its rule and camera name).
    alert: Alert,
    events: Vec<EventRecord>,
}

/// A camera's held alerts.
struct Held {
    item: u64,
    due: Instant,
    rules: HashSet<String>,
    batches: Vec<Batch>,
}

/// Review items as they happen, and the alerts held for them.
#[derive(Default)]
pub struct ReviewAlerts {
    tracker: Tracker,
    /// Per camera: its item, and the labels each rule (by id) alerted in it.
    told: HashMap<String, (u64, HashMap<String, BTreeSet<String>>)>,
    held: HashMap<String, Held>,
}

impl ReviewAlerts {
    /// Follow every notice of the hub (detections too: they keep an item
    /// going like any event).
    pub fn follow(&mut self, notice: &EventNotice) {
        self.tracker.follow(notice);
    }

    /// Whether `rule` may fire for `event` (one
    /// [`crate::events::review::grouped`]).
    pub fn turn(&self, event: &EventRecord, rule: &AlertRule) -> Turn {
        let Some(camera) = event.camera_id.as_deref() else {
            return Turn::Take;
        };
        let Some(item) = self.tracker.item_of(camera) else {
            return Turn::Take;
        };
        let told = self
            .told
            .get(camera)
            .filter(|(number, _)| *number == item)
            .and_then(|(_, rules)| rules.get(&rule.id));
        if told.is_some_and(|labels| labels.contains(&event_label(event))) {
            return Turn::Skip;
        }
        if self
            .held
            .get(camera)
            .is_some_and(|held| held.item == item && held.rules.contains(&rule.id))
        {
            return Turn::Join;
        }
        Turn::Take
    }

    /// Hold what `rules` (their ids) routed for `event`; what must go out at
    /// once comes back.
    pub fn hold(
        &mut self,
        event: &EventRecord,
        rules: &[String],
        routed: Vec<(AlertChannel, Alert)>,
        now: Instant,
    ) -> Vec<(AlertChannel, Alert)> {
        let Some(camera) = event.camera_id.clone() else {
            return routed;
        };
        let Some(item) = self.tracker.item_of(&camera) else {
            return routed;
        };
        if self.told.len() >= MAX_TOLD && !self.told.contains_key(&camera) {
            // Only cameras whose item goes on still matter.
            let tracker = &self.tracker;
            self.told
                .retain(|camera, (number, _)| tracker.item_of(camera) == Some(*number));
        }
        let told = self.told.entry(camera.clone()).or_default();
        if told.0 != item {
            *told = (item, HashMap::new());
        }
        for rule in rules {
            told.1
                .entry(rule.clone())
                .or_default()
                .insert(event_label(event));
        }
        if routed.is_empty() {
            return routed;
        }
        if !self.held.contains_key(&camera) && self.held.len() >= MAX_HELD {
            return routed;
        }
        let held = self.held.entry(camera).or_insert_with(|| Held {
            item,
            due: now + HOLD,
            rules: HashSet::new(),
            batches: Vec::new(),
        });
        held.rules.extend(rules.iter().cloned());
        for (channel, alert) in routed {
            match held.batches.iter_mut().find(|b| b.channel.id == channel.id) {
                Some(batch) => {
                    if batch.events.len() < MAX_EVENTS
                        && !batch.events.iter().any(|known| known.id == event.id)
                    {
                        batch.events.push(event.clone());
                    }
                }
                None => held.batches.push(Batch {
                    channel,
                    alert,
                    events: vec![event.clone()],
                }),
            }
        }
        Vec::new()
    }

    /// When the next held alert is due.
    pub fn due(&self) -> Option<Instant> {
        self.held.values().map(|held| held.due).min()
    }

    /// The held alerts due by `now`, one per channel and camera.
    pub fn take_due(&mut self, now: Instant) -> Vec<(AlertChannel, Alert)> {
        let due: Vec<String> = self
            .held
            .iter()
            .filter(|(_, held)| held.due <= now)
            .map(|(camera, _)| camera.clone())
            .collect();
        due.into_iter()
            .filter_map(|camera| self.held.remove(&camera))
            .flat_map(|held| held.batches)
            .map(|batch| (batch.channel, together(batch.alert, batch.events)))
            .collect()
    }

    /// Every held alert (the recorder stops).
    pub fn take_all(&mut self) -> Vec<(AlertChannel, Alert)> {
        self.take_due(Instant::now() + HOLD + HOLD)
    }
}

/// `["Person", "Car", "Motion"]` → `"Person, Car and Motion"`.
fn spoken(labels: &[String]) -> String {
    match labels {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// One alert for the events a channel's held alert gathered: as before for
/// one label; else naming every label, with the picture of the first object
/// (else the first event).
fn together(first: Alert, mut events: Vec<EventRecord>) -> Alert {
    events.sort_by_key(|event| (event.start_ms, event.id));
    let mut labels: Vec<String> = Vec::new();
    for event in &events {
        let name = event_label(event);
        if !labels.contains(&name) {
            labels.push(name);
        }
    }
    if labels.len() < 2 {
        return Alert {
            together: if events.len() > 1 { events } else { Vec::new() },
            ..first
        };
    }
    let cover = events
        .iter()
        .find(|event| event.kind == EventKind::Object)
        .or(events.first())
        .cloned()
        .unwrap_or_else(|| first.event.clone());
    let start_ms = events
        .first()
        .map_or(cover.start_ms, |event| event.start_ms);
    let place = first
        .camera_name
        .clone()
        .or_else(|| cover.camera_id.clone())
        .unwrap_or_else(|| "Recorder".into());
    Alert {
        title: format!("{} · {place}", labels.join(", ")),
        message: format!("{} on {place} at {}", spoken(&labels), local_time(start_ms)),
        event: cover,
        together: events,
        ..first
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::{alert_for, AlertService, AlertsConfig};
    use crate::events::review;
    use nw_core::event::{EventPhase, EventSource};
    use serde_json::json;

    fn config() -> AlertsConfig {
        serde_json::from_value(json!({
            "channels": [
                {"id": "desk", "name": "This computer", "kind": "desktop"},
                {"id": "phone", "name": "Phone", "kind": "ntfy", "topic": "t"}
            ],
            "rules": [
                {"id": "detect", "name": "People and cars", "plugins": ["nw.detect"],
                 "channels": ["desk", "phone"], "cooldown_sec": 0},
                {"id": "motion", "name": "Motion", "kinds": ["motion"],
                 "channels": ["phone"], "cooldown_sec": 60},
                {"id": "offline", "name": "Offline", "kinds": ["camera_offline"],
                 "channels": ["phone"], "cooldown_sec": 0}
            ]
        }))
        .unwrap()
    }

    fn seen(id: i64, camera: &str, class: Option<&str>, start_ms: i64) -> EventRecord {
        let plugin = class.is_some();
        EventRecord {
            id,
            camera_id: Some(camera.to_owned()),
            kind: if plugin {
                EventKind::Object
            } else {
                EventKind::Motion
            },
            source: if plugin {
                EventSource::Plugin
            } else {
                EventSource::Onvif
            },
            start_ms,
            end_ms: None,
            topic: plugin.then(|| "nw.detect".to_owned()),
            score: None,
            zones: Vec::new(),
            bbox: None,
            thumbnail: None,
            detail: class.map(str::to_owned),
            acknowledged: false,
            kept: false,
            detection: false,
            legacy: false,
        }
    }

    /// The alert loop for one event: follow, route by turn, hold.
    fn arrive(
        service: &AlertService,
        reviews: &mut ReviewAlerts,
        event: &EventRecord,
        now: Instant,
    ) -> Vec<(AlertChannel, Alert)> {
        reviews.follow(&EventNotice {
            seq: 1,
            phase: EventPhase::Start,
            event: event.clone(),
        });
        let names = HashMap::from([("cam-1".to_owned(), "Driveway".to_owned())]);
        let (routed, rules) = service.route_by(&config(), &names, event, None, now, |rule| {
            reviews.turn(event, rule)
        });
        reviews.hold(event, &rules, routed, now)
    }

    fn end(reviews: &mut ReviewAlerts, mut event: EventRecord, end_ms: i64) {
        event.end_ms = Some(end_ms);
        reviews.follow(&EventNotice {
            seq: 1,
            phase: EventPhase::End,
            event,
        });
    }

    fn channels(sent: &[(AlertChannel, Alert)]) -> Vec<&str> {
        sent.iter()
            .map(|(channel, _)| channel.id.as_str())
            .collect()
    }

    #[test]
    fn people_a_car_and_motion_together_send_one_alert_a_channel() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        // Motion, then two people and a car within the hold.
        for (event, at) in [
            (seen(1, "cam-1", None, 10_000), now),
            (seen(2, "cam-1", Some("Person"), 10_500), now),
            (
                seen(3, "cam-1", Some("Person"), 11_000),
                now + Duration::from_secs(1),
            ),
            (
                seen(4, "cam-1", Some("Car"), 12_000),
                now + Duration::from_secs(2),
            ),
        ] {
            assert!(arrive(&service, &mut reviews, &event, at).is_empty());
        }
        assert_eq!(reviews.due(), Some(now + HOLD));
        assert!(reviews.take_due(now + Duration::from_secs(2)).is_empty());
        let mut sent = reviews.take_due(now + HOLD);
        sent.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        assert_eq!(channels(&sent), ["desk", "phone"]);
        let desk = &sent[0].1;
        assert_eq!(desk.title, "Person, Car · Driveway");
        assert!(desk.message.starts_with("Person and Car on Driveway at "));
        let phone = &sent[1].1;
        assert_eq!(phone.title, "Motion, Person, Car · Driveway");
        assert!(phone
            .message
            .starts_with("Motion, Person and Car on Driveway at "));
        // The picture is the first object's; the events that fired are named
        // (the second person added no label).
        assert_eq!(phone.event.id, 2);
        assert_eq!(
            phone.together.iter().map(|e| e.id).collect::<Vec<_>>(),
            [1, 2, 4]
        );
        // A webhook gets each of them.
        let events = crate::alerts::deliver::review_events(phone).unwrap();
        assert_eq!(
            events
                .as_array()
                .unwrap()
                .iter()
                .map(|e| (e["id"].as_i64().unwrap(), e["label"].as_str().unwrap()))
                .collect::<Vec<_>>(),
            [(1, "Motion"), (2, "Person"), (4, "Car")]
        );
        assert!(reviews.due().is_none() && reviews.take_all().is_empty());
    }

    #[test]
    fn later_events_of_the_item_do_not_alert_the_same_label_again() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        let person = seen(1, "cam-1", Some("Person"), 10_000);
        arrive(&service, &mut reviews, &person, now);
        assert_eq!(reviews.take_due(now + HOLD).len(), 2);
        end(&mut reviews, person, 14_000);
        // The person comes back 10 s later: the same item, already said.
        let later = now + Duration::from_secs(14);
        let again = seen(2, "cam-1", Some("Person"), 24_000);
        assert!(arrive(&service, &mut reviews, &again, later).is_empty());
        assert!(reviews.due().is_none(), "nothing held");
        // A car in the same item is news: it alerts (its rule has no cooldown).
        let car = seen(3, "cam-1", Some("Car"), 25_000);
        arrive(&service, &mut reviews, &car, later);
        let sent = reviews.take_due(later + HOLD);
        assert_eq!(channels(&sent), ["desk", "phone"]);
        assert_eq!(sent[0].1.title, "Car detected · Driveway");
        // Well past the gap, a person is a new item and alerts again.
        end(&mut reviews, again, 30_000);
        end(&mut reviews, car, 30_000);
        let much_later = later + Duration::from_secs(60);
        let next = seen(4, "cam-1", Some("Person"), 30_001 + review::JOIN_GAP_MS);
        arrive(&service, &mut reviews, &next, much_later);
        let sent = reviews.take_due(much_later + HOLD);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].1.title, "Person detected · Driveway");
        assert!(sent[0].1.together.is_empty());
    }

    #[test]
    fn other_cameras_and_other_events_are_not_joined() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        arrive(
            &service,
            &mut reviews,
            &seen(1, "cam-1", Some("Person"), 10_000),
            now,
        );
        arrive(
            &service,
            &mut reviews,
            &seen(2, "cam-2", Some("Car"), 10_000),
            now,
        );
        let mut sent = reviews.take_due(now + HOLD);
        sent.retain(|(channel, _)| channel.id == "desk");
        let mut titles: Vec<_> = sent.iter().map(|(_, a)| a.title.as_str()).collect();
        titles.sort_unstable();
        assert_eq!(
            titles,
            ["Car detected · cam-2", "Person detected · Driveway"]
        );
        // A problem is never held: it is not a camera's activity.
        let mut offline = seen(3, "cam-1", None, 10_000);
        offline.kind = EventKind::CameraOffline;
        offline.source = EventSource::System;
        assert!(!review::grouped(&offline));
        reviews.follow(&EventNotice {
            seq: 1,
            phase: EventPhase::Start,
            event: offline.clone(),
        });
        let (routed, rules) =
            service.route_by(&config(), &HashMap::new(), &offline, None, now, |_| {
                Turn::Take
            });
        assert_eq!(rules, ["offline"]);
        assert_eq!(routed.len(), 1);
    }

    #[test]
    fn a_rule_in_its_cooldown_joins_its_own_held_alert_only() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        // The motion rule (60 s quiet) holds an alert for the first motion.
        arrive(&service, &mut reviews, &seen(1, "cam-1", None, 10_000), now);
        let motion_rule = config()
            .rules
            .into_iter()
            .find(|r| r.id == "motion")
            .unwrap();
        let second = seen(2, "cam-1", None, 11_000);
        reviews.follow(&EventNotice {
            seq: 1,
            phase: EventPhase::Start,
            event: second.clone(),
        });
        assert_eq!(reviews.turn(&second, &motion_rule), Turn::Skip);
        let crossed = EventRecord {
            kind: EventKind::LineCrossing,
            ..seen(3, "cam-1", None, 11_500)
        };
        reviews.follow(&EventNotice {
            seq: 1,
            phase: EventPhase::Start,
            event: crossed.clone(),
        });
        assert_eq!(reviews.turn(&crossed, &motion_rule), Turn::Join);
        let sent = reviews.take_due(now + HOLD);
        assert_eq!(sent.len(), 1);
        // Once sent, the cooldown governs it as before.
        let after = seen(4, "cam-1", Some("Car"), 12_000);
        reviews.follow(&EventNotice {
            seq: 1,
            phase: EventPhase::Start,
            event: after.clone(),
        });
        assert_eq!(reviews.turn(&after, &motion_rule), Turn::Take);
    }

    #[test]
    fn held_alerts_go_out_at_once_when_too_many_cameras_hold_one() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        for n in 0..MAX_HELD {
            let event = seen(n as i64 + 1, &format!("cam-{n}"), Some("Person"), 1_000);
            assert!(arrive(&service, &mut reviews, &event, now).is_empty());
        }
        let one_more = seen(9_999, "cam-x", Some("Person"), 1_000);
        assert_eq!(arrive(&service, &mut reviews, &one_more, now).len(), 2);
        assert_eq!(reviews.take_all().len(), MAX_HELD * 2);
    }

    #[test]
    fn a_single_event_reads_as_it_always_did() {
        let event = seen(1, "cam-1", Some("Forklift"), 1_000);
        let first = alert_for(&event, Some("Yard"), Some("Rule"));
        let alone = together(first.clone(), vec![event]);
        assert_eq!(
            (alone.title.as_str(), alone.message.as_str()),
            (first.title.as_str(), first.message.as_str())
        );
        assert!(alone.together.is_empty());
        assert_eq!(spoken(&["A".into(), "B".into(), "C".into()]), "A, B and C");
    }
}
