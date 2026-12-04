//! What NeuroWatch publishes over MQTT, without any I/O: topic names, Home
//! Assistant discovery documents and the on/off state of each sensor as
//! events start and end.
//!
//! Topics (`<prefix>` is `mqtt.topic_prefix`, `<camera>` the camera's id):
//! - `<prefix>/status`: `online` / `offline` (retained; the broker sends
//!   `offline` itself if the recorder disappears).
//! - `<prefix>/<camera>/<sensor>`: `ON` / `OFF` (retained), sensors
//!   `motion` (any motion), `online`, and one `plugin_<id>` per event-raising
//!   plugin (ON while one of its alerts is open; `<sensor>/attributes` holds
//!   `{"label": …}`, what it found).
//! - `<prefix>/<camera>/picture`: the latest event's JPEG (retained).
//! - `<prefix>/problem`: `ON` while the recorder has a problem (retained).
//! - `<prefix>/events`: each event as JSON when it starts and when it ends.

use std::collections::{BTreeMap, BTreeSet};

use nw_core::event::{EventKind, EventPhase, EventRecord, EventSource};
use nw_core::json::ValueExt;
use serde_json::{json, Value};

pub const ON: &str = "ON";
pub const OFF: &str = "OFF";
pub const ONLINE: &str = "online";
pub const OFFLINE: &str = "offline";

/// A camera's binary sensor.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Sensor {
    /// The camera sees movement: the camera's own motion, intrusion and line
    /// crossing events and the Motion plugin's, any of them.
    Motion,
    /// The camera is streaming (ON) or offline (OFF).
    Online,
    /// An event-raising plugin (its manifest id) has an alert open on the
    /// camera. Its attribute `label` names what it found ("Forklift").
    Plugin(String),
}

/// The sensors an older recorder announced for what plugins found: removed
/// through discovery (an empty retained configuration) at every connection.
pub const LEGACY_SENSORS: [&str; 4] = ["person", "vehicle", "animal", "object"];

impl Sensor {
    /// The sensors announced for every camera.
    pub const FIXED: [Sensor; 2] = [Sensor::Motion, Sensor::Online];

    pub fn id(&self) -> String {
        match self {
            Sensor::Motion => "motion".into(),
            Sensor::Online => "online".into(),
            Sensor::Plugin(id) => format!("plugin_{}", slug(id)),
        }
    }

    /// Home Assistant's device class, and an icon where it has none.
    fn class(&self) -> (Option<&'static str>, Option<&'static str>) {
        match self {
            Sensor::Motion => (Some("motion"), None),
            Sensor::Plugin(_) => (None, Some("mdi:shape-outline")),
            Sensor::Online => (Some("connectivity"), None),
        }
    }

    /// Announced for every camera; the others once the camera has the plugin
    /// or has reported it.
    pub fn always(&self) -> bool {
        matches!(self, Sensor::Motion | Sensor::Online)
    }

    /// The sensors an event turns on (`Online` is turned off by an offline
    /// camera): the movement sensor for any motion, and the plugin's own for
    /// what a plugin raised.
    pub fn of(event: &EventRecord) -> Vec<Sensor> {
        let mut sensors = Vec::new();
        match event.kind {
            EventKind::Motion | EventKind::Intrusion | EventKind::LineCrossing => {
                sensors.push(Sensor::Motion)
            }
            EventKind::CameraOffline => sensors.push(Sensor::Online),
            _ => {}
        }
        if event.source == EventSource::Plugin {
            if let Some(id) = event
                .topic
                .as_deref()
                .filter(|id| crate::events::store::valid_plugin_id(id))
            {
                sensors.push(Sensor::Plugin(id.to_owned()));
            }
        }
        sensors
    }
}

/// What a plugin sensor's `label` attribute says for an event: the plugin's
/// own label, the Motion plugin's "Motion".
fn plugin_label(event: &EventRecord) -> Option<String> {
    let label = event
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    match label {
        Some(label) => Some(label.chars().filter(|c| !c.is_control()).take(64).collect()),
        None => (event.kind == EventKind::Motion).then(|| "Motion".to_owned()),
    }
}

/// Kinds that make the recorder's `problem` sensor ON.
pub fn is_problem(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::RecordingFailed
            | EventKind::DiskLow
            | EventKind::StorageMissing
            | EventKind::PluginOffline
            | EventKind::BackupFailed
            | EventKind::BackupStreamChanged
            | EventKind::PluginLagging
            | EventKind::RecordingWarning
            | EventKind::ArchiveFailed
            | EventKind::IndexFailed
    )
}

/// Letters, digits, `_` and `-` only: safe in a topic level and an id.
pub fn slug(text: &str) -> String {
    let slug: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if slug.is_empty() {
        "_".into()
    } else {
        slug
    }
}

/// Topic names and discovery documents for one broker configuration.
#[derive(Debug, Clone)]
pub struct Topics {
    prefix: String,
    discovery_prefix: String,
    /// The recorder's id in Home Assistant (stable for a prefix).
    node: String,
}

impl Topics {
    pub fn new(prefix: &str, discovery_prefix: &str) -> Self {
        Self {
            prefix: prefix.to_owned(),
            discovery_prefix: discovery_prefix.to_owned(),
            node: format!("neurowatch_{}", slug(prefix)),
        }
    }

    pub fn availability(&self) -> String {
        format!("{}/status", self.prefix)
    }
    pub fn events(&self) -> String {
        format!("{}/events", self.prefix)
    }
    pub fn problem(&self) -> String {
        format!("{}/problem", self.prefix)
    }
    pub fn state(&self, camera: &str, sensor: &Sensor) -> String {
        format!("{}/{}/{}", self.prefix, slug(camera), sensor.id())
    }
    /// A plugin sensor's attributes (retained JSON).
    pub fn attributes(&self, camera: &str, sensor: &Sensor) -> String {
        format!("{}/attributes", self.state(camera, sensor))
    }
    /// A sensor by its id, for removing what an older recorder announced.
    fn state_by_id(&self, camera: &str, id: &str) -> String {
        format!("{}/{}/{}", self.prefix, slug(camera), id)
    }
    pub fn picture(&self, camera: &str) -> String {
        format!("{}/{}/picture", self.prefix, slug(camera))
    }

    fn camera_device(&self, camera: &str, name: &str) -> Value {
        json!({
            "identifiers": [format!("{}_{}", self.node, slug(camera))],
            "name": name,
            "manufacturer": "NeuroWatch",
            "model": "Camera",
            "via_device": self.node,
        })
    }

    fn availability_fields(&self) -> Value {
        json!({
            "availability_topic": self.availability(),
            "payload_available": ONLINE,
            "payload_not_available": OFFLINE,
        })
    }

    fn config_topic(&self, component: &str, unique_id: &str) -> String {
        format!("{}/{component}/{unique_id}/config", self.discovery_prefix)
    }

    /// A camera sensor's discovery topic and document.
    ///
    /// `plugin_name` is a plugin sensor's entity name (the plugin's name).
    pub fn sensor_config(
        &self,
        camera: &str,
        name: &str,
        sensor: &Sensor,
        plugin_name: Option<&str>,
    ) -> (String, Value) {
        let unique_id = format!("{}_{}_{}", self.node, slug(camera), sensor.id());
        let (class, icon) = sensor.class();
        let entity = match sensor {
            Sensor::Motion => "Motion".to_owned(),
            Sensor::Online => "Online".to_owned(),
            Sensor::Plugin(id) => plugin_name.unwrap_or(id).to_owned(),
        };
        let mut document = json!({
            "name": entity,
            "unique_id": unique_id,
            "state_topic": self.state(camera, sensor),
            "payload_on": ON,
            "payload_off": OFF,
            "device": self.camera_device(camera, name),
        });
        merge(&mut document, self.availability_fields());
        if let Some(class) = class {
            document.set("device_class", json!(class));
        }
        if let Some(icon) = icon {
            document.set("icon", json!(icon));
        }
        if *sensor == Sensor::Online {
            document.set("entity_category", json!("diagnostic"));
        }
        if matches!(sensor, Sensor::Plugin(_)) {
            document.set(
                "json_attributes_topic",
                json!(self.attributes(camera, sensor)),
            );
        }
        (self.config_topic("binary_sensor", &unique_id), document)
    }

    /// A camera's latest event picture, as a Home Assistant image entity.
    pub fn picture_config(&self, camera: &str, name: &str) -> (String, Value) {
        let unique_id = format!("{}_{}_picture", self.node, slug(camera));
        let mut document = json!({
            "name": "Last event",
            "unique_id": unique_id,
            "image_topic": self.picture(camera),
            "content_type": "image/jpeg",
            "device": self.camera_device(camera, name),
        });
        merge(&mut document, self.availability_fields());
        (self.config_topic("image", &unique_id), document)
    }

    /// The recorder itself: a `problem` sensor (recording failed, drive
    /// almost full or missing, a plugin or Cloud Backup failing).
    pub fn recorder_config(&self, site: &str, version: &str) -> (String, Value) {
        let unique_id = format!("{}_problem", self.node);
        let mut document = json!({
            "name": "Problem",
            "unique_id": unique_id,
            "state_topic": self.problem(),
            "payload_on": ON,
            "payload_off": OFF,
            "device_class": "problem",
            "device": {
                "identifiers": [self.node],
                "name": if site.trim().is_empty() { "NeuroWatch" } else { site },
                "manufacturer": "NeuroWatch",
                "model": "Recorder",
                "sw_version": version,
            },
        });
        merge(&mut document, self.availability_fields());
        (self.config_topic("binary_sensor", &unique_id), document)
    }

    /// The discovery topics of one sensor, to remove it from Home Assistant.
    pub fn sensor_config_topic(&self, camera: &str, sensor: &Sensor) -> String {
        self.config_topic(
            "binary_sensor",
            &format!("{}_{}_{}", self.node, slug(camera), sensor.id()),
        )
    }

    /// The discovery topics of the sensors an older recorder announced for
    /// what plugins found ([`LEGACY_SENSORS`]) and their state topics: sent
    /// empty (retained) to take them out of Home Assistant.
    pub fn legacy_topics(&self, camera: &str) -> Vec<String> {
        LEGACY_SENSORS
            .iter()
            .flat_map(|id| {
                [
                    self.config_topic(
                        "binary_sensor",
                        &format!("{}_{}_{id}", self.node, slug(camera)),
                    ),
                    self.state_by_id(camera, id),
                ]
            })
            .collect()
    }

    /// The discovery topics of a camera's fixed sensors and picture, to
    /// remove it from Home Assistant (plugin sensors: [`Self::sensor_config_topic`]),
    /// with the legacy ones.
    pub fn camera_config_topics(&self, camera: &str) -> Vec<String> {
        let mut topics: Vec<String> = Sensor::FIXED
            .iter()
            .map(|sensor| self.sensor_config_topic(camera, sensor))
            .collect();
        topics.extend(LEGACY_SENSORS.iter().map(|id| {
            self.config_topic(
                "binary_sensor",
                &format!("{}_{}_{id}", self.node, slug(camera)),
            )
        }));
        topics.push(self.config_topic("image", &format!("{}_{}_picture", self.node, slug(camera))));
        topics
    }
}

fn merge(into: &mut Value, from: Value) {
    if let (Some(into), Value::Object(from)) = (into.as_object_mut(), from) {
        into.extend(from);
    }
}

/// An event as `<prefix>/events` carries it.
pub fn event_message(event: &EventRecord, phase: EventPhase, camera_name: Option<&str>) -> Value {
    json!({
        "phase": match phase { EventPhase::Start => "start", EventPhase::Update => "update", EventPhase::End => "end" },
        "id": event.id,
        "kind": event.kind.as_str(),
        "camera_id": event.camera_id,
        "camera_name": camera_name,
        "source": event.source.as_str(),
        "topic": event.topic,
        // The plugin that raised it (its id), for events a plugin raised.
        "plugin": (event.source == EventSource::Plugin).then(|| event.topic.clone()).flatten(),
        "start_ms": event.start_ms,
        "end_ms": event.end_ms,
        "score": event.score,
        "zones": event.zones,
        "detail": event.detail,
        // True: a plugin marked it a detection, which never fires alert rules.
        "detection": event.detection,
    })
}

/// Which events hold each sensor on, so overlapping events (the camera's own
/// motion and a plugin's) keep it on until the last one ends. A plugin
/// sensor is held only by that plugin's alerts, never its detections.
#[derive(Debug, Default)]
pub struct Sensors {
    /// Open event ids of each sensor, with the label a plugin's event carries.
    open: BTreeMap<(String, Sensor), BTreeMap<i64, Option<String>>>,
    problems: BTreeSet<i64>,
}

/// A change to publish: a camera's sensor going ON or OFF, or the recorder's
/// problem sensor (`None`).
pub type Changed = (Option<(String, Sensor)>, bool);

/// A retained state to publish: topic and payload.
pub type Change = (String, &'static str);

impl Sensors {
    /// Rebuild from the events open now (after a connection).
    pub fn from_open(events: &[EventRecord]) -> Self {
        let mut sensors = Self::default();
        for event in events {
            sensors.apply(event, EventPhase::Start);
        }
        sensors
    }

    /// Note an event; the sensors whose state changed, as `(camera, sensor, on)`
    /// or the recorder's problem as `None`.
    pub fn apply(&mut self, event: &EventRecord, phase: EventPhase) -> Vec<Changed> {
        let mut changed = Vec::new();
        if is_problem(event.kind) {
            let open = phase != EventPhase::End;
            let before = !self.problems.is_empty();
            if open {
                self.problems.insert(event.id);
            } else {
                self.problems.remove(&event.id);
            }
            if before == self.problems.is_empty() {
                changed.push((None, !before));
            }
        }
        let Some(camera) = event.camera_id.as_deref() else {
            return changed;
        };
        for sensor in Sensor::of(event) {
            // A detection a plugin has not raised to an alert holds nothing;
            // an update that upgrades it does.
            let plugin = matches!(sensor, Sensor::Plugin(_));
            let open = phase != EventPhase::End && !(plugin && event.detection);
            let label = plugin.then(|| plugin_label(event)).flatten();
            let ids = self
                .open
                .entry((camera.to_owned(), sensor.clone()))
                .or_default();
            let before = !ids.is_empty();
            if open {
                ids.insert(event.id, label);
            } else {
                ids.remove(&event.id);
            }
            let after = !ids.is_empty();
            if before != after {
                changed.push((Some((camera.to_owned(), sensor)), after));
            }
        }
        changed
    }

    /// Whether a sensor is ON. `Online` is ON unless an offline event is open.
    pub fn is_on(&self, camera: &str, sensor: &Sensor) -> bool {
        let open = self
            .open
            .get(&(camera.to_owned(), sensor.clone()))
            .is_some_and(|ids| !ids.is_empty());
        if *sensor == Sensor::Online {
            !open
        } else {
            open
        }
    }

    /// What a plugin sensor's newest open alert found, while it is ON.
    pub fn label(&self, camera: &str, sensor: &Sensor) -> Option<&str> {
        self.open
            .get(&(camera.to_owned(), sensor.clone()))?
            .iter()
            .next_back()?
            .1
            .as_deref()
    }

    /// The plugin sensors with an alert open now.
    pub fn open_plugin_sensors(&self) -> BTreeSet<(String, String)> {
        self.open
            .iter()
            .filter(|(_, ids)| !ids.is_empty())
            .filter_map(|((camera, sensor), _)| match sensor {
                Sensor::Plugin(id) => Some((camera.clone(), id.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn problem(&self) -> bool {
        !self.problems.is_empty()
    }
}

/// The attributes of a plugin sensor: what it found while it is ON.
pub fn attributes(label: Option<&str>) -> Value {
    match label {
        Some(label) => json!({ "label": label }),
        None => json!({}),
    }
}

/// The payload of a sensor's state.
pub fn payload(on: bool) -> &'static str {
    if on {
        ON
    } else {
        OFF
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_core::event::EventSource;

    fn event(id: i64, kind: EventKind, camera: Option<&str>) -> EventRecord {
        EventRecord {
            id,
            camera_id: camera.map(Into::into),
            kind,
            source: EventSource::Onvif,
            start_ms: 1000,
            end_ms: None,
            topic: None,
            score: Some(0.8),
            zones: vec![],
            bbox: None,
            thumbnail: None,
            detail: None,
            acknowledged: false,
            kept: false,
            detection: false,
            legacy: false,
        }
    }

    fn plugin_event(id: i64, plugin: &str, label: Option<&str>, camera: &str) -> EventRecord {
        let mut found = event(id, EventKind::Object, Some(camera));
        found.source = EventSource::Plugin;
        found.topic = Some(plugin.into());
        found.detail = label.map(Into::into);
        found
    }

    fn detect(camera: &str) -> (String, Sensor) {
        (camera.to_owned(), Sensor::Plugin("nw.detect".into()))
    }

    #[test]
    fn topics_are_safe_and_stable() {
        let topics = Topics::new("site-a/neurowatch", "homeassistant");
        assert_eq!(topics.availability(), "site-a/neurowatch/status");
        let plugin = Sensor::Plugin("nw.detect".into());
        assert_eq!(
            topics.state("Front Door#1", &plugin),
            "site-a/neurowatch/front_door_1/plugin_nw_detect"
        );
        assert_eq!(
            topics.attributes("cam-1", &plugin),
            "site-a/neurowatch/cam-1/plugin_nw_detect/attributes"
        );
        let (topic, document) =
            topics.sensor_config("cam-1", "Front door", &plugin, Some("NeuroWatch Detect"));
        assert_eq!(
            topic,
            "homeassistant/binary_sensor/neurowatch_site-a_neurowatch_cam-1_plugin_nw_detect/config"
        );
        assert_eq!(document["name"], "NeuroWatch Detect");
        assert_eq!(
            document["state_topic"],
            "site-a/neurowatch/cam-1/plugin_nw_detect"
        );
        assert_eq!(
            document["json_attributes_topic"],
            "site-a/neurowatch/cam-1/plugin_nw_detect/attributes"
        );
        assert_eq!(document["device"]["name"], "Front door");
        assert_eq!(
            document["device"]["via_device"],
            "neurowatch_site-a_neurowatch"
        );
        assert_eq!(document["availability_topic"], "site-a/neurowatch/status");
        // Motion keeps its id, name, class and topic: automations on it keep working.
        let (topic, motion) = topics.sensor_config("cam-1", "Front door", &Sensor::Motion, None);
        assert_eq!(
            topic,
            "homeassistant/binary_sensor/neurowatch_site-a_neurowatch_cam-1_motion/config"
        );
        assert_eq!(motion["device_class"], "motion");
        assert_eq!(motion["name"], "Motion");
        assert_eq!(motion["state_topic"], "site-a/neurowatch/cam-1/motion");
        assert!(motion.get("json_attributes_topic").is_none());
        let (_, picture) = topics.picture_config("cam-1", "Front door");
        assert_eq!(picture["image_topic"], "site-a/neurowatch/cam-1/picture");
        // Removing a camera: motion, online, the four old sensors, the picture.
        assert_eq!(topics.camera_config_topics("cam-1").len(), 7);
    }

    #[test]
    fn the_old_sensors_are_removed_through_discovery_and_motion_is_not() {
        let topics = Topics::new("nw", "homeassistant");
        let removed = topics.legacy_topics("cam-1");
        for id in ["person", "vehicle", "animal", "object"] {
            assert!(
                removed.contains(&format!(
                    "homeassistant/binary_sensor/neurowatch_nw_cam-1_{id}/config"
                )),
                "{id} config"
            );
            assert!(removed.contains(&format!("nw/cam-1/{id}")), "{id} state");
        }
        assert_eq!(removed.len(), 8);
        assert!(
            !removed
                .iter()
                .any(|t| t.contains("motion") || t.contains("online")),
            "{removed:?}"
        );
        // None of the removed ids is a sensor any more.
        for sensor in Sensor::FIXED {
            assert!(!LEGACY_SENSORS.contains(&sensor.id().as_str()));
        }
    }

    #[test]
    fn a_sensor_stays_on_until_the_last_of_its_events_ends() {
        let mut sensors = Sensors::default();
        let motion = event(1, EventKind::Motion, Some("cam"));
        let crossing = event(2, EventKind::LineCrossing, Some("cam"));
        let on = Some(("cam".to_owned(), Sensor::Motion));
        assert_eq!(
            sensors.apply(&motion, EventPhase::Start),
            vec![(on.clone(), true)]
        );
        assert!(sensors.apply(&crossing, EventPhase::Start).is_empty());
        assert!(sensors.apply(&motion, EventPhase::End).is_empty());
        assert!(sensors.is_on("cam", &Sensor::Motion));
        assert_eq!(sensors.apply(&crossing, EventPhase::End), vec![(on, false)]);
        assert!(!sensors.is_on("cam", &Sensor::Motion));
    }

    #[test]
    fn a_plugin_has_its_own_sensor_with_the_label_and_the_motion_sensor_stays_any_motion() {
        let mut sensors = Sensors::default();
        let person = plugin_event(1, "nw.detect", Some("Person"), "cam");
        let forklift = plugin_event(2, "nw.detect", Some("Forklift"), "cam");
        let other = plugin_event(3, "nw.other", Some("Dog"), "cam");
        assert_eq!(
            sensors.apply(&person, EventPhase::Start),
            vec![(Some(detect("cam")), true)]
        );
        assert_eq!(sensors.label("cam", &detect("cam").1), Some("Person"));
        assert!(sensors.apply(&forklift, EventPhase::Start).is_empty());
        assert_eq!(
            sensors.label("cam", &detect("cam").1),
            Some("Forklift"),
            "the newest open alert's"
        );
        // Another plugin is another sensor; neither turns motion on.
        assert_eq!(sensors.apply(&other, EventPhase::Start).len(), 1);
        assert!(!sensors.is_on("cam", &Sensor::Motion));
        // Other cameras have none.
        assert!(!sensors.is_on("elsewhere", &detect("cam").1));
        assert!(sensors.apply(&person, EventPhase::End).is_empty());
        assert!(sensors.is_on("cam", &detect("cam").1));
        assert_eq!(
            sensors.apply(&forklift, EventPhase::End),
            vec![(Some(detect("cam")), false)]
        );
        assert_eq!(sensors.label("cam", &detect("cam").1), None);
        // The Motion plugin: its own sensor, and the motion sensor too.
        let mut motion = plugin_event(4, "nw.motion", None, "cam");
        motion.kind = EventKind::Motion;
        let changed = sensors.apply(&motion, EventPhase::Start);
        assert_eq!(changed.len(), 2, "{changed:?}");
        assert!(sensors.is_on("cam", &Sensor::Motion));
        assert_eq!(
            sensors.label("cam", &Sensor::Plugin("nw.motion".into())),
            Some("Motion")
        );
    }

    #[test]
    fn a_detection_holds_no_plugin_sensor_until_it_is_raised_to_an_alert() {
        let mut sensors = Sensors::default();
        let mut found = plugin_event(1, "nw.detect", Some("Person"), "cam");
        found.detection = true;
        assert!(sensors.apply(&found, EventPhase::Start).is_empty());
        assert!(!sensors.is_on("cam", &detect("cam").1));
        found.detection = false;
        assert_eq!(
            sensors.apply(&found, EventPhase::Update),
            vec![(Some(detect("cam")), true)]
        );
        assert_eq!(
            sensors.apply(&found, EventPhase::End),
            vec![(Some(detect("cam")), false)]
        );
        // A rebuild after a connection counts only alerts.
        let open = [
            {
                let mut d = plugin_event(5, "nw.detect", None, "cam");
                d.detection = true;
                d
            },
            plugin_event(6, "nw.other", Some("Dog"), "cam"),
        ];
        let sensors = Sensors::from_open(&open);
        assert_eq!(
            sensors.open_plugin_sensors(),
            BTreeSet::from([("cam".to_owned(), "nw.other".to_owned())])
        );
    }

    #[test]
    fn plugin_attributes_carry_the_label_only_while_on() {
        assert_eq!(attributes(Some("Forklift")), json!({"label": "Forklift"}));
        assert_eq!(attributes(None), json!({}));
        // An event naming no valid plugin turns nothing on.
        let mut bad = plugin_event(1, "Not A Plugin!", Some("x"), "cam");
        assert!(Sensor::of(&bad).is_empty());
        bad.topic = None;
        assert!(Sensor::of(&bad).is_empty());
        // Not a plugin's event, whatever its topic says.
        let mut camera = event(2, EventKind::Tamper, Some("cam"));
        camera.source = EventSource::Onvif;
        camera.topic = Some("nw.detect".into());
        assert!(Sensor::of(&camera).is_empty());
    }

    #[test]
    fn an_offline_camera_turns_online_off_and_problems_reach_the_recorder() {
        let offline = event(3, EventKind::CameraOffline, Some("cam"));
        let sensors = Sensors::from_open(&[offline]);
        assert!(!sensors.is_on("cam", &Sensor::Online));
        assert!(sensors.is_on("other", &Sensor::Online));
        let mut sensors = Sensors::default();
        let disk = event(4, EventKind::DiskLow, None);
        assert_eq!(sensors.apply(&disk, EventPhase::Start), vec![(None, true)]);
        assert!(sensors.problem());
        assert_eq!(sensors.apply(&disk, EventPhase::End), vec![(None, false)]);
    }

    #[test]
    fn events_are_published_with_their_camera_phase_and_plugin() {
        let message = event_message(
            &plugin_event(5, "nw.detect", Some("Person"), "cam"),
            EventPhase::Start,
            Some("Gate"),
        );
        assert_eq!(message["kind"], "object");
        assert_eq!(message["phase"], "start");
        assert_eq!(message["camera_name"], "Gate");
        assert_eq!(message["topic"], "nw.detect");
        assert_eq!(message["plugin"], "nw.detect");
        assert_eq!(message["detail"], "Person");
        let own = event_message(&event(6, EventKind::DiskLow, None), EventPhase::End, None);
        assert!(own["plugin"].is_null());
    }
}
