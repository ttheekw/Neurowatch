//! Alerts for a review item ([`crate::events::review`]): two people and a
//! car on one camera do not send one alert an object, and the first one is
//! never kept waiting.
//!
//! - **The first alert goes out at once.** An alert about a camera's
//!   activity (motion, a watched area entered, a line crossed, what a plugin
//!   found) is sent as soon as its event comes, as any alert is, and opens a
//!   [`FOLLOW_UP`] window for that camera.
//! - **What follows within the window is one follow-up.** What else starts
//!   on that camera in the window and fires a rule waits for the window to
//!   end, and each channel that already had the first alert then gets one
//!   alert naming every new label ("Person, Car · Driveway"). A channel the
//!   first alert did not reach gets its own first alert at once. A rule that
//!   fired in the window joins the follow-up without its cooldown, so the car
//!   is not lost to the person's quiet time. Alone, an event's alert reads as
//!   it always did, and nothing is ever sent later than the window's end.
//! - **Once an item.** While the camera's item goes on (its events overlap
//!   or follow within the review gap), a rule does not alert again for a
//!   label it already alerted in that item. A new label still alerts, after
//!   its rule's cooldown as before, so nothing new is kept from anyone.
//! - **Nothing is lost.** Follow-ups go out when their window ends, when the
//!   recorder stops, and at once when too many cameras have a window open
//!   ([`MAX_HELD`]). Other events (problems, tampering, alarm inputs,
//!   bookmarks) never wait. Rules, hours, cooldowns and channels work as they
//!   did.
//!
//! > **Why not wait before the first alert.** Waiting for the rest of the
//! > item before the first alert made every activity alert late, a single
//! > person's too, to save at most one notification. The review list does not
//! > need it: items are made when the list is read.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use nw_core::event::{EventKind, EventNotice, EventRecord};

use super::config::{AlertChannel, AlertRule};
use super::{label, local_time, Alert};
use crate::events::review::Tracker;

/// How long after a camera's first alert what else it sees is gathered into
/// one follow-up: about as long as a detector takes to name what a camera's
/// motion showed.
pub const FOLLOW_UP: Duration = Duration::from_secs(3);
/// Cameras with a follow-up window open at once; past it, alerts go out at
/// once, one an event.
pub const MAX_HELD: usize = 256;
/// Events one follow-up names.
const MAX_EVENTS: usize = 64;
/// Cameras whose alerted labels are remembered before those of finished
/// items are forgotten.
const MAX_TOLD: usize = 4096;

/// What a rule does with an event of a camera's activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// Fire if its cooldown allows (as for any event).
    Take,
    /// Join the camera's follow-up (it fired in the window, so its cooldown
    /// already began).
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

/// One channel in a camera's window.
struct Batch {
    channel: AlertChannel,
    /// Events its alerts already named.
    sent: Vec<i64>,
    /// The first held event's alert (its rule and camera name), and the
    /// events the follow-up names.
    held: Option<(Alert, Vec<EventRecord>)>,
}

/// A camera's follow-up window, opened by its first alert.
struct Window {
    item: u64,
    due: Instant,
    /// Rules (by id) that fired in it.
    rules: HashSet<String>,
    batches: Vec<Batch>,
}

/// Review items as they happen, and the follow-ups held for them.
#[derive(Default)]
pub struct ReviewAlerts {
    tracker: Tracker,
    /// Per camera: its item, and the labels each rule (by id) alerted in it.
    told: HashMap<String, (u64, HashMap<String, BTreeSet<String>>)>,
    held: HashMap<String, Window>,
}

impl ReviewAlerts {
    /// Follow every notice of the hub (detections too: they keep an item
    /// going like any event).
    pub fn follow(&mut self, notice: &EventNotice) {
        self.tracker.follow(notice);
    }

    /// Whether `rule` may fire for `event` (one
    /// [`crate::events::review::grouped`]) at `now`.
    pub fn turn(&self, event: &EventRecord, rule: &AlertRule, now: Instant) -> Turn {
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
        if self.held.get(camera).is_some_and(|window| {
            window.item == item && window.due > now && window.rules.contains(&rule.id)
        }) {
            return Turn::Join;
        }
        Turn::Take
    }

    /// Note what `rules` (their ids) routed for `event`: what goes out now
    /// comes back (first alerts, and follow-ups whose window has ended);
    /// the rest waits for the camera's follow-up.
    pub fn hold(
        &mut self,
        event: &EventRecord,
        rules: &[String],
        routed: Vec<(AlertChannel, Alert)>,
        now: Instant,
    ) -> Vec<(AlertChannel, Alert)> {
        let mut out = self.take_due(now);
        let Some(camera) = event.camera_id.clone() else {
            out.extend(routed);
            return out;
        };
        let Some(item) = self.tracker.item_of(&camera) else {
            out.extend(routed);
            return out;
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
            return out;
        }
        if self
            .held
            .get(&camera)
            .is_some_and(|window| window.item != item)
        {
            // A new item began within the window: what the old one held goes now.
            if let Some(window) = self.held.remove(&camera) {
                out.extend(follow_ups(window));
            }
        }
        if !self.held.contains_key(&camera) && self.held.len() >= MAX_HELD {
            out.extend(routed);
            return out;
        }
        let window = self.held.entry(camera).or_insert_with(|| Window {
            item,
            due: now + FOLLOW_UP,
            rules: HashSet::new(),
            batches: Vec::new(),
        });
        window.rules.extend(rules.iter().cloned());
        for (channel, alert) in routed {
            match window
                .batches
                .iter_mut()
                .find(|b| b.channel.id == channel.id)
            {
                Some(batch) => {
                    if batch.sent.contains(&event.id) {
                        continue;
                    }
                    let (_, events) = batch.held.get_or_insert_with(|| (alert, Vec::new()));
                    if events.len() < MAX_EVENTS && !events.iter().any(|known| known.id == event.id)
                    {
                        events.push(event.clone());
                    }
                }
                None => {
                    // The channel's first alert in the window: at once.
                    window.batches.push(Batch {
                        channel: channel.clone(),
                        sent: vec![event.id],
                        held: None,
                    });
                    out.push((channel, alert));
                }
            }
        }
        out
    }

    /// When the next window ends.
    pub fn due(&self) -> Option<Instant> {
        self.held.values().map(|window| window.due).min()
    }

    /// The follow-ups of the windows ended by `now`, one per channel and
    /// camera that held something.
    pub fn take_due(&mut self, now: Instant) -> Vec<(AlertChannel, Alert)> {
        let due: Vec<String> = self
            .held
            .iter()
            .filter(|(_, window)| window.due <= now)
            .map(|(camera, _)| camera.clone())
            .collect();
        due.into_iter()
            .filter_map(|camera| self.held.remove(&camera))
            .flat_map(follow_ups)
            .collect()
    }

    /// Every held follow-up (the recorder stops).
    pub fn take_all(&mut self) -> Vec<(AlertChannel, Alert)> {
        self.take_due(Instant::now() + FOLLOW_UP + FOLLOW_UP)
    }
}

/// A window's follow-ups: one per channel that held something.
fn follow_ups(window: Window) -> impl Iterator<Item = (AlertChannel, Alert)> {
    window.batches.into_iter().filter_map(|batch| {
        let (alert, events) = batch.held?;
        Some((batch.channel, together(alert, events)))
    })
}

/// `["Person", "Car", "Motion"]` → `"Person, Car and Motion"`.
fn spoken(labels: &[String]) -> String {
    match labels {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// One alert for the events a channel's follow-up gathered: as before for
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
                {"id": "motion", "name": "Motion", "kinds": ["motion", "line_crossing", "intrusion"],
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

    /// The alert loop for one event: follow, route by turn, hold; what goes
    /// out now.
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
            reviews.turn(event, rule, now)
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

    fn titles(sent: &[(AlertChannel, Alert)]) -> Vec<(&str, &str)> {
        let mut titles: Vec<_> = sent
            .iter()
            .map(|(channel, alert)| (channel.id.as_str(), alert.title.as_str()))
            .collect();
        titles.sort_unstable();
        titles
    }

    #[test]
    fn the_first_alert_goes_at_once_and_the_rest_follow_as_one() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        // Motion: the phone (the motion rule's channel) hears at once.
        let sent = arrive(&service, &mut reviews, &seen(1, "cam-1", None, 10_000), now);
        assert_eq!(titles(&sent), [("phone", "Motion · Driveway")]);
        assert_eq!(reviews.due(), Some(now + FOLLOW_UP));
        // A person half a second later: at once where nothing was said yet
        // (the desktop); the phone, just told, waits for the follow-up.
        let half = now + Duration::from_millis(500);
        let sent = arrive(
            &service,
            &mut reviews,
            &seen(2, "cam-1", Some("Person"), 10_500),
            half,
        );
        assert_eq!(titles(&sent), [("desk", "Person detected · Driveway")]);
        // A second person adds nothing; a car joins the follow-up.
        for (event, at) in [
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
        assert!(reviews.take_due(now + Duration::from_secs(2)).is_empty());
        // The window's end: one follow-up a channel, never later than that.
        let mut sent = reviews.take_due(now + FOLLOW_UP);
        sent.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        assert_eq!(
            titles(&sent),
            [
                ("desk", "Car detected · Driveway"),
                ("phone", "Person, Car · Driveway")
            ]
        );
        let phone = &sent[1].1;
        assert!(phone.message.starts_with("Person and Car on Driveway at "));
        // The picture is the first object's; the events it names are listed
        // (the second person added no label).
        assert_eq!(phone.event.id, 2);
        assert_eq!(
            phone.together.iter().map(|e| e.id).collect::<Vec<_>>(),
            [2, 4]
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
            [(2, "Person"), (4, "Car")]
        );
        assert!(sent[0].1.together.is_empty(), "one event: as it always was");
        assert!(reviews.due().is_none() && reviews.take_all().is_empty());
    }

    #[test]
    fn a_lone_event_alerts_at_once_and_holds_nothing_back() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        let person = seen(1, "cam-1", Some("Person"), 10_000);
        let sent = arrive(&service, &mut reviews, &person, now);
        assert_eq!(
            titles(&sent),
            [
                ("desk", "Person detected · Driveway"),
                ("phone", "Person detected · Driveway")
            ]
        );
        assert!(sent.iter().all(|(_, alert)| alert.together.is_empty()));
        assert!(reviews.take_due(now + FOLLOW_UP).is_empty(), "no follow-up");
    }

    #[test]
    fn later_events_of_the_item_do_not_alert_the_same_label_again() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        let person = seen(1, "cam-1", Some("Person"), 10_000);
        assert_eq!(arrive(&service, &mut reviews, &person, now).len(), 2);
        assert!(reviews.take_due(now + FOLLOW_UP).is_empty());
        end(&mut reviews, person, 14_000);
        // The person comes back 10 s later: the same item, already said.
        let later = now + Duration::from_secs(14);
        let again = seen(2, "cam-1", Some("Person"), 24_000);
        assert!(arrive(&service, &mut reviews, &again, later).is_empty());
        assert!(reviews.due().is_none(), "nothing held");
        // A car in the same item is news: it alerts at once (its rule has no
        // cooldown, and the window is over).
        let car = seen(3, "cam-1", Some("Car"), 25_000);
        let sent = arrive(&service, &mut reviews, &car, later);
        assert_eq!(channels(&sent).len(), 2);
        assert_eq!(sent[0].1.title, "Car detected · Driveway");
        // Well past the gap, a person is a new item and alerts again.
        end(&mut reviews, again, 30_000);
        end(&mut reviews, car, 30_000);
        let much_later = later + Duration::from_secs(60);
        let next = seen(4, "cam-1", Some("Person"), 30_001 + review::JOIN_GAP_MS);
        let sent = arrive(&service, &mut reviews, &next, much_later);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].1.title, "Person detected · Driveway");
        assert!(sent[0].1.together.is_empty());
    }

    #[test]
    fn other_cameras_and_other_events_are_not_joined() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        let mut sent = arrive(
            &service,
            &mut reviews,
            &seen(1, "cam-1", Some("Person"), 10_000),
            now,
        );
        sent.extend(arrive(
            &service,
            &mut reviews,
            &seen(2, "cam-2", Some("Car"), 10_000),
            now,
        ));
        sent.retain(|(channel, _)| channel.id == "desk");
        assert_eq!(
            titles(&sent),
            [
                ("desk", "Car detected · cam-2"),
                ("desk", "Person detected · Driveway")
            ]
        );
        assert!(reviews.take_due(now + FOLLOW_UP).is_empty());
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
    fn a_rule_in_its_cooldown_joins_its_own_follow_up_only() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        // The motion rule (60 s quiet) alerts the first motion at once.
        let sent = arrive(&service, &mut reviews, &seen(1, "cam-1", None, 10_000), now);
        assert_eq!(channels(&sent), ["phone"]);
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
        assert_eq!(reviews.turn(&second, &motion_rule, now), Turn::Skip);
        let crossed = EventRecord {
            kind: EventKind::LineCrossing,
            ..seen(3, "cam-1", None, 11_500)
        };
        reviews.follow(&EventNotice {
            seq: 1,
            phase: EventPhase::Start,
            event: crossed.clone(),
        });
        let soon = now + Duration::from_secs(1);
        assert_eq!(reviews.turn(&crossed, &motion_rule, soon), Turn::Join);
        assert!(arrive(&service, &mut reviews, &crossed, soon).is_empty());
        // The label it joined with is said: not again in this item.
        assert_eq!(reviews.turn(&crossed, &motion_rule, soon), Turn::Skip);
        // Past the window, the cooldown governs a new label as before.
        let after = EventRecord {
            kind: EventKind::Intrusion,
            ..seen(4, "cam-1", None, 13_500)
        };
        reviews.follow(&EventNotice {
            seq: 1,
            phase: EventPhase::Start,
            event: after.clone(),
        });
        assert_eq!(
            reviews.turn(&after, &motion_rule, now + FOLLOW_UP),
            Turn::Take
        );
        // The next event after the window brings the follow-up with it,
        // should the timer not have sent it yet; the rule itself stays quiet.
        let sent = arrive(&service, &mut reviews, &after, now + FOLLOW_UP);
        assert_eq!(titles(&sent), [("phone", "Line crossed · Driveway")]);
        assert!(reviews.take_all().is_empty());
    }

    #[test]
    fn follow_ups_go_out_at_once_when_too_many_cameras_hold_one() {
        let service = AlertService::default();
        let mut reviews = ReviewAlerts::default();
        let now = Instant::now();
        for n in 0..MAX_HELD {
            let event = seen(n as i64 + 1, &format!("cam-{n}"), Some("Person"), 1_000);
            assert_eq!(arrive(&service, &mut reviews, &event, now).len(), 2);
        }
        // Every camera has a window open: one more alerts as an event alone.
        let one_more = seen(9_999, "cam-x", Some("Person"), 1_000);
        assert_eq!(arrive(&service, &mut reviews, &one_more, now).len(), 2);
        let car = seen(10_000, "cam-x", Some("Car"), 1_200);
        assert_eq!(arrive(&service, &mut reviews, &car, now).len(), 2);
        // A camera with its window open still gathers its follow-up.
        let car = seen(10_001, "cam-0", Some("Car"), 1_200);
        assert!(arrive(&service, &mut reviews, &car, now).is_empty());
        assert_eq!(reviews.take_all().len(), 2);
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
