//! IPC handler for `picture_health.*` ([`crate::picture_health`]).
//!
//! Methods (`status` for viewers, `check_now` for operators, the rest for
//! administrators; a camera-limited user sees only their cameras, see
//! [`crate::accounts::access`]):
//!   picture_health.status:        {camera_id?, pictures?: bool} →
//!                                 {settings, cameras: {id: CameraPictureHealth}};
//!                                 with `camera_id` and `pictures`, that camera
//!                                 also has `reference_jpeg` and `current_jpeg`
//!                                 (base64, each at most 128 KiB) when there are
//!                                 such pictures
//!   picture_health.check_now:     {camera_id} → {queued, reason?}; at most once
//!                                 every 30 s per camera
//!   picture_health.set_reference: {camera_id} → {queued, reason?}
//!                                 ("This view is correct")
//!   picture_health.configure:     {enabled?, interval_minutes?, sensitivity?,
//!                                 auto_reference?, camera_id?, camera_enabled?}
//!                                 → {settings}
//!
//! Nothing here waits for a camera: requests are queued for the worker,
//! status is read from memory, pictures from small files off the async
//! threads.

use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use nw_core::camera::{CameraConfig, CameraId};
use nw_core::ipc::RpcError;
use nw_core::json::ValueExt;
use nw_core::picture_health::Sensitivity;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::picture_health::{PictureHealth, Queued, Request};

pub struct PictureHealthHandler {
    state: Arc<RwLock<AppState>>,
}

impl PictureHealthHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let (service, cameras) = {
            let st = self.state.read().await;
            let cameras: Vec<CameraId> = st.config.cameras.iter().map(|c| c.id.clone()).collect();
            (Arc::clone(&st.picture_health), cameras)
        };
        service.ensure_loaded().await;
        match method {
            "picture_health.status" => {
                // One camera's masks as they are now decide what may be shown.
                let asked = match params.at("camera_id").as_str() {
                    Some(id) => {
                        let st = self.state.read().await;
                        st.config.cameras.iter().find(|c| c.id == id).cloned()
                    }
                    None => None,
                };
                status(&service, &cameras, asked.as_ref(), params).await
            }
            "picture_health.check_now" => {
                let id = camera(&cameras, params)?;
                if !service.settings().checks(&id) {
                    return Ok(json!({
                        "queued": false,
                        "reason": if service.settings().enabled {
                            "Picture checks are off for this camera"
                        } else {
                            crate::picture_health::TURNED_OFF
                        },
                    }));
                }
                Ok(queued(service.request(Request::CheckNow(id))))
            }
            "picture_health.set_reference" => {
                let id = camera(&cameras, params)?;
                Ok(queued(service.request(Request::SetReference(id))))
            }
            "picture_health.configure" => configure(&service, &cameras, params).await,
            _ => Err(RpcError::method_not_found()),
        }
    }
}

/// The configured camera `params` names.
fn camera(cameras: &[CameraId], params: &Value) -> Result<CameraId, RpcError> {
    let id = params
        .at("camera_id")
        .as_str()
        .ok_or_else(|| RpcError::invalid_params("Missing 'camera_id'"))?;
    cameras
        .iter()
        .find(|c| c.as_str() == id)
        .cloned()
        .ok_or_else(|| RpcError::invalid_params("Camera not found"))
}

fn queued(result: Queued) -> Value {
    match result {
        Queued::Yes => json!({ "queued": true }),
        Queued::No(reason) => json!({ "queued": false, "reason": reason }),
    }
}

async fn status(
    service: &PictureHealth,
    cameras: &[CameraId],
    asked: Option<&CameraConfig>,
    params: &Value,
) -> Result<Value, RpcError> {
    let one = match params.at("camera_id") {
        Value::Null => None,
        _ => Some(camera(cameras, params)?),
    };
    let pictures = params.at("pictures").as_bool().unwrap_or(false);
    let ids: Vec<CameraId> = match &one {
        Some(id) => vec![id.clone()],
        None => cameras.to_vec(),
    };
    let mut out = serde_json::Map::new();
    for (id, health) in service.status(&ids) {
        let mut value =
            serde_json::to_value(&health).map_err(|e| RpcError::internal(e.to_string()))?;
        if let Some(camera) = asked.filter(|_| pictures) {
            let (reference, current) = service.pictures(camera).await;
            if let Some(fields) = value.as_object_mut() {
                if let Some(jpeg) = reference {
                    fields.insert("reference_jpeg".into(), json!(STANDARD.encode(jpeg)));
                }
                if let Some(jpeg) = current {
                    fields.insert("current_jpeg".into(), json!(STANDARD.encode(jpeg)));
                }
            }
        }
        out.insert(id, value);
    }
    Ok(json!({ "settings": service.settings(), "cameras": out }))
}

fn optional_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.at(key) {
        Value::Null => Ok(None),
        Value::Bool(value) => Ok(Some(*value)),
        _ => Err(RpcError::invalid_params(format!(
            "'{key}' must be true or false"
        ))),
    }
}

async fn configure(
    service: &PictureHealth,
    cameras: &[CameraId],
    params: &Value,
) -> Result<Value, RpcError> {
    let enabled = optional_bool(params, "enabled")?;
    let auto_reference = optional_bool(params, "auto_reference")?;
    let interval = match params.at("interval_minutes") {
        Value::Null => None,
        value => Some(
            value
                .as_u64()
                .map(|minutes| u32::try_from(minutes).unwrap_or(u32::MAX))
                .ok_or_else(|| {
                    RpcError::invalid_params("'interval_minutes' must be a whole number")
                })?,
        ),
    };
    let sensitivity = match params.at("sensitivity") {
        Value::Null => None,
        value => Some(value.as_str().and_then(Sensitivity::parse).ok_or_else(|| {
            RpcError::invalid_params("'sensitivity' must be low, normal or high")
        })?),
    };
    let camera_enabled = optional_bool(params, "camera_enabled")?;
    let camera_change = match camera_enabled {
        Some(on) => Some((camera(cameras, params)?, on)),
        None => None,
    };
    let settings = service
        .configure(|settings| {
            if let Some(enabled) = enabled {
                settings.enabled = enabled;
            }
            if let Some(auto_reference) = auto_reference {
                settings.auto_reference = auto_reference;
            }
            if let Some(minutes) = interval {
                settings.interval_minutes = minutes;
            }
            if let Some(sensitivity) = sensitivity {
                settings.sensitivity = sensitivity;
            }
            if let Some((id, on)) = &camera_change {
                settings.set_camera(id, *on);
            }
        })
        .await
        .map_err(RpcError::internal)?;
    Ok(json!({ "settings": settings }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::picture_health::store::tests::temp_root;

    async fn handler(name: &str) -> (PictureHealthHandler, Arc<PictureHealth>, std::path::PathBuf) {
        let root = temp_root(name);
        let mut config = AppConfig::default();
        for id in ["cam-1", "cam-2"] {
            let mut camera = nw_core::camera::CameraConfig::new(id, "rtsp://127.0.0.1:9/live");
            camera.id = id.into();
            config.cameras.push(camera);
        }
        let mut state = AppState::with_database(
            config,
            root.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        );
        let service = Arc::new(PictureHealth::new(root.join("ph")));
        state.picture_health = Arc::clone(&service);
        service.configure(|s| s.enabled = true).await.unwrap();
        (
            PictureHealthHandler::new(Arc::new(RwLock::new(state))),
            service,
            root,
        )
    }

    fn jpeg() -> Vec<u8> {
        let image = image::RgbImage::from_pixel(32, 18, image::Rgb([90, 30, 200]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 85)
            .encode_image(&image)
            .unwrap();
        bytes
    }

    #[tokio::test]
    async fn status_lists_every_camera_and_one_with_its_pictures() {
        let (handler, service, root) = handler("status").await;
        let all = handler
            .dispatch("picture_health.status", &json!({}))
            .await
            .unwrap();
        let cameras = all["cameras"].as_object().unwrap();
        assert_eq!(cameras.len(), 2);
        assert_eq!(cameras["cam-1"]["status"], "no_reference");
        assert_eq!(all["settings"]["interval_minutes"], 20);
        assert!(cameras["cam-1"].get("reference_jpeg").is_none());
        service.store().save_latest("cam-1", "", &jpeg()).unwrap();
        let meta = crate::picture_health::store::ReferenceMeta {
            version: crate::picture_health::store::VERSION,
            camera_id: "cam-1".into(),
            ..Default::default()
        };
        service.store().save_reference(&meta, &jpeg()).unwrap();
        let one = handler
            .dispatch(
                "picture_health.status",
                &json!({"camera_id": "cam-1", "pictures": true}),
            )
            .await
            .unwrap();
        let cameras = one["cameras"].as_object().unwrap();
        assert_eq!(cameras.len(), 1);
        let encoded = cameras["cam-1"]["reference_jpeg"].as_str().unwrap();
        assert_eq!(STANDARD.decode(encoded).unwrap(), jpeg());
        assert!(cameras["cam-1"]["current_jpeg"].is_string());
        // Without `pictures`, none.
        let plain = handler
            .dispatch("picture_health.status", &json!({"camera_id": "cam-1"}))
            .await
            .unwrap();
        assert!(plain["cameras"]["cam-1"].get("reference_jpeg").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn an_unknown_camera_is_invalid() {
        let (handler, _, root) = handler("unknown").await;
        for method in [
            "picture_health.status",
            "picture_health.check_now",
            "picture_health.set_reference",
        ] {
            let error = handler
                .dispatch(method, &json!({"camera_id": "nope"}))
                .await
                .unwrap_err();
            assert_eq!(error.code, RpcError::invalid_params("").code, "{method}");
        }
        let error = handler
            .dispatch("picture_health.check_now", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.code, RpcError::invalid_params("").code);
        assert!(handler
            .dispatch("picture_health.nope", &json!({}))
            .await
            .is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn check_now_and_set_reference_are_queued() {
        let (handler, service, root) = handler("queue").await;
        let reply = handler
            .dispatch("picture_health.check_now", &json!({"camera_id": "cam-1"}))
            .await
            .unwrap();
        assert_eq!(reply, json!({"queued": true}));
        let again = handler
            .dispatch("picture_health.check_now", &json!({"camera_id": "cam-1"}))
            .await
            .unwrap();
        assert_eq!(again["queued"], false);
        assert!(again["reason"].is_string());
        let status = handler
            .dispatch("picture_health.status", &json!({"camera_id": "cam-1"}))
            .await
            .unwrap();
        assert_eq!(status["cameras"]["cam-1"]["status"], "checking");
        let reply = handler
            .dispatch(
                "picture_health.set_reference",
                &json!({"camera_id": "cam-2"}),
            )
            .await
            .unwrap();
        assert_eq!(reply, json!({"queued": true}));
        let mut inbox = service.take_inbox().unwrap();
        assert_eq!(inbox.try_recv().unwrap(), Request::CheckNow("cam-1".into()));
        assert_eq!(
            inbox.try_recv().unwrap(),
            Request::SetReference("cam-2".into())
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn configure_clamps_validates_and_persists() {
        let (handler, service, root) = handler("configure").await;
        let reply = handler
            .dispatch(
                "picture_health.configure",
                &json!({"interval_minutes": 1, "sensitivity": "high", "auto_reference": false,
                        "camera_id": "cam-2", "camera_enabled": false}),
            )
            .await
            .unwrap();
        let settings = &reply["settings"];
        assert_eq!(settings["interval_minutes"], 5);
        assert_eq!(settings["sensitivity"], "high");
        assert_eq!(settings["auto_reference"], false);
        assert_eq!(settings["disabled_cameras"], json!(["cam-2"]));
        // Saved in its own file, read again by a new service.
        let again = PictureHealth::new(service.store().root().to_path_buf());
        again.ensure_loaded().await;
        assert_eq!(again.settings().interval_minutes, 5);
        assert!(!again.settings().checks("cam-2"));
        // A disabled camera is not checked on request.
        let reply = handler
            .dispatch("picture_health.check_now", &json!({"camera_id": "cam-2"}))
            .await
            .unwrap();
        assert_eq!(reply["queued"], false);
        let status = handler
            .dispatch("picture_health.status", &json!({}))
            .await
            .unwrap();
        assert_eq!(status["cameras"]["cam-2"]["status"], "disabled");
        for bad in [
            json!({"sensitivity": "extreme"}),
            json!({"enabled": "yes"}),
            json!({"interval_minutes": -3}),
            json!({"camera_enabled": true}),
            json!({"camera_id": "nope", "camera_enabled": true}),
        ] {
            assert!(
                handler
                    .dispatch("picture_health.configure", &bad)
                    .await
                    .is_err(),
                "{bad}"
            );
        }
        // The recorder's own configuration was not touched.
        assert!(!root.join("config.json").exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
