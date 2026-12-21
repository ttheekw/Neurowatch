//! MQTT and Home Assistant: NeuroWatch publishes its cameras' sensors
//! (motion, online, and one per event-raising plugin), the latest event picture, a
//! recorder problem sensor and every event to an MQTT broker, and announces
//! them to Home Assistant through MQTT discovery. Topics are in [`discovery`].
//!
//! The service follows the [`EventHub`] like alerts do. The broker connection
//! runs on its own task (rumqttc's event loop) and every publish has a short
//! timeout, so a slow or missing broker never holds up events or recording.
//! Settings changes (`mqtt.set`) reconnect at once ([`MqttService::reconfigured`]).

pub mod config;
pub mod discovery;
/// Also the directory sign-in connection's certificate checks
/// (`crate::accounts::directory::tls`).
pub(crate) mod tls;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nw_core::event::EventPhase;
use rumqttc::{
    AsyncClient, ConnectReturnCode, ConnectionError, Event, LastWill, MqttOptions, Packet, QoS,
    TlsConfiguration, Transport,
};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc, Notify, RwLock};

use crate::app_state::AppState;
use crate::events::EventHub;
pub use config::MqttConfig;
use discovery::{payload, Sensor, Sensors, Topics, OFFLINE, ONLINE};

/// A publish that cannot be queued within this is dropped (broker gone).
const PUBLISH_WAIT: Duration = Duration::from_secs(2);
/// After a failed connection, the next attempt waits this long.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How often the camera list is compared with what was announced.
const CAMERAS_EVERY: Duration = Duration::from_secs(30);
/// Event pictures can be large; the broker's own limit still applies.
const MAX_PACKET: usize = 4 * 1024 * 1024;
/// Kinds a camera reported within this long are announced at connection.
const SEEN_WITHIN_MS: i64 = 30 * 24 * 3600 * 1000;

/// `mqtt.status`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MqttStatus {
    /// `off`, `connecting`, `connected` or `error`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// `host:port` while switched on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker: Option<String>,
}

impl Default for MqttStatus {
    fn default() -> Self {
        Self {
            state: "off",
            detail: None,
            broker: None,
        }
    }
}

#[derive(Default)]
pub struct MqttService {
    status: Mutex<MqttStatus>,
    changed: Notify,
}

enum Ended {
    Shutdown,
    Changed,
}

enum Polled {
    Connected,
    Failed(String),
}

impl MqttService {
    pub fn status(&self) -> MqttStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn set_status(&self, state: &'static str, detail: Option<String>, broker: Option<String>) {
        if let Ok(mut status) = self.status.lock() {
            *status = MqttStatus {
                state,
                detail,
                broker,
            };
        }
    }

    #[cfg(test)]
    pub(crate) fn set_status_for_test(
        &self,
        state: &'static str,
        detail: Option<String>,
        broker: Option<String>,
    ) {
        self.set_status(state, detail, broker);
    }

    /// The settings changed: reconnect with the new ones.
    pub fn reconfigured(&self) {
        self.changed.notify_one();
    }

    /// Follow the settings and the hub until shutdown.
    pub async fn run(
        self: Arc<Self>,
        state: Arc<RwLock<AppState>>,
        hub: Arc<EventHub>,
        mut shutdown: broadcast::Receiver<()>,
    ) {
        loop {
            let config = state.read().await.config.mqtt.clone();
            if !config.enabled || config.host.is_empty() {
                self.set_status("off", None, None);
                tokio::select! {
                    _ = shutdown.recv() => return,
                    _ = self.changed.notified() => continue,
                }
            }
            match self.session(&state, &hub, &config, &mut shutdown).await {
                Ended::Shutdown => return,
                Ended::Changed => continue,
            }
        }
    }

    async fn session(
        &self,
        state: &Arc<RwLock<AppState>>,
        hub: &Arc<EventHub>,
        config: &MqttConfig,
        shutdown: &mut broadcast::Receiver<()>,
    ) -> Ended {
        let broker = Some(format!("{}:{}", config.host, config.port));
        let topics = Topics::new(&config.topic_prefix, &config.discovery_prefix);
        if config.credentials_without_tls() {
            // Once per connection settings; never the user name or password.
            tracing::warn!(
                broker = ?broker,
                "MQTT sends the broker's user name and password without TLS; turn on the \
                 encrypted connection if the broker offers it"
            );
        }
        let options = match options(config, &topics, "", None).await {
            Ok(options) => options,
            Err(error) => {
                self.set_status("error", Some(error), broker);
                return tokio::select! {
                    _ = shutdown.recv() => Ended::Shutdown,
                    _ = self.changed.notified() => Ended::Changed,
                };
            }
        };
        self.set_status("connecting", None, broker.clone());
        let (client, mut eventloop) = AsyncClient::new(options, 256);
        let (tx, mut polled) = mpsc::channel(8);
        let poller = tokio::spawn(async move {
            loop {
                let message = match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => Polled::Connected,
                    Ok(_) => continue,
                    Err(error) => Polled::Failed(describe(&error)),
                };
                let failed = matches!(message, Polled::Failed(_));
                if tx.send(message).await.is_err() {
                    return;
                }
                if failed {
                    tokio::time::sleep(RETRY_AFTER).await;
                }
            }
        });
        let mut publisher = Publisher {
            client: client.clone(),
            topics,
            discovery: config.discovery,
            sensors: Sensors::default(),
            announced: BTreeSet::new(),
            wanted: Wanted::default(),
        };
        let mut notices = hub.subscribe();
        let mut connected = false;
        let mut cameras = tokio::time::interval(CAMERAS_EVERY);
        let ended = loop {
            tokio::select! {
                _ = shutdown.recv() => break Ended::Shutdown,
                _ = self.changed.notified() => break Ended::Changed,
                message = polled.recv() => match message {
                    Some(Polled::Connected) => {
                        connected = true;
                        self.set_status("connected", None, broker.clone());
                        tracing::info!(broker = ?broker, "MQTT connected");
                        publisher.announce(state, hub).await;
                    }
                    Some(Polled::Failed(detail)) => {
                        if connected {
                            tracing::warn!(%detail, "MQTT connection lost; reconnecting");
                        }
                        connected = false;
                        self.set_status("error", Some(detail), broker.clone());
                    }
                    None => break Ended::Changed,
                },
                notice = notices.recv() => match notice {
                    Ok(notice) if connected => publisher.event(state, &notice.event, notice.phase).await,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "MQTT fell behind the events; sensors are refreshed");
                        if connected {
                            publisher.announce(state, hub).await;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break Ended::Shutdown,
                },
                _ = cameras.tick() => if connected {
                    publisher.cameras_changed(state).await;
                },
            }
        };
        if connected {
            // Say goodbye: a clean stop is not a lost recorder.
            send(&client, publisher.topics.availability(), true, OFFLINE).await;
            let _ = tokio::time::timeout(PUBLISH_WAIT, client.disconnect()).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        poller.abort();
        ended
    }

    /// Try to connect with these settings (`mqtt.test`), without disturbing
    /// the running connection.
    pub async fn test(config: &MqttConfig) -> Result<(), TestFailure> {
        let refused = tls::Refused::default();
        Self::connect_once(config, refused.clone())
            .await
            .map_err(|error| TestFailure {
                error,
                certificate: refused.fingerprint(),
            })
    }

    async fn connect_once(config: &MqttConfig, refused: tls::Refused) -> Result<(), String> {
        let topics = Topics::new(&config.topic_prefix, &config.discovery_prefix);
        let options = options(config, &topics, "-test", Some(refused)).await?;
        let (client, mut eventloop) = AsyncClient::new(options, 4);
        let result = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => return Ok(()),
                    Ok(_) => {}
                    Err(error) => return Err(describe(&error)),
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err("The broker did not answer within 8 seconds".into()));
        if result.is_ok() {
            let _ = client.try_disconnect();
            let _ = tokio::time::timeout(Duration::from_millis(500), eventloop.poll()).await;
        }
        result
    }
}

/// Why [`MqttService::test`] could not connect.
#[derive(Debug)]
pub struct TestFailure {
    /// In words a person can act on.
    pub error: String,
    /// The SHA-256 fingerprint of the broker's certificate when that is what
    /// was refused, for the user to look at and perhaps trust.
    pub certificate: Option<String>,
}

/// What the recorder wants announced: its cameras (id → name), the plugins
/// that raise events on each (bound), and the plugins' names.
#[derive(Default, PartialEq)]
struct Wanted {
    cameras: BTreeMap<String, String>,
    bound: BTreeMap<String, BTreeSet<String>>,
    plugin_names: BTreeMap<String, String>,
}

impl Wanted {
    async fn read(state: &Arc<RwLock<AppState>>) -> Self {
        let st = state.read().await;
        let cameras = st
            .config
            .cameras
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();
        let mut bound: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (camera, plugins) in st.plugins.event_plugins(&st.config.plugins) {
            bound.insert(
                camera,
                plugins.into_iter().map(|plugin| plugin.id).collect(),
            );
        }
        let plugin_names = st
            .plugins
            .plugin_names(&st.config.plugins)
            .into_iter()
            .collect();
        Self {
            cameras,
            bound,
            plugin_names,
        }
    }
}

/// What has been published on this connection, to publish only changes.
struct Publisher {
    client: AsyncClient,
    topics: Topics,
    discovery: bool,
    sensors: Sensors,
    announced: BTreeSet<(String, Sensor)>,
    /// What was announced: cameras (id → name) and the plugins bound to them.
    wanted: Wanted,
}

impl Publisher {
    /// Everything, after a (re)connection: availability, discovery, states.
    async fn announce(&mut self, state: &Arc<RwLock<AppState>>, hub: &Arc<EventHub>) {
        let (wanted, site, db) = {
            let wanted = Wanted::read(state).await;
            let st = state.read().await;
            (wanted, st.config.site_name.clone(), Arc::clone(&st.db))
        };
        self.sensors = Sensors::from_open(&hub.open_events());
        let seen = seen_sensors(db).await;
        send(&self.client, self.topics.availability(), true, ONLINE).await;
        if self.discovery {
            let (topic, document) = self
                .topics
                .recorder_config(&site, env!("CARGO_PKG_VERSION"));
            send(&self.client, topic, true, document.to_string()).await;
        }
        send(
            &self.client,
            self.topics.problem(),
            true,
            payload(self.sensors.problem()),
        )
        .await;
        self.announced.clear();
        self.wanted = Wanted::default();
        self.wanted.plugin_names = wanted.plugin_names.clone();
        for (camera, name) in &wanted.cameras {
            self.camera(camera, name, &seen, wanted.bound.get(camera))
                .await;
        }
        self.wanted = wanted;
    }

    /// A camera's sensors (always-on ones, its plugins' and those it has
    /// reported), its picture entity and their states. What an older
    /// recorder announced for person, vehicle, animal and object is removed.
    async fn camera(
        &mut self,
        camera: &str,
        name: &str,
        seen: &BTreeSet<(String, Sensor)>,
        bound: Option<&BTreeSet<String>>,
    ) {
        if self.discovery {
            let (topic, document) = self.topics.picture_config(camera, name);
            send(&self.client, topic, true, document.to_string()).await;
        }
        for topic in self.topics.legacy_topics(camera) {
            send(&self.client, topic, true, Vec::<u8>::new()).await;
        }
        for sensor in Sensor::FIXED {
            self.sensor(camera, name, sensor).await;
        }
        let mut plugins: BTreeSet<String> = bound.cloned().unwrap_or_default();
        plugins.extend(
            seen.iter()
                .filter(|(c, _)| c == camera)
                .filter_map(|(_, sensor)| match sensor {
                    Sensor::Plugin(id) => Some(id.clone()),
                    _ => None,
                }),
        );
        plugins.extend(
            self.sensors
                .open_plugin_sensors()
                .into_iter()
                .filter(|(c, _)| c == camera)
                .map(|(_, id)| id),
        );
        for id in plugins {
            self.sensor(camera, name, Sensor::Plugin(id)).await;
        }
    }

    async fn sensor(&mut self, camera: &str, name: &str, sensor: Sensor) {
        if self.discovery {
            let plugin_name = match &sensor {
                Sensor::Plugin(id) => self.wanted.plugin_names.get(id).map(String::as_str),
                _ => None,
            };
            let (topic, document) = self
                .topics
                .sensor_config(camera, name, &sensor, plugin_name);
            send(&self.client, topic, true, document.to_string()).await;
        }
        self.publish_state(camera, &sensor).await;
        self.announced.insert((camera.to_owned(), sensor));
    }

    /// A sensor's retained state; a plugin sensor's attributes go first, so
    /// an automation on the state change reads the label.
    async fn publish_state(&self, camera: &str, sensor: &Sensor) {
        let on = self.sensors.is_on(camera, sensor);
        if matches!(sensor, Sensor::Plugin(_)) {
            let label = on.then(|| self.sensors.label(camera, sensor)).flatten();
            send(
                &self.client,
                self.topics.attributes(camera, sensor),
                true,
                discovery::attributes(label).to_string(),
            )
            .await;
        }
        send(
            &self.client,
            self.topics.state(camera, sensor),
            true,
            payload(on),
        )
        .await;
    }

    async fn event(
        &mut self,
        state: &Arc<RwLock<AppState>>,
        event: &nw_core::event::EventRecord,
        phase: EventPhase,
    ) {
        let camera_name = match event.camera_id.as_deref() {
            Some(camera) => self.wanted.cameras.get(camera).cloned(),
            None => None,
        };
        // An update is not published as an event of its own, but it can raise
        // a plugin's detection to an alert, which turns its sensor ON.
        if phase != EventPhase::Update {
            let message = discovery::event_message(event, phase, camera_name.as_deref());
            send(
                &self.client,
                self.topics.events(),
                false,
                message.to_string(),
            )
            .await;
        }
        for (sensor, on) in self.sensors.apply(event, phase) {
            let _ = on;
            match sensor {
                None => {
                    send(
                        &self.client,
                        self.topics.problem(),
                        true,
                        payload(self.sensors.problem()),
                    )
                    .await
                }
                Some((camera, sensor)) => {
                    if !self.announced.contains(&(camera.clone(), sensor.clone())) {
                        let name = camera_name.clone().unwrap_or_else(|| camera.clone());
                        // Announced the first time the camera reports it.
                        self.sensor(&camera, &name, sensor).await;
                    } else {
                        self.publish_state(&camera, &sensor).await;
                    }
                }
            }
        }
        if phase == EventPhase::Start && event.kind.is_activity() {
            if let Some(camera) = event.camera_id.clone() {
                let (client, topic, state, id) = (
                    self.client.clone(),
                    self.topics.picture(&camera),
                    Arc::clone(state),
                    event.id,
                );
                tokio::spawn(async move {
                    if let Some(jpeg) = crate::alerts::picture(&state, id).await {
                        send(&client, topic, true, jpeg).await;
                    }
                });
            }
        }
    }

    /// Announce cameras added or renamed and plugins that began to raise
    /// events on a camera, and remove deleted cameras (and plugins no longer
    /// on a camera) from Home Assistant.
    async fn cameras_changed(&mut self, state: &Arc<RwLock<AppState>>) {
        let current = Wanted::read(state).await;
        if current == self.wanted {
            return;
        }
        let db = Arc::clone(&state.read().await.db);
        let seen = seen_sensors(db).await;
        self.wanted.plugin_names = current.plugin_names.clone();
        for (camera, name) in &current.cameras {
            if self.wanted.cameras.get(camera) != Some(name) {
                self.announced.retain(|(c, _)| c != camera);
                self.camera(camera, name, &seen, current.bound.get(camera))
                    .await;
                continue;
            }
            // Plugins that are new on the camera.
            for id in current.bound.get(camera).into_iter().flatten() {
                let sensor = Sensor::Plugin(id.clone());
                if !self.announced.contains(&(camera.clone(), sensor.clone())) {
                    self.sensor(camera, name, sensor).await;
                }
            }
        }
        // Plugin sensors of a camera that no plugin raises events on any more,
        // that nothing reported lately and that no alert holds open.
        let open = self.sensors.open_plugin_sensors();
        let gone: Vec<(String, Sensor)> = self
            .announced
            .iter()
            .filter(|(camera, sensor)| match sensor {
                Sensor::Plugin(id) => {
                    current.cameras.contains_key(camera)
                        && !current
                            .bound
                            .get(camera)
                            .is_some_and(|ids| ids.contains(id))
                        && !seen.contains(&(camera.clone(), sensor.clone()))
                        && !open.contains(&(camera.clone(), id.clone()))
                }
                _ => false,
            })
            .cloned()
            .collect();
        for (camera, sensor) in gone {
            self.remove_sensor(&camera, &sensor).await;
        }
        for camera in self
            .wanted
            .cameras
            .keys()
            .filter(|c| !current.cameras.contains_key(*c))
            .cloned()
            .collect::<Vec<_>>()
        {
            if self.discovery {
                for topic in self.topics.camera_config_topics(&camera) {
                    send(&self.client, topic, true, Vec::<u8>::new()).await;
                }
            }
            for sensor in Sensor::FIXED {
                send(
                    &self.client,
                    self.topics.state(&camera, &sensor),
                    true,
                    Vec::<u8>::new(),
                )
                .await;
            }
            let plugin_sensors: Vec<Sensor> = self
                .announced
                .iter()
                .filter(|(c, s)| *c == camera && matches!(s, Sensor::Plugin(_)))
                .map(|(_, s)| s.clone())
                .collect();
            for sensor in plugin_sensors {
                self.remove_sensor(&camera, &sensor).await;
            }
            send(
                &self.client,
                self.topics.picture(&camera),
                true,
                Vec::<u8>::new(),
            )
            .await;
        }
        self.announced
            .retain(|(c, _)| current.cameras.contains_key(c));
        self.wanted = current;
    }

    /// Take a sensor out of Home Assistant and clear what was retained for it.
    async fn remove_sensor(&mut self, camera: &str, sensor: &Sensor) {
        if self.discovery {
            send(
                &self.client,
                self.topics.sensor_config_topic(camera, sensor),
                true,
                Vec::<u8>::new(),
            )
            .await;
        }
        for topic in [
            self.topics.state(camera, sensor),
            self.topics.attributes(camera, sensor),
        ] {
            send(&self.client, topic, true, Vec::<u8>::new()).await;
        }
        self.announced.remove(&(camera.to_owned(), sensor.clone()));
    }
}

/// Plugin sensors each camera had alerts from recently: announced at
/// connection even before their next event, and while the plugin is not bound.
async fn seen_sensors(
    db: Arc<std::sync::Mutex<rusqlite::Connection>>,
) -> BTreeSet<(String, Sensor)> {
    let since = crate::events::now_ms() - SEEN_WITHIN_MS;
    tokio::task::spawn_blocking(move || {
        let Ok(conn) = db.lock() else {
            return BTreeSet::new();
        };
        let Ok(mut statement) = conn.prepare(
            "SELECT DISTINCT camera_id, topic FROM events \
             WHERE camera_id IS NOT NULL AND source = 'plugin' AND topic IS NOT NULL \
             AND detection = 0 AND ts >= ?1",
        ) else {
            return BTreeSet::new();
        };
        let rows = statement.query_map([since], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        });
        rows.map(|rows| {
            rows.filter_map(Result::ok)
                .filter(|(_, plugin)| crate::events::store::valid_plugin_id(plugin))
                .map(|(camera, plugin)| (camera, Sensor::Plugin(plugin)))
                .collect()
        })
        .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

async fn send(client: &AsyncClient, topic: String, retain: bool, payload: impl Into<Vec<u8>>) {
    let publish = client.publish(topic, QoS::AtLeastOnce, retain, payload.into());
    match tokio::time::timeout(PUBLISH_WAIT, publish).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!(%error, "MQTT publish failed"),
        Err(_) => tracing::debug!("MQTT publish dropped: the broker is not keeping up"),
    }
}

async fn options(
    config: &MqttConfig,
    topics: &Topics,
    suffix: &str,
    refused: Option<tls::Refused>,
) -> Result<MqttOptions, String> {
    let host = config
        .host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos())
        ^ std::process::id();
    let client_id = format!(
        "{}-{:06x}{suffix}",
        discovery::slug(&config.topic_prefix),
        nonce & 0xff_ffff
    );
    let mut options = MqttOptions::new(client_id, host, config.port);
    options.set_keep_alive(Duration::from_secs(30));
    options.set_max_packet_size(MAX_PACKET, MAX_PACKET);
    options.set_last_will(LastWill::new(
        topics.availability(),
        OFFLINE,
        QoS::AtLeastOnce,
        true,
    ));
    if !config.username.is_empty() {
        options.set_credentials(config.username.clone(), config.password.clone());
    }
    if config.tls {
        // A CA file is read from disk: off the runtime's threads.
        let settings = config.clone();
        let tls = tokio::task::spawn_blocking(move || tls::client_config(&settings, refused))
            .await
            .map_err(|_| "TLS could not be set up".to_owned())??;
        options.set_transport(Transport::tls_with_config(TlsConfiguration::Rustls(
            Arc::new(tls),
        )));
    }
    Ok(options)
}

/// A connection failure in words a person can act on.
fn describe(error: &ConnectionError) -> String {
    match error {
        ConnectionError::ConnectionRefused(code) => match code {
            ConnectReturnCode::BadUserNamePassword | ConnectReturnCode::NotAuthorized => {
                "The broker refused the user name or password".into()
            }
            other => format!("The broker refused the connection ({other:?})"),
        },
        ConnectionError::Io(error) => format!("Could not reach the broker: {error}"),
        ConnectionError::Tls(error) => format!(
            "Secure connection failed: {}",
            tls::describe(error).unwrap_or_else(|| error.to_string())
        ),
        ConnectionError::NetworkTimeout => "The broker did not answer".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod test_broker;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_broker_that_is_not_there_is_reported_plainly() {
        let config = MqttConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 1, // nothing listens there
            ..MqttConfig::default()
        };
        let error = MqttService::test(&config).await.unwrap_err().error;
        assert!(error.starts_with("Could not reach the broker"), "{error}");
    }

    /// Against a real TLS broker (`NW_MQTT_TEST_TLS_BROKER=127.0.0.1:8883`,
    /// e.g. Mosquitto with a certificate of its own): trusted through
    /// `NW_MQTT_TEST_TLS_CA` (a PEM file) when set, through
    /// `NW_MQTT_TEST_TLS_FINGERPRINT` when set, and refused with only the
    /// public authorities, `NW_MQTT_TEST_TLS_WRONG_CA` (another authority's
    /// PEM file) or another fingerprint. `NW_MQTT_TEST_LOGIN=user:password`
    /// when the broker asks for one.
    #[tokio::test]
    async fn a_real_tls_broker_is_trusted_through_its_ca_file_or_fingerprint() {
        let Ok(broker) = std::env::var("NW_MQTT_TEST_TLS_BROKER") else {
            eprintln!("NW_MQTT_TEST_TLS_BROKER is not set: skipped");
            return;
        };
        let (host, port) = broker.rsplit_once(':').unwrap();
        let mut config = MqttConfig {
            enabled: true,
            host: host.into(),
            port: port.parse().unwrap(),
            tls: true,
            ..MqttConfig::default()
        };
        if let Ok(login) = std::env::var("NW_MQTT_TEST_LOGIN") {
            let (user, password) = login.split_once(':').unwrap();
            config.username = user.into();
            config.password = password.into();
        }
        let public = MqttService::test(&config).await.unwrap_err().error;
        eprintln!("public authorities only: {public}");
        if let Ok(ca_file) = std::env::var("NW_MQTT_TEST_TLS_CA") {
            let trusted = MqttConfig {
                ca_file,
                ..config.clone()
            };
            MqttService::test(&trusted).await.unwrap();
            eprintln!("CA file: connected");
        }
        if let Ok(ca_file) = std::env::var("NW_MQTT_TEST_TLS_WRONG_CA") {
            let wrong = MqttConfig {
                ca_file,
                ..config.clone()
            };
            let refused = MqttService::test(&wrong).await.unwrap_err().error;
            eprintln!("another CA file: {refused}");
            assert!(refused.starts_with("Secure connection failed"), "{refused}");
        }
        if let Ok(fingerprint) = std::env::var("NW_MQTT_TEST_TLS_FINGERPRINT") {
            let pinned = MqttConfig {
                fingerprint,
                ..config.clone()
            };
            MqttService::test(&pinned).await.unwrap();
            eprintln!("fingerprint: connected");
            let other = MqttConfig {
                fingerprint: "00".repeat(32),
                ..config.clone()
            };
            let refused = MqttService::test(&other).await.unwrap_err().error;
            eprintln!("another fingerprint: {refused}");
            assert!(refused.contains(tls::FINGERPRINT_MISMATCH), "{refused}");
        }
    }

    /// Against a real broker (`NW_MQTT_TEST_BROKER=127.0.0.1:1883`, e.g.
    /// `docker run --rm -p 127.0.0.1:1883:1883 eclipse-mosquitto:2 mosquitto -c /mosquitto-no-auth.conf`):
    /// discovery, availability, a person event on and off, the event stream,
    /// and `offline` on a clean stop.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_real_broker_receives_discovery_states_events_and_goodbye() {
        let Ok(broker) = std::env::var("NW_MQTT_TEST_BROKER") else {
            eprintln!("NW_MQTT_TEST_BROKER is not set: skipped");
            return;
        };
        let (host, port) = broker.rsplit_once(':').unwrap();
        discovery_states_events_and_goodbye(host, port).await;
    }

    /// The same, against the tests' own small broker (`test_broker.rs`), so
    /// it always runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_broker_receives_discovery_states_events_and_goodbye() {
        let port = super::test_broker::start().await;
        discovery_states_events_and_goodbye("127.0.0.1", &port.to_string()).await;
    }

    #[tokio::test]
    async fn testing_the_settings_against_a_broker_succeeds() {
        let port = super::test_broker::start().await;
        let config = MqttConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
            ..MqttConfig::default()
        };
        MqttService::test(&config).await.unwrap();
    }

    /// A certificate authority and a broker certificate it signed for
    /// `names`, and the broker's TLS settings with that certificate.
    struct Issued {
        ca_pem: String,
        certificate: rustls::pki_types::CertificateDer<'static>,
        server: rustls::ServerConfig,
    }

    fn provider() -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(rustls::crypto::ring::default_provider())
    }

    fn server_config(
        certificate: rustls::pki_types::CertificateDer<'static>,
        key: &rcgen::KeyPair,
        versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> rustls::ServerConfig {
        rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap()
    }

    /// Generated only for these tests; no deployment keys.
    fn issue(names: &[&str]) -> Issued {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(rcgen::DnType::CommonName, "NeuroWatch test CA");
        let ca = ca.self_signed(&ca_key).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
        let certificate = rcgen::CertificateParams::new(names)
            .unwrap()
            .signed_by(&key, &ca, &ca_key)
            .unwrap();
        let der = certificate.der().clone();
        Issued {
            ca_pem: ca.pem(),
            server: server_config(der.clone(), &key, rustls::DEFAULT_VERSIONS),
            certificate: der,
        }
    }

    fn tls_settings(port: u16) -> MqttConfig {
        MqttConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
            tls: true,
            username: "nw".into(),
            password: "s3cret".into(),
            ..MqttConfig::default()
        }
    }

    struct TempFile(std::path::PathBuf);
    impl TempFile {
        fn new(contents: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("nw-mqtt-ca-{}.pem", uuid::Uuid::new_v4()));
            std::fs::write(&path, contents).unwrap();
            Self(path)
        }
        fn path(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn tls_trusts_a_broker_certificate_signed_by_the_ca_file() {
        let issued = issue(&["127.0.0.1", "localhost"]);
        let broker = super::test_broker::start_tls(issued.server).await;
        let ca = TempFile::new(&issued.ca_pem);
        let config = MqttConfig {
            ca_file: ca.path(),
            ..tls_settings(broker.port)
        };
        MqttService::test(&config).await.unwrap();
        assert_eq!(broker.connects(), 1);
    }

    /// A self-signed broker certificate (not marked as an authority) can be
    /// the CA file itself; its name is still checked.
    #[tokio::test]
    async fn tls_trusts_a_self_signed_broker_certificate_given_as_the_ca_file() {
        let key = rcgen::KeyPair::generate().unwrap();
        let made = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let broker = super::test_broker::start_tls(server_config(
            made.der().clone(),
            &key,
            rustls::DEFAULT_VERSIONS,
        ))
        .await;
        let own = TempFile::new(&made.pem());
        let config = MqttConfig {
            ca_file: own.path(),
            ..tls_settings(broker.port)
        };
        MqttService::test(&config).await.unwrap();
        assert_eq!(broker.connects(), 1);
    }

    #[tokio::test]
    async fn tls_refuses_a_broker_the_ca_file_did_not_sign_and_sends_no_login() {
        let issued = issue(&["127.0.0.1"]);
        let other = issue(&["127.0.0.1"]);
        let broker = super::test_broker::start_tls(issued.server).await;
        let wrong = TempFile::new(&other.ca_pem);
        let config = MqttConfig {
            ca_file: wrong.path(),
            ..tls_settings(broker.port)
        };
        let error = MqttService::test(&config).await.unwrap_err().error;
        assert!(
            error.starts_with("Secure connection failed")
                && error.contains("not signed by a trusted certificate authority"),
            "{error}"
        );
        // Without a CA file only the public authorities are trusted, as before.
        let error = MqttService::test(&tls_settings(broker.port))
            .await
            .unwrap_err()
            .error;
        assert!(
            error.starts_with("Secure connection failed")
                && error.contains("not signed by a trusted certificate authority"),
            "{error}"
        );
        assert_eq!(broker.connects(), 0, "no user name or password was sent");
    }

    #[tokio::test]
    async fn tls_with_a_ca_file_still_checks_the_brokers_name() {
        let issued = issue(&["broker.example"]);
        let broker = super::test_broker::start_tls(issued.server).await;
        let ca = TempFile::new(&issued.ca_pem);
        let config = MqttConfig {
            ca_file: ca.path(),
            ..tls_settings(broker.port)
        };
        let error = MqttService::test(&config).await.unwrap_err().error;
        assert!(
            error.starts_with("Secure connection failed")
                && error.contains("does not name the address"),
            "{error}"
        );
        assert_eq!(broker.connects(), 0);
    }

    #[tokio::test]
    async fn a_ca_file_that_cannot_be_read_is_reported_before_connecting() {
        let config = MqttConfig {
            ca_file: std::env::temp_dir()
                .join("nw-mqtt-missing-ca.pem")
                .to_string_lossy()
                .into_owned(),
            ..tls_settings(1)
        };
        let error = MqttService::test(&config).await.unwrap_err().error;
        assert!(
            error.starts_with("Could not read the CA certificate file"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_pinned_fingerprint_trusts_only_that_certificate_over_tls_1_2_and_1_3() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            // Self-signed, for a name other than the address: only the pin vouches.
            let key = rcgen::KeyPair::generate().unwrap();
            let made = rcgen::CertificateParams::new(vec!["core-mosquitto".to_owned()])
                .unwrap()
                .self_signed(&key)
                .unwrap();
            let der = made.der().clone();
            let broker =
                super::test_broker::start_tls(server_config(der.clone(), &key, &[version])).await;
            let pinned = MqttConfig {
                fingerprint: crate::camera_tls::fingerprint(&der).to_lowercase(),
                ..tls_settings(broker.port)
            };
            MqttService::test(&pinned).await.unwrap();
            assert_eq!(broker.connects(), 1);

            let other = issue(&["127.0.0.1"]);
            let mismatch = MqttConfig {
                fingerprint: crate::camera_tls::fingerprint(&other.certificate),
                ..tls_settings(broker.port)
            };
            let error = MqttService::test(&mismatch).await.unwrap_err().error;
            assert!(error.contains(tls::FINGERPRINT_MISMATCH), "{error}");
            assert_eq!(broker.connects(), 1, "no login after the mismatch");
        }
    }

    /// Test Connection reports the certificate it refused, and sends no login
    /// to it; with that fingerprint entered, it connects.
    #[tokio::test]
    async fn a_refused_broker_certificate_is_reported_and_connects_once_trusted() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let key = rcgen::KeyPair::generate().unwrap();
            let made = rcgen::CertificateParams::new(vec!["core-mosquitto".to_owned()])
                .unwrap()
                .self_signed(&key)
                .unwrap();
            let der = made.der().clone();
            let presented = crate::camera_tls::fingerprint(&der);
            let broker = super::test_broker::start_tls(server_config(der, &key, &[version])).await;
            let unknown = tls_settings(broker.port);
            let another = MqttConfig {
                fingerprint: "00".repeat(32),
                ..unknown.clone()
            };
            for config in [&unknown, &another] {
                let refused = MqttService::test(config).await.unwrap_err();
                assert_eq!(refused.certificate.as_deref(), Some(presented.as_str()));
                assert!(
                    refused.error.starts_with("Secure connection failed"),
                    "{}",
                    refused.error
                );
            }
            assert_eq!(broker.connects(), 0, "no user name or password was sent");

            let trusted = MqttConfig {
                fingerprint: presented,
                ..unknown
            };
            MqttService::test(&trusted).await.unwrap();
            assert_eq!(broker.connects(), 1);
        }
    }

    /// Only a refused certificate is reported, not one of a broker that could
    /// not be reached or does not speak TLS.
    #[tokio::test]
    async fn other_failures_report_no_certificate() {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = free.local_addr().unwrap().port();
        drop(free);
        assert!(MqttService::test(&tls_settings(closed))
            .await
            .unwrap_err()
            .certificate
            .is_none());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, b"not TLS at all").await;
            }
        });
        let failed = MqttService::test(&tls_settings(port)).await.unwrap_err();
        assert!(failed.certificate.is_none(), "{failed:?}");
    }

    /// A pinned certificate presented by a server without its private key
    /// (it signs the handshake with another key) is refused.
    #[tokio::test]
    async fn a_pinned_certificate_without_its_private_key_is_refused() {
        #[derive(Debug)]
        struct Impostor(Arc<rustls::sign::CertifiedKey>);
        impl rustls::server::ResolvesServerCert for Impostor {
            fn resolve(
                &self,
                _: rustls::server::ClientHello<'_>,
            ) -> Option<Arc<rustls::sign::CertifiedKey>> {
                Some(Arc::clone(&self.0))
            }
        }
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let real = rcgen::generate_simple_self_signed(vec!["broker".into()]).unwrap();
            let other_key = rcgen::KeyPair::generate().unwrap();
            let signing = provider()
                .key_provider
                .load_private_key(rustls::pki_types::PrivateKeyDer::Pkcs8(
                    other_key.serialize_der().into(),
                ))
                .unwrap();
            let impostor = rustls::sign::CertifiedKey::new(vec![real.cert.der().clone()], signing);
            let server = rustls::ServerConfig::builder_with_provider(provider())
                .with_protocol_versions(&[version])
                .unwrap()
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(Impostor(Arc::new(impostor))));
            let broker = super::test_broker::start_tls(server).await;
            let config = MqttConfig {
                fingerprint: crate::camera_tls::fingerprint(real.cert.der()),
                ..tls_settings(broker.port)
            };
            let failed = MqttService::test(&config).await.unwrap_err();
            assert!(
                failed.error.starts_with("Secure connection failed"),
                "{}",
                failed.error
            );
            assert!(failed.certificate.is_none(), "it is already trusted");
            assert_eq!(broker.connects(), 0);
        }
    }

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// One warning when the connection starts, naming neither the user name
    /// nor the password; none with TLS or without a login.
    #[tokio::test]
    async fn a_login_without_tls_is_warned_about_once_in_the_log() {
        async fn logged(mqtt: MqttConfig) -> String {
            let logs = Logs::default();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_env_filter(crate::logging::default_log_filter())
                .with_writer(logs.clone())
                .finish();
            let _guard = crate::logging::test_capture::set_default(subscriber);
            let config = crate::config::AppConfig {
                mqtt,
                ..crate::config::AppConfig::default()
            };
            let path =
                std::env::temp_dir().join(format!("nw-mqtt-log-{}.json", uuid::Uuid::new_v4()));
            let state = Arc::new(RwLock::new(AppState::with_database(
                config,
                path.clone(),
                crate::pipeline::hwaccel::HwAccelKind::Software,
                crate::db::connection::open_in_memory().unwrap(),
            )));
            let (hub, service) = {
                let st = state.read().await;
                (Arc::clone(&st.events), Arc::clone(&st.mqtt))
            };
            let (shutdown, _) = broadcast::channel(1);
            let running = tokio::spawn(Arc::clone(&service).run(
                Arc::clone(&state),
                hub,
                shutdown.subscribe(),
            ));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !matches!(service.status().state, "connected" | "error") {
                assert!(tokio::time::Instant::now() < deadline, "never connected");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            shutdown.send(()).unwrap();
            running.await.unwrap();
            let _ = std::fs::remove_file(path);
            let text = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
            text
        }
        let port = super::test_broker::start().await;
        let plain = MqttConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
            username: "nw-login".into(),
            password: "s3cret".into(),
            ..MqttConfig::default()
        };
        let text = logged(plain.clone()).await;
        assert_eq!(
            text.matches("without TLS").count(),
            1,
            "one warning: {text}"
        );
        assert!(
            !text.contains("s3cret") && !text.contains("nw-login"),
            "{text}"
        );
        let anonymous = MqttConfig {
            username: String::new(),
            password: String::new(),
            ..plain.clone()
        };
        assert!(!logged(anonymous).await.contains("without TLS"));
        let issued = issue(&["127.0.0.1"]);
        let tls_broker = super::test_broker::start_tls(issued.server).await;
        let ca = TempFile::new(&issued.ca_pem);
        let secure = MqttConfig {
            ca_file: ca.path(),
            ..tls_settings(tls_broker.port)
        };
        assert!(!logged(secure).await.contains("without TLS"));
    }

    async fn discovery_states_events_and_goodbye(host: &str, port: &str) {
        let prefix = format!("nwtest{}", std::process::id());
        let mut config = crate::config::AppConfig::default();
        let mut camera =
            nw_core::camera::CameraConfig::new("Front door", "rtsp://example.invalid/s");
        camera.id = "cam-1".into();
        config.cameras.push(camera);
        config.mqtt = MqttConfig {
            enabled: true,
            host: host.into(),
            port: port.parse().unwrap(),
            topic_prefix: prefix.clone(),
            discovery_prefix: format!("{prefix}-ha"),
            ..MqttConfig::default()
        };
        let path = std::env::temp_dir().join(format!("{prefix}.json"));
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path.clone(),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let (hub, service) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.mqtt))
        };

        // A listener, as Home Assistant would be.
        let mut options =
            MqttOptions::new(format!("{prefix}-listener"), host, port.parse().unwrap());
        options.set_max_packet_size(MAX_PACKET, MAX_PACKET);
        let (listener, mut incoming) = AsyncClient::new(options, 16);
        listener
            .subscribe(format!("{prefix}/#"), QoS::AtLeastOnce)
            .await
            .unwrap();
        listener
            .subscribe(format!("{prefix}-ha/#"), QoS::AtLeastOnce)
            .await
            .unwrap();
        let (seen_tx, mut seen) = mpsc::unbounded_channel::<(String, String)>();
        tokio::spawn(async move {
            while let Ok(event) = incoming.poll().await {
                if let Event::Incoming(Packet::Publish(publish)) = event {
                    let _ = seen_tx.send((
                        publish.topic.clone(),
                        String::from_utf8_lossy(&publish.payload).into_owned(),
                    ));
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;

        let (shutdown, _) = broadcast::channel(1);
        let running = tokio::spawn(Arc::clone(&service).run(
            Arc::clone(&state),
            Arc::clone(&hub),
            shutdown.subscribe(),
        ));
        let mut log: Vec<(String, String)> = Vec::new();
        async fn until(
            seen: &mut mpsc::UnboundedReceiver<(String, String)>,
            log: &mut Vec<(String, String)>,
            topic: &str,
            test: impl Fn(&str) -> bool,
        ) -> String {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                if let Some((_, p)) = log.iter().find(|(t, p)| t == topic && test(p)) {
                    return p.clone();
                }
                match tokio::time::timeout_at(deadline, seen.recv()).await {
                    Ok(Some(message)) => log.push(message),
                    _ => panic!("nothing on {topic}; saw {log:?}"),
                }
            }
        }

        until(&mut seen, &mut log, &format!("{prefix}/status"), |p| {
            p == ONLINE
        })
        .await;
        let config_topic =
            format!("{prefix}-ha/binary_sensor/neurowatch_{prefix}_cam-1_motion/config");
        let document = until(&mut seen, &mut log, &config_topic, |_| true).await;
        let document: serde_json::Value = serde_json::from_str(&document).unwrap();
        assert_eq!(document["device"]["name"], "Front door");
        until(
            &mut seen,
            &mut log,
            &format!("{prefix}/cam-1/online"),
            |p| p == "ON",
        )
        .await;
        assert_eq!(service.status().state, "connected");

        let event = hub.start(
            crate::events::NewEvent::new(
                Some("cam-1".into()),
                nw_core::event::EventKind::Object,
                nw_core::event::EventSource::Plugin,
            )
            .topic("nw.detect".to_owned())
            .detail("Person".to_owned()),
        );
        until(
            &mut seen,
            &mut log,
            &format!("{prefix}/cam-1/plugin_nw_detect"),
            |p| p == "ON",
        )
        .await;
        until(
            &mut seen,
            &mut log,
            &format!("{prefix}/cam-1/plugin_nw_detect/attributes"),
            |p| p.contains("Person"),
        )
        .await;
        let plugin_config =
            format!("{prefix}-ha/binary_sensor/neurowatch_{prefix}_cam-1_plugin_nw_detect/config");
        until(&mut seen, &mut log, &plugin_config, |_| true).await;
        // What an older recorder announced for people is taken away.
        let old_config =
            format!("{prefix}-ha/binary_sensor/neurowatch_{prefix}_cam-1_person/config");
        until(&mut seen, &mut log, &old_config, str::is_empty).await;
        let started = until(&mut seen, &mut log, &format!("{prefix}/events"), |p| {
            p.contains("\"start\"")
        })
        .await;
        assert!(
            started.contains("nw.detect") && started.contains("Front door"),
            "{started}"
        );
        hub.end(event.id);
        until(
            &mut seen,
            &mut log,
            &format!("{prefix}/cam-1/plugin_nw_detect"),
            |p| p == "OFF",
        )
        .await;

        shutdown.send(()).unwrap();
        running.await.unwrap();
        until(&mut seen, &mut log, &format!("{prefix}/status"), |p| {
            p == OFFLINE
        })
        .await;

        // Clear the retained messages this test left on the broker.
        let mut retained: BTreeSet<String> = log.iter().map(|(t, _)| t.clone()).collect();
        retained.remove(&format!("{prefix}/events"));
        for topic in retained {
            listener
                .publish(topic, QoS::AtLeastOnce, true, Vec::<u8>::new())
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = std::fs::remove_file(path);
    }
}
