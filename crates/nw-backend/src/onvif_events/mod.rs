//! The camera's own events over ONVIF: motion, intrusion, line crossing,
//! tamper, alarm inputs. They cost no decoding: one pull-point subscription
//! per camera (`CreatePullPointSubscription`, then `PullMessages` in a loop,
//! `Renew` before it expires).
//!
//! [`OnvifEvents::run`] keeps one subscriber per camera whose motion source
//! includes the camera (`motion.source` `onvif` or `both`), reconciling with
//! the configuration every few seconds or at once after `motion.configure`.
//! A subscriber that finds the camera's ONVIF service stores it on the
//! camera ([`OnvifEndpoint`]), so the search runs once.

pub mod parse;
mod settings;
pub use settings::validate_settings;
pub mod push;
mod subscriber;
pub mod tracker;

use std::collections::{BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use nw_core::camera::{CameraConfig, CameraId, OnvifEndpoint};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc, watch, Notify, RwLock};

use crate::app_state::AppState;
use crate::discovery::onvif::{self, Credentials, OnvifError, SoapClient};
use crate::events::EventHub;

const RECONCILE_EVERY: Duration = Duration::from_secs(5);

/// A subscriber's state, for `motion.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionState {
    Connecting,
    Subscribed,
    /// The camera has no ONVIF event service (or no pull points).
    Unsupported,
    Unauthorized,
    /// ONVIF is turned off on the camera.
    Disabled,
    Unreachable,
    Error,
}

/// How a subscribed camera's events reach NeuroWatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// The camera sends each event here as it happens.
    Push,
    /// NeuroWatch asks the camera for its events (a held-open request).
    Pull,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OnvifStatus {
    pub state: SubscriptionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    /// Why events are pulled rather than pushed, when push was tried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Topics the camera has sent (classified as events).
    pub topics: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_event_ms: Option<i64>,
}

impl Default for OnvifStatus {
    fn default() -> Self {
        Self {
            state: SubscriptionState::Connecting,
            detail: None,
            delivery: None,
            note: None,
            topics: BTreeSet::new(),
            last_event_ms: None,
        }
    }
}

/// What makes a subscriber restart: its camera's address, credentials and
/// motion source. The stored endpoint is left out, or storing it would
/// restart the subscriber that found it.
fn fingerprint(cam: &CameraConfig) -> String {
    format!(
        "{}\n{:?}\n{:?}\n{:?}",
        cam.url,
        cam.username,
        cam.password_b64,
        cam.motion.effective_source()
    )
}

struct Running {
    fingerprint: String,
    stop: watch::Sender<bool>,
}

/// What a camera said it can send (`GetEventProperties`), asked once per
/// camera address.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Declared {
    /// The camera's event service address the answer came from.
    service: String,
    kinds: Vec<nw_core::event::EventKind>,
}

/// Subscribers and their status.
#[derive(Default)]
pub struct OnvifEvents {
    status: Mutex<HashMap<CameraId, OnvifStatus>>,
    declared: Mutex<HashMap<CameraId, Declared>>,
    kick: Notify,
}

impl OnvifEvents {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconcile now (a camera's motion settings changed).
    pub fn kick(&self) {
        self.kick.notify_one();
    }

    pub fn status(&self, camera_id: &str) -> Option<OnvifStatus> {
        self.status.lock().ok()?.get(camera_id).cloned()
    }

    pub(crate) fn update(&self, camera_id: &str, change: impl FnOnce(&mut OnvifStatus)) {
        if let Ok(mut status) = self.status.lock() {
            change(status.entry(camera_id.to_owned()).or_default());
        }
    }

    fn forget(&self, camera_id: &str) {
        if let Ok(mut status) = self.status.lock() {
            status.remove(camera_id);
        }
        // The camera's address or settings changed (or it left): ask again.
        if let Ok(mut declared) = self.declared.lock() {
            declared.remove(camera_id);
        }
    }

    /// The event kinds the camera declared it can send, `None` while it has
    /// not answered (or its answer could not be read).
    pub fn declared_kinds(&self, camera_id: &str) -> Option<Vec<nw_core::event::EventKind>> {
        self.declared
            .lock()
            .ok()?
            .get(camera_id)
            .map(|declared| declared.kinds.clone())
    }

    /// Whether the camera's event service `service` was already asked.
    fn declared_from(&self, camera_id: &str, service: &str) -> bool {
        self.declared.lock().is_ok_and(|declared| {
            declared
                .get(camera_id)
                .is_some_and(|d| d.service == service)
        })
    }

    pub(crate) fn set_declared(
        &self,
        camera_id: &str,
        service: &str,
        kinds: Vec<nw_core::event::EventKind>,
    ) {
        if let Ok(mut declared) = self.declared.lock() {
            declared.insert(
                camera_id.to_owned(),
                Declared {
                    service: service.to_owned(),
                    kinds,
                },
            );
        }
    }

    /// Keep subscribers in line with the configuration until shutdown.
    pub async fn run(
        self: Arc<Self>,
        state: Arc<RwLock<AppState>>,
        hub: Arc<EventHub>,
        mut shutdown: broadcast::Receiver<()>,
    ) {
        let (found_tx, mut found_rx) = mpsc::unbounded_channel::<(CameraId, OnvifEndpoint)>();
        let mut running: HashMap<CameraId, Running> = HashMap::new();
        // One listener for every camera's pushed events (0: pull only).
        let push_port = state.read().await.config.events.push_port;
        let push = if push_port == 0 {
            None
        } else {
            push::PushListener::start(push_port).await
        };
        loop {
            let wanted: Vec<CameraConfig> = {
                let st = state.read().await;
                st.config
                    .cameras
                    .iter()
                    .filter(|cam| cam.motion.effective_source().uses_onvif())
                    .cloned()
                    .collect()
            };
            running.retain(|id, run| {
                let keep = wanted
                    .iter()
                    .any(|cam| &cam.id == id && fingerprint(cam) == run.fingerprint);
                if !keep {
                    let _ = run.stop.send(true);
                    self.forget(id);
                    tracing::info!(cam_id = %id, "Camera events: subscriber stopped");
                }
                keep
            });
            for cam in wanted {
                if running.contains_key(&cam.id) {
                    continue;
                }
                let (stop, stopped) = watch::channel(false);
                running.insert(
                    cam.id.clone(),
                    Running {
                        fingerprint: fingerprint(&cam),
                        stop,
                    },
                );
                self.update(&cam.id, |status| *status = OnvifStatus::default());
                tracing::info!(cam_id = %cam.id, "Camera events: subscriber started");
                tokio::spawn(subscriber::run(
                    cam,
                    Arc::clone(&hub),
                    Arc::clone(&self),
                    push.clone(),
                    stopped,
                    found_tx.clone(),
                ));
            }
            tokio::select! {
                _ = tokio::time::sleep(RECONCILE_EVERY) => {}
                _ = self.kick.notified() => {}
                Some((id, endpoint)) = found_rx.recv() => store_endpoint(&state, &id, endpoint).await,
                _ = shutdown.recv() => break,
            }
        }
        for (_, run) in running {
            let _ = run.stop.send(true);
        }
    }
}

/// Remember where a camera answers ONVIF.
async fn store_endpoint(state: &Arc<RwLock<AppState>>, camera_id: &str, endpoint: OnvifEndpoint) {
    let mut st = state.write().await;
    let Some(cam) = st.config.cameras.iter_mut().find(|c| c.id == camera_id) else {
        return;
    };
    // The user's own choice is not something the camera's answer decides.
    let mut endpoint = endpoint;
    endpoint.allow_password_text = cam
        .onvif
        .as_ref()
        .is_some_and(|saved| saved.allow_password_text);
    if cam.onvif.as_ref() == Some(&endpoint) {
        return;
    }
    cam.onvif = Some(endpoint);
    tracing::info!(cam_id = %camera_id, "Camera's ONVIF service stored");
    if let Err(error) = st.save_config() {
        tracing::warn!(%error, "Could not save the camera's ONVIF service");
    }
}

/// The camera's credentials: its username and password, else any in its URL.
pub fn credentials(cam: &CameraConfig) -> Option<Credentials> {
    let allow_password_text = cam
        .onvif
        .as_ref()
        .is_some_and(|endpoint| endpoint.allow_password_text);
    if let Some(username) = cam.username.as_deref().filter(|u| !u.is_empty()) {
        let password = cam
            .password_b64
            .as_deref()
            .and_then(|p| STANDARD.decode(p).ok())
            .and_then(|p| String::from_utf8(p).ok())
            .unwrap_or_default();
        return Some(Credentials {
            username: username.to_owned(),
            password,
            allow_password_text,
        });
    }
    let (_, rest) = cam.url.split_once("://")?;
    let authority = rest.split(['/', '?']).next()?;
    let (userinfo, _) = authority.rsplit_once('@')?;
    let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    Some(Credentials {
        username: percent_decode(username),
        password: percent_decode(password),
        allow_password_text,
    })
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&current) = bytes.get(i) {
        let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
        if current == b'%' {
            if let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
                out.push((high * 16 + low) as u8);
                i += 3;
                continue;
            }
        }
        out.push(current);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The host of a URL, without credentials or port.
pub fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next()?
    } else {
        host_port.rsplit_once(':').map_or(host_port, |(h, _)| h)
    };
    (!host.is_empty()).then(|| host.to_owned())
}

/// The port a URL names, if any.
pub fn url_port(url: &str) -> Option<u16> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let port = match host_port.strip_prefix('[') {
        Some(v6) => v6.split_once("]:")?.1,
        None => host_port.rsplit_once(':')?.1,
    };
    port.parse().ok()
}

/// The camera's IPv4 address, from its stream URL (its ONVIF service URL is
/// pinned to the same address).
async fn camera_address(cam: &CameraConfig) -> Result<Ipv4Addr, OnvifError> {
    let host = url_host(&cam.url)
        .or_else(|| {
            cam.onvif
                .as_ref()
                .and_then(|endpoint| url_host(&endpoint.device_url))
        })
        .ok_or_else(|| OnvifError::Invalid("the camera's address could not be read".into()))?;
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(ip);
    }
    let addresses = tokio::net::lookup_host((host.as_str(), 80))
        .await
        .map_err(|e| OnvifError::Unreachable(e.to_string()))?;
    let found = addresses.into_iter().find_map(|addr| match addr.ip() {
        std::net::IpAddr::V4(ip) => Some(ip),
        std::net::IpAddr::V6(_) => None,
    });
    found.ok_or_else(|| OnvifError::Unreachable("the camera has no IPv4 address".into()))
}

const GET_CAPABILITIES: &str =
    "<tds:GetCapabilities><tds:Category>All</tds:Category></tds:GetCapabilities>";

/// A camera's ONVIF services, found from its stored endpoint or address.
pub struct Detected {
    pub endpoint: OnvifEndpoint,
    pub services: parse::Services,
    pub address: Ipv4Addr,
    pub client: SoapClient,
}

/// Find where the camera answers ONVIF and what it offers.
pub async fn detect(cam: &CameraConfig) -> Result<Detected, OnvifError> {
    let address = camera_address(cam).await?;
    let creds = credentials(cam);
    let mut urls: Vec<String> = cam
        .onvif
        .as_ref()
        .and_then(|endpoint| onvif::pin_http_url(&endpoint.device_url, address))
        .into_iter()
        .collect();
    // Standard paths on the stored service's port first (a port typed when
    // the camera was added), then the usual ports.
    let stored_port = cam
        .onvif
        .as_ref()
        .and_then(|endpoint| url_port(&endpoint.device_url));
    for url in onvif::device_url_candidates(address, stored_port) {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    let mut client = SoapClient::new()?;
    let mut last = OnvifError::Unreachable("no ONVIF service answered".into());
    for url in urls {
        match client.call(&url, "<tds:GetSystemDateAndTime/>", None).await {
            Ok(_) | Err(OnvifError::Unauthorized) => {}
            Err(OnvifError::Disabled) => return Err(OnvifError::Disabled),
            Err(error) => {
                last = error;
                continue;
            }
        }
        client.sync_clock(&url).await;
        let reply = client.call(&url, GET_CAPABILITIES, creds.as_ref()).await?;
        let services = parse::services(&reply, address).unwrap_or_default();
        return Ok(Detected {
            endpoint: OnvifEndpoint {
                device_url: url,
                events_url: services.events_url.clone(),
                ptz_url: services.ptz_url.clone(),
                allow_password_text: false,
            },
            services,
            address,
            client,
        });
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_come_without_credentials_or_port() {
        assert_eq!(
            url_host("rtsp://admin:p@ss@192.168.1.64:554/Streaming/101").as_deref(),
            Some("192.168.1.64")
        );
        assert_eq!(
            url_host("http://cam.local/onvif").as_deref(),
            Some("cam.local")
        );
        assert_eq!(
            url_host("rtsp://[fe80::1]:554/").as_deref(),
            Some("fe80::1")
        );
        assert_eq!(url_host("nonsense"), None);
        assert_eq!(
            url_port("http://10.0.0.2:8899/onvif/device_service"),
            Some(8899)
        );
        assert_eq!(url_port("http://10.0.0.2/onvif"), None);
        assert_eq!(url_port("rtsp://u:p@[fe80::1]:554/"), Some(554));
    }

    #[test]
    fn credentials_prefer_the_fields_then_the_url() {
        let mut cam = CameraConfig::new("Cam", "rtsp://url%40user:p%3Ass@10.0.0.2/live");
        let from_url = credentials(&cam).expect("from url");
        assert_eq!(
            (from_url.username.as_str(), from_url.password.as_str()),
            ("url@user", "p:ss")
        );
        cam.username = Some("admin".into());
        cam.password_b64 = Some(STANDARD.encode("secret"));
        let from_fields = credentials(&cam).expect("from fields");
        assert_eq!(
            (from_fields.username.as_str(), from_fields.password.as_str()),
            ("admin", "secret")
        );
        assert!(credentials(&CameraConfig::new("Cam", "rtsp://10.0.0.2/live")).is_none());
    }

    #[test]
    fn storing_the_endpoint_does_not_restart_the_subscriber() {
        let mut cam = CameraConfig::new("Cam", "rtsp://10.0.0.2/live");
        cam.motion.source = nw_core::camera::MotionSource::Onvif;
        let before = fingerprint(&cam);
        cam.onvif = Some(OnvifEndpoint {
            device_url: "http://10.0.0.2/onvif/device_service".into(),
            events_url: None,
            ptz_url: None,
            allow_password_text: false,
        });
        assert_eq!(fingerprint(&cam), before);
        cam.motion.source = nw_core::camera::MotionSource::Off;
        assert_ne!(fingerprint(&cam), before);
    }

    #[test]
    fn the_cameras_own_password_text_setting_reaches_its_credentials() {
        let mut cam = CameraConfig::new("Cam", "rtsp://admin:pw@10.0.0.2/live");
        assert!(!credentials(&cam).expect("from url").allow_password_text);
        cam.onvif = Some(OnvifEndpoint {
            device_url: "http://10.0.0.2/onvif/device_service".into(),
            events_url: None,
            ptz_url: None,
            allow_password_text: true,
        });
        assert!(credentials(&cam).expect("from url").allow_password_text);
        cam.username = Some("admin".into());
        assert!(credentials(&cam).expect("from fields").allow_password_text);
    }

    #[test]
    fn the_setting_defaults_off_and_is_not_written_when_off() {
        let endpoint: OnvifEndpoint =
            serde_json::from_str(r#"{"device_url":"http://10.0.0.2/onvif/device_service"}"#)
                .expect("old config");
        assert!(!endpoint.allow_password_text);
        assert!(!serde_json::to_string(&endpoint)
            .expect("json")
            .contains("allow_password_text"));
        let on = OnvifEndpoint {
            allow_password_text: true,
            ..endpoint
        };
        assert!(serde_json::to_string(&on)
            .expect("json")
            .contains(r#""allow_password_text":true"#));
    }

    #[tokio::test]
    async fn a_found_endpoint_keeps_the_users_password_text_choice() {
        let mut cam = CameraConfig::new("Cam", "rtsp://10.0.0.2/live");
        cam.onvif = Some(OnvifEndpoint {
            device_url: "http://10.0.0.2/onvif/device_service".into(),
            events_url: None,
            ptz_url: None,
            allow_password_text: true,
        });
        let id = cam.id.clone();
        let mut config = crate::config::AppConfig::default();
        config.cameras.push(cam);
        let dir = std::env::temp_dir().join(format!("nw-onvif-keep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let state = Arc::new(RwLock::new(crate::app_state::AppState::new(
            config,
            dir.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
        )));
        store_endpoint(
            &state,
            &id,
            OnvifEndpoint {
                device_url: "http://10.0.0.2/onvif/device_service".into(),
                events_url: Some("http://10.0.0.2/onvif/events".into()),
                ptz_url: None,
                allow_password_text: false,
            },
        )
        .await;
        let stored = state.read().await.config.cameras[0].onvif.clone();
        let _ = std::fs::remove_dir_all(&dir);
        let stored = stored.expect("stored");
        assert!(stored.events_url.is_some());
        assert!(stored.allow_password_text);
    }

    #[test]
    fn percent_escapes_are_decoded_only_when_they_are_whole() {
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        assert_eq!(percent_decode("%41"), "A");
        let cam = CameraConfig::new("Cam", "rtsp://onlyuser@10.0.0.2/live");
        let creds = credentials(&cam).expect("a user without a password");
        assert_eq!(
            (creds.username.as_str(), creds.password.as_str()),
            ("onlyuser", "")
        );
        let mut cam = CameraConfig::new("Cam", "rtsp://10.0.0.2/live");
        cam.username = Some("admin".into());
        cam.password_b64 = Some("not base64!".into());
        assert_eq!(
            credentials(&cam).unwrap().password,
            "",
            "an unreadable password is empty"
        );
        cam.username = Some(String::new());
        assert!(
            credentials(&cam).is_none(),
            "an empty user falls back to the URL's"
        );
    }

    #[tokio::test]
    async fn the_address_comes_from_the_stream_url_else_the_onvif_service() {
        let cam = CameraConfig::new("Cam", "rtsp://admin:pw@192.168.7.9:554/live");
        assert_eq!(
            camera_address(&cam).await.unwrap(),
            Ipv4Addr::new(192, 168, 7, 9)
        );
        let cam = CameraConfig::new("Cam", "rtsp://localhost/live");
        assert_eq!(camera_address(&cam).await.unwrap(), Ipv4Addr::LOCALHOST);
        let mut cam = CameraConfig::new("Cam", "");
        assert!(matches!(
            camera_address(&cam).await,
            Err(OnvifError::Invalid(_))
        ));
        cam.onvif = Some(OnvifEndpoint {
            device_url: "http://10.1.2.3:8080/onvif/device_service".into(),
            events_url: None,
            ptz_url: None,
            allow_password_text: false,
        });
        assert_eq!(
            camera_address(&cam).await.unwrap(),
            Ipv4Addr::new(10, 1, 2, 3)
        );
        // An address with no IPv4 form cannot be pinned.
        let cam = CameraConfig::new("Cam", "rtsp://[::1]/live");
        assert!(matches!(
            camera_address(&cam).await,
            Err(OnvifError::Unreachable(_))
        ));
    }

    #[tokio::test]
    async fn a_camera_nothing_answers_for_is_unreachable() {
        let free = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut cam = CameraConfig::new("Cam", format!("rtsp://127.0.0.1:{free}/live"));
        cam.onvif = Some(OnvifEndpoint {
            device_url: format!("http://127.0.0.1:{free}/onvif/device_service"),
            events_url: None,
            ptz_url: None,
            allow_password_text: false,
        });
        assert!(matches!(
            detect(&cam).await,
            Err(OnvifError::Unreachable(_))
        ));
    }

    #[test]
    fn statuses_are_serialized_for_the_ui_and_start_out_connecting() {
        let events = OnvifEvents::new();
        assert!(events.status("cam").is_none());
        events.update("cam", |status| {
            status.state = SubscriptionState::Subscribed;
            status.delivery = Some(Delivery::Push);
            status
                .topics
                .insert("RuleEngine/CellMotionDetector/Motion".into());
        });
        let json = serde_json::to_value(events.status("cam").unwrap()).unwrap();
        assert_eq!(json["state"], "subscribed");
        assert_eq!(json["delivery"], "push");
        assert!(json.get("detail").is_none() && json.get("note").is_none());
        events.forget("cam");
        assert!(events.status("cam").is_none());
        assert_eq!(OnvifStatus::default().state, SubscriptionState::Connecting);
        events.kick();
    }
}
