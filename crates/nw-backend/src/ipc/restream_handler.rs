//! IPC handler for `restream.*` ([`crate::restream`]).
//!
//! Methods:
//!   restream.get    — {} → {config, urls, lan_address, status} (viewers)
//!                     `config` is the `restream` section with the stored
//!                     password as `KEPT_SECRET` (empty when none is set);
//!                     `urls` every RTSP address (the three composite views,
//!                     each camera's main and sub stream) for the advertised
//!                     host; `lan_address` the detected LAN IPv4 address;
//!                     `video_formats` the `composite.codec` values this
//!                     computer can encode.
//!   restream.update — {config: {..}} or the bare section → the same as
//!                     `restream.get` (administrators). Fields left out keep
//!                     their saved value; a password sent as `KEPT_SECRET`
//!                     keeps the stored one. Saved, then applied at once.
//!   restream.status — {} → RestreamStatus {state off|starting|running|error,
//!                     detail, bind, host, port, total_clients, streams} (viewers)
//!
//! For users who are not administrators, and users limited to some cameras,
//! [`crate::accounts::access::filter_result`] trims what these return.

use std::sync::Arc;

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::restream::composite::encoder;
use crate::restream::config::{RestreamConfig, VideoFormat};
use crate::restream::relay::{forwards, not_forwarded};
use crate::restream::{net, urls, RestreamChanges, RestreamStatus};

pub struct RestreamHandler {
    state: Arc<RwLock<AppState>>,
}

impl RestreamHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "restream.get" => self.current().await,
            "restream.status" => serde_json::to_value(self.status().await)
                .map_err(|e| RpcError::internal(e.to_string())),
            "restream.update" => self.update(params).await,
            _ => Err(RpcError::method_not_found()),
        }
    }

    async fn status(&self) -> RestreamStatus {
        status_of(&*self.state.read().await)
    }

    async fn current(&self) -> Result<Value, RpcError> {
        let (config, cameras, status, unavailable) = {
            let st = self.state.read().await;
            // Per camera: why its main and sub streams cannot be played.
            let unavailable: Vec<[Option<&str>; 2]> = st
                .config
                .cameras
                .iter()
                .map(|camera| {
                    ["main", "sub"].map(|stream| {
                        camera
                            .stream_url(stream)
                            .filter(|url| !forwards(&st.streams, camera, url))
                            .map(|url| not_forwarded(&url))
                    })
                })
                .collect();
            (
                st.config.restream.clone(),
                st.config.cameras.clone(),
                status_of(&st),
                unavailable,
            )
        };
        // The route probe and interface scan run off the async threads.
        let (lan, formats) = tokio::task::spawn_blocking(|| (net::lan_ipv4(), video_formats()))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?;
        let host = config
            .advertise_host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map_or_else(|| lan.to_string(), net::bracketed);
        let mut addresses = urls::build_urls(&host, config.port, &cameras);
        for (address, [main, sub]) in addresses.cameras.iter_mut().zip(unavailable) {
            address.main_unavailable = main.map(str::to_owned);
            address.sub_unavailable = address.sub.as_ref().and(sub).map(str::to_owned);
        }
        Ok(json!({
            "config": config.masked(),
            "urls": addresses,
            "lan_address": lan.to_string(),
            "video_formats": formats,
            "status": status,
        }))
    }

    async fn update(&self, params: &Value) -> Result<Value, RpcError> {
        let service = {
            let mut st = self.state.write().await;
            let changes = parse(&st.config.restream, params)?;
            let next = st
                .config
                .restream
                .replaced_by(changes)
                .map_err(RpcError::invalid_params)?;
            // Only a new choice is refused: other settings can still be saved
            // when a graphics driver has gone.
            let format = next.composite.codec;
            if format != st.config.restream.composite.codec && !encoder::available(format) {
                return Err(RpcError::invalid_params(encoder::none_left(format)));
            }
            let previous = std::mem::replace(&mut st.config.restream, next);
            if let Err(error) = st.save_config() {
                st.config.restream = previous;
                return Err(RpcError::internal(error.to_string()));
            }
            // Never the user name or password.
            tracing::info!(
                enabled = st.config.restream.enabled,
                port = st.config.restream.port,
                login = st.config.restream.access.require_login,
                "Restreaming settings changed"
            );
            Arc::clone(&st.restream)
        };
        service.reconfigured();
        self.current().await
    }
}

/// The video formats this computer has an encoder for.
fn video_formats() -> Vec<VideoFormat> {
    VideoFormat::ALL
        .into_iter()
        .filter(|format| encoder::available(*format))
        .collect()
}

/// The server's status, with what only the configuration knows.
fn status_of(st: &AppState) -> RestreamStatus {
    st.restream
        .status()
        .with_camera_ids(&st.config.cameras)
        .with_left_out(&st.config.cameras, &st.config.restream.composite)
}

/// `params` (`{config: {..}}` or the bare section) laid over the saved
/// settings as `restream.get` shows them: what is left out stays as saved.
fn parse(saved: &RestreamConfig, params: &Value) -> Result<RestreamChanges, RpcError> {
    let raw = params.get("config").unwrap_or(params);
    if !raw.is_object() {
        return Err(RpcError::invalid_params(
            "Invalid restreaming settings: expected an object",
        ));
    }
    let mut merged =
        serde_json::to_value(saved.masked()).map_err(|e| RpcError::internal(e.to_string()))?;
    merge(&mut merged, raw);
    serde_json::from_value(merged)
        .map_err(|e| RpcError::invalid_params(format!("Invalid restreaming settings: {e}")))
}

/// `patch` laid over `base`: objects key by key, anything else replaced.
fn merge(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(base), Value::Object(patch)) => {
            for (key, value) in patch {
                match base.get_mut(key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, patch) => *base = patch.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;
    use crate::restream::config::{password_ha1, KEPT_SECRET};

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn config_with_cameras() -> AppConfig {
        let mut config = AppConfig::default();
        let mut front =
            nw_core::camera::CameraConfig::new("Front Door", "rtsp://u:cam-pw@192.0.2.5/main");
        front.id = "cam-1".into();
        front.sub_url = Some("rtsp://u:cam-pw@192.0.2.5/sub".into());
        let mut yard = nw_core::camera::CameraConfig::new("Yard", "rtsp://192.0.2.6/main");
        yard.id = "cam-2".into();
        config.cameras = vec![front, yard];
        config
    }

    fn handler_with(config: AppConfig) -> (RestreamHandler, Arc<RwLock<AppState>>, Cleanup) {
        let path =
            std::env::temp_dir().join(format!("nw-restream-ipc-{}.json", uuid::Uuid::new_v4()));
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        (
            RestreamHandler::new(Arc::clone(&state)),
            state,
            Cleanup(path),
        )
    }

    fn handler() -> (RestreamHandler, Arc<RwLock<AppState>>, Cleanup) {
        handler_with(config_with_cameras())
    }

    #[tokio::test]
    async fn the_video_format_is_saved_when_this_computer_has_it() {
        let (handler, state, _cleanup) = handler();
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();
        assert_eq!(reply["config"]["composite"]["codec"], "auto");
        let formats = reply["video_formats"].as_array().unwrap().clone();
        for format in VideoFormat::ALL {
            let name = serde_json::to_value(format).unwrap();
            let saved = handler
                .dispatch("restream.update", &json!({"composite": {"codec": name}}))
                .await;
            let before = state.read().await.config.restream.composite.codec;
            if formats.contains(&name) {
                assert_eq!(saved.unwrap()["config"]["composite"]["codec"], name);
                assert_eq!(before, format);
            } else if format != VideoFormat::Auto {
                assert!(saved.is_err(), "{format:?} has no encoder here");
                assert_ne!(before, format);
            }
        }
        assert!(handler
            .dispatch("restream.update", &json!({"composite": {"codec": "mpeg2"}}))
            .await
            .is_err());
    }

    #[test]
    fn settings_saved_before_the_video_format_existed_are_automatic() {
        let saved: crate::restream::config::CompositeConfig =
            serde_json::from_value(json!({"width": 640, "height": 360, "fps": 5})).unwrap();
        assert_eq!(saved.codec, VideoFormat::Auto);
    }

    #[tokio::test]
    async fn get_returns_the_masked_settings_every_address_and_the_lan_address() {
        let mut config = config_with_cameras();
        config.restream.access.username = "tv".into();
        config.restream.access.password_ha1 = password_ha1("tv", "s3cret");
        config.restream.access.require_login = true;
        let ha1 = config.restream.access.password_ha1.clone();
        let (handler, _state, _cleanup) = handler_with(config);
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();

        assert_eq!(reply["config"]["enabled"], false);
        assert_eq!(reply["config"]["port"], 8554);
        assert_eq!(reply["config"]["access"]["password"], KEPT_SECRET);
        assert!(reply["config"]["access"].get("password_ha1").is_none());
        let text = reply.to_string();
        assert!(!text.contains(&ha1), "{text}");
        assert!(
            !text.contains("s3cret") && !text.contains("cam-pw"),
            "{text}"
        );

        let lan = reply["lan_address"].as_str().unwrap();
        let lan: std::net::Ipv4Addr = lan.parse().unwrap();
        let base = format!("rtsp://{lan}:8554");
        let views: Vec<&str> = reply["urls"]["views"]
            .as_array()
            .unwrap()
            .iter()
            .map(|view| view["url"].as_str().unwrap())
            .collect();
        assert_eq!(
            views,
            [
                format!("{base}/views/stitched"),
                format!("{base}/views/motion"),
                format!("{base}/views/smart"),
            ]
        );
        let cameras = reply["urls"]["cameras"].as_array().unwrap();
        assert_eq!(cameras.len(), 2);
        assert_eq!(cameras[0]["camera_id"], "cam-1");
        assert_eq!(cameras[0]["main"], format!("{base}/cameras/front-door"));
        assert_eq!(cameras[0]["sub"], format!("{base}/cameras/front-door/sub"));
        assert_eq!(cameras[1]["main"], format!("{base}/cameras/yard"));
        assert!(cameras[1]["sub"].is_null());
        assert_eq!(reply["status"]["state"], "off");
    }

    #[tokio::test]
    async fn an_advertised_host_and_port_go_into_the_addresses() {
        let mut config = config_with_cameras();
        config.restream.advertise_host = Some("nvr.local".into());
        config.restream.port = 9554;
        let (handler, _state, _cleanup) = handler_with(config);
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();
        assert_eq!(
            reply["urls"]["views"][0]["url"],
            "rtsp://nvr.local:9554/views/stitched"
        );
        assert_eq!(
            reply["urls"]["cameras"][1]["main"],
            "rtsp://nvr.local:9554/cameras/yard"
        );
        // The detected address is still reported beside it.
        assert!(reply["lan_address"]
            .as_str()
            .unwrap()
            .parse::<std::net::Ipv4Addr>()
            .is_ok());
    }

    #[tokio::test]
    async fn update_saves_to_disk_keeps_the_password_and_merges_what_is_left_out() {
        let (handler, state, cleanup) = handler();
        let saved = handler
            .dispatch(
                "restream.update",
                &json!({"config": {
                    "enabled": true, "port": 9554,
                    "access": {"require_login": true, "username": "tv", "password": "s3cret"},
                    "composite": {"fps": 15, "excluded_cameras": ["cam-2"]}
                }}),
            )
            .await
            .unwrap();
        assert_eq!(saved["config"]["enabled"], true);
        assert_eq!(saved["config"]["access"]["password"], KEPT_SECRET);
        let main = saved["urls"]["cameras"][0]["main"].as_str().unwrap();
        assert!(main.contains(":9554/cameras/front-door"), "{main}");
        let expected_ha1 = password_ha1("tv", "s3cret");
        assert_eq!(
            state.read().await.config.restream.access.password_ha1,
            expected_ha1
        );

        // On disk, read back as the recorder would at start.
        let loaded = AppConfig::load_or_default(&cleanup.0).unwrap();
        assert!(loaded.restream.enabled);
        assert_eq!(loaded.restream.port, 9554);
        assert_eq!(loaded.restream.composite.fps, 15);
        assert_eq!(loaded.restream.composite.excluded_cameras, vec!["cam-2"]);
        assert_eq!(loaded.restream.access.password_ha1, expected_ha1);
        let text = std::fs::read_to_string(&cleanup.0).unwrap();
        assert!(
            !text.contains("s3cret"),
            "the plain password is never stored"
        );

        // A toggle alone keeps every other setting, the password included.
        handler
            .dispatch("restream.update", &json!({"enabled": false}))
            .await
            .unwrap();
        let now = state.read().await.config.restream.clone();
        assert!(!now.enabled);
        assert_eq!(now.port, 9554);
        assert_eq!(now.composite.fps, 15);
        assert_eq!(now.access.password_ha1, expected_ha1);

        // Sent back as read, nothing changes.
        let read = handler.dispatch("restream.get", &json!({})).await.unwrap();
        handler
            .dispatch("restream.update", &json!({"config": read["config"]}))
            .await
            .unwrap();
        assert_eq!(state.read().await.config.restream, now);
    }

    #[tokio::test]
    async fn invalid_settings_are_refused_with_invalid_params_and_nothing_changes() {
        let (handler, state, cleanup) = handler();
        for bad in [
            json!({"port": 0}),
            json!({"port": "abc"}),
            json!({"port": 70000}),
            json!({"composite": {"fps": 0}}),
            json!({"composite": {"width": 1000}}),
            json!({"composite": {"inactivity_secs": 1}}),
            json!({"bind_address": "everywhere"}),
            json!({"advertise_host": "rtsp://nvr"}),
            json!({"access": {"require_login": true, "username": "tv"}}),
            json!("enabled"),
            json!({"config": 5}),
        ] {
            let refused = handler.dispatch("restream.update", &bad).await.unwrap_err();
            assert_eq!(refused.code, -32602, "{bad}: {refused:?}");
        }
        assert!(state.read().await.config.restream.is_default());
        assert!(!cleanup.0.exists(), "nothing saved");
        let unknown = handler
            .dispatch("restream.nope", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(unknown.code, -32601);
    }

    #[tokio::test]
    async fn a_failed_save_rolls_the_settings_back() {
        let (handler, state, _cleanup) = handler();
        // The config's folder is a file: saving cannot work.
        let blocker =
            std::env::temp_dir().join(format!("nw-restream-blocker-{}", uuid::Uuid::new_v4()));
        std::fs::write(&blocker, b"not a folder").unwrap();
        state.write().await.config_path = blocker.join("config.json");
        let failed = handler
            .dispatch("restream.update", &json!({"enabled": true, "port": 9554}))
            .await
            .unwrap_err();
        assert_eq!(failed.code, -32603, "{failed:?}");
        assert!(
            state.read().await.config.restream.is_default(),
            "rolled back"
        );
        let _ = std::fs::remove_file(blocker);
    }

    #[tokio::test]
    async fn status_has_its_shape() {
        let (handler, _state, _cleanup) = handler();
        let status = handler
            .dispatch("restream.status", &json!({}))
            .await
            .unwrap();
        assert_eq!(status["state"], "off");
        assert!(status["detail"].is_null());
        assert!(status["bind"].is_null());
        assert_eq!(status["port"], 8554);
        assert_eq!(status["total_clients"], 0);
        assert!(status["host"].is_string());
        let streams = status["streams"].as_array().unwrap();
        let paths: Vec<&str> = streams
            .iter()
            .map(|s| s["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["/views/stitched", "/views/motion", "/views/smart"]);
        for stream in streams {
            assert_eq!(stream["kind"], "view");
            assert_eq!(stream["clients"], 0);
            assert!(stream["camera_id"].is_null());
            assert!(stream["encoder"].is_null());
            assert!(stream["name"].as_str().unwrap().ends_with(" View"));
        }
        // `restream.get` carries the same status.
        let read = handler.dispatch("restream.get", &json!({})).await.unwrap();
        assert_eq!(read["status"]["streams"], status["streams"]);
    }

    #[tokio::test]
    async fn unrecorded_usb_cameras_and_cameras_left_out_are_reported() {
        let mut config = AppConfig::default();
        config.cameras = (0..38)
            .map(|i| nw_core::camera::CameraConfig::new(format!("c{i}"), "rtsp://192.0.2.7/main"))
            .collect();
        config.cameras[0].url = "/dev/video99".into();
        let (handler, _state, _cleanup) = handler_with(config);
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();
        assert_eq!(reply["status"]["cameras_left_out"], 2);
        let cameras = &reply["urls"]["cameras"];
        assert!(cameras[0]["main_unavailable"]
            .as_str()
            .unwrap()
            .contains("being recorded"));
        assert!(cameras[1]["main_unavailable"].is_null());
    }

    #[test]
    fn camera_streams_in_the_status_name_their_camera() {
        let cameras = config_with_cameras().cameras;
        let stream = |path: &str| crate::restream::StreamStatus {
            path: path.into(),
            kind: "camera",
            name: String::new(),
            camera_id: None,
            clients: 1,
            encoder: None,
            problem: None,
        };
        let status = RestreamStatus {
            state: "running",
            detail: None,
            bind: None,
            host: String::new(),
            port: 8554,
            total_clients: 3,
            cameras_left_out: 0,
            streams: vec![
                stream("/cameras/front-door/sub"),
                stream("/cameras/yard"),
                stream("/cameras/gone"),
                stream("/cameras/yard/sub"),
            ],
        }
        .with_camera_ids(&cameras);
        let ids: Vec<Option<&str>> = status
            .streams
            .iter()
            .map(|s| s.camera_id.as_deref())
            .collect();
        // A camera gone, or a sub stream it no longer has: no camera.
        assert_eq!(ids, [Some("cam-1"), Some("cam-2"), None, None]);
    }
}
