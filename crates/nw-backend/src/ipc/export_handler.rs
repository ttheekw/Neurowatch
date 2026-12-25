//! IPC handler for `export.*` methods: clip export ([`crate::export`]).
//!
//! Methods:
//!   export.start  — {camera_id, start_ms, end_ms, path?, overwrite?} → job status
//!   export.status — {job_id} → job status
//!   export.cancel — {job_id} → {cancelled}
//!   export.list   — {} → [job status], oldest first
//!   export.verify: {path} → [`crate::export::signing::Verification`]
//!   export.pack_cameras — {start_ms, end_ms, camera_ids?} → {cameras:[{id, name,
//!                         has_recordings, watermarked, onvif}]}
//!   export.pack_start  — {camera_ids, start_ms, end_ms, title?, notes?, format?,
//!                         compatibility?, burn_timestamp?, source?, path?} → pack status
//!   export.pack_status — {job_id} → pack status
//!   export.pack_cancel — {job_id} → {cancelled}
//!   export.pack_list   — {} → [pack status], oldest first
//!
//! The `export.pack_*` methods make evidence packs ([`crate::export::pack`]):
//! several cameras over one range in a signed folder or `.zip` (`format`
//! `folder` or `zip`), their clips H.264 that plays anywhere or copied as
//! recorded (`compatibility` `h264` or `original`), optionally with each
//! picture's time burned in. A pack status is
//! [`crate::export::pack::PackStatus`]. `export.verify` also checks a pack:
//! its folder, any of its files, or its `.zip`.
//!
//! `path` is where the MP4 goes (absolute; `.mp4` is added when missing);
//! left out, the clip goes to the default export folder. A job status is
//! [`crate::export::ExportStatus`]; exports started here are signed as this
//! recorder ([`crate::export::signing`]). `export.verify` checks an exported
//! file (or its manifest) on this computer.
//! A camera whose exports are watermarked ([`crate::export::watermark`]) is
//! exported with the watermark, naming the signed-in user; a request cannot
//! ask for it to be left out.

use std::path::PathBuf;
use std::sync::Arc;

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::export::pack::{self, Compatibility, PackCamera, PackFormat, PackRequest, PackSource};
use crate::export::{self, ExportError, ExportRequest};
use crate::playback::handler::PlaybackHandler;

/// Whether `path` would be written inside the default export folder (links
/// resolved; a folder that does not exist yet does not count).
fn inside_export_folder(path: &std::path::Path) -> bool {
    inside_folder(path, &export::default_export_dir())
}

fn inside_folder(path: &std::path::Path, folder: &std::path::Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let (Ok(parent), Ok(base)) = (parent.canonicalize(), folder.canonicalize()) else {
        return false;
    };
    path.is_absolute() && parent.starts_with(base)
}

pub struct ExportHandler {
    state: Arc<RwLock<AppState>>,
    /// Finds (and indexes) the recordings in a range.
    playback: PlaybackHandler,
}

impl ExportHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self {
            playback: PlaybackHandler::new(Arc::clone(&state)),
            state,
        }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "export.start" => self.start(params).await,
            "export.status" => self.status(params).await,
            "export.cancel" => self.cancel(params).await,
            "export.list" => self.list().await,
            "export.verify" => self.verify(params).await,
            "export.pack_cameras" => self.pack_cameras(params).await,
            "export.pack_start" => self.pack_start(params).await,
            "export.pack_status" => self.pack_status(params).await,
            "export.pack_cancel" => self.pack_cancel(params).await,
            "export.pack_list" => self.pack_list().await,
            _ => Err(RpcError::method_not_found()),
        }
    }

    /// A job's stored camera is authoritative; caller-supplied camera ids
    /// cannot authorize another camera's status or cancellation.
    pub(crate) async fn authorize_job(
        &self,
        session: &crate::accounts::Session,
        method: &str,
        params: &Value,
    ) -> Result<(), RpcError> {
        if matches!(method, "export.start" | "export.pack_start")
            && session.role < crate::accounts::Role::Admin
        {
            if let Some(path) = params["path"].as_str().filter(|p| !p.trim().is_empty()) {
                if !inside_export_folder(std::path::Path::new(path)) {
                    return Err(RpcError {
                        code: super::handler::NOT_ALLOWED as i32,
                        message:
                            "Only an administrator may export outside the default export folder"
                                .into(),
                        data: None,
                    });
                }
            }
        }
        // Verifying reads (and hashes) files: others than an administrator
        // only in the export folder, as for exporting.
        if method == "export.verify" && session.role < crate::accounts::Role::Admin {
            let path = params["path"].as_str().unwrap_or_default();
            if !inside_export_folder(std::path::Path::new(path)) {
                return Err(RpcError {
                    code: super::handler::NOT_ALLOWED as i32,
                    message: "Only an administrator may verify files outside the default export \
                              folder"
                        .into(),
                    data: None,
                });
            }
        }
        if session.cameras.is_empty()
            || !matches!(
                method,
                "export.status" | "export.cancel" | "export.pack_status" | "export.pack_cancel"
            )
        {
            return Ok(());
        }
        let id = job_id(params)?;
        let exports = Arc::clone(&self.state.read().await.exports);
        // A pack's stored cameras: every one of them must be the user's.
        if method.starts_with("export.pack_") {
            let hidden = exports
                .pack_status(id)
                .is_some_and(|job| job.camera_ids.iter().any(|camera| !session.sees(camera)));
            if hidden {
                return Err(RpcError {
                    code: super::handler::NOT_ALLOWED as i32,
                    message: "You may not access this evidence pack".into(),
                    data: None,
                });
            }
            return Ok(());
        }
        if exports
            .status(id)
            .is_some_and(|job| !session.sees(&job.camera_id))
        {
            return Err(RpcError {
                code: super::handler::NOT_ALLOWED as i32,
                message: "You may not access this camera's exports".into(),
                data: None,
            });
        }
        Ok(())
    }

    async fn start(&self, params: &Value) -> Result<Value, RpcError> {
        let camera_id = params["camera_id"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'camera_id'"))?;
        let start_ms = params["start_ms"]
            .as_i64()
            .ok_or_else(|| RpcError::invalid_params("Missing 'start_ms'"))?;
        let end_ms = params["end_ms"]
            .as_i64()
            .ok_or_else(|| RpcError::invalid_params("Missing 'end_ms'"))?;
        let output = match &params["path"] {
            Value::Null => None,
            Value::String(path) if path.trim().is_empty() => None,
            Value::String(path) => Some(PathBuf::from(path)),
            _ => return Err(RpcError::invalid_params("'path' must be a string")),
        };
        let overwrite = params["overwrite"].as_bool().unwrap_or(false);
        let timelapse: Option<export::TimelapseOptions> = params
            .get("timelapse")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|e| RpcError::invalid_params(format!("Invalid timelapse options: {e}")))?;
        if let Some(options) = timelapse {
            options.validate(start_ms, end_ms).map_err(rpc_error)?;
        } else {
            export::validate_range(start_ms, end_ms).map_err(rpc_error)?;
        }

        let (camera_name, recorder_name, watermark, exports) = {
            let st = self.state.read().await;
            let camera = st
                .config
                .cameras
                .iter()
                .find(|c| c.id == camera_id)
                .ok_or_else(|| RpcError::invalid_params(format!("Unknown camera '{camera_id}'")))?;
            let watermark = export::watermark::for_camera(
                &st.config,
                camera_id,
                &export::watermark::user_of(params),
                crate::events::now_ms(),
                export::watermark::Made::Export,
            );
            (
                camera.name.clone(),
                st.config.site_name.clone(),
                watermark,
                Arc::clone(&st.exports),
            )
        };
        let segments = self
            .playback
            .segments_between(camera_id, start_ms, end_ms)
            .await
            .map_err(RpcError::internal)?;
        let request = ExportRequest {
            camera_id: camera_id.to_owned(),
            camera_name,
            start_ms,
            end_ms,
            output,
            overwrite,
            sign_as: Some(recorder_name),
            watermark,
        };
        // Checking the destination touches the disk.
        let status = tokio::task::spawn_blocking(move || match timelapse {
            Some(options) => exports.start_timelapse(&request, segments, options),
            None => exports.start(&request, segments),
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?
        .map_err(rpc_error)?;
        serde_json::to_value(status).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn status(&self, params: &Value) -> Result<Value, RpcError> {
        let job_id = job_id(params)?;
        let exports = Arc::clone(&self.state.read().await.exports);
        let status = exports
            .status(job_id)
            .ok_or_else(|| RpcError::invalid_params(format!("Unknown export '{job_id}'")))?;
        serde_json::to_value(status).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn cancel(&self, params: &Value) -> Result<Value, RpcError> {
        let job_id = job_id(params)?;
        let exports = Arc::clone(&self.state.read().await.exports);
        Ok(json!({ "cancelled": exports.cancel(job_id) }))
    }

    async fn verify(&self, params: &Value) -> Result<Value, RpcError> {
        let path = params["path"]
            .as_str()
            .filter(|path| !path.trim().is_empty())
            .ok_or_else(|| RpcError::invalid_params("Missing 'path'"))?;
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(RpcError::invalid_params("'path' must be a full path"));
        }
        let exports = Arc::clone(&self.state.read().await.exports);
        // Hashing a clip reads all of it.
        let result = tokio::task::spawn_blocking(move || exports.verify(&path))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?;
        serde_json::to_value(result).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn list(&self) -> Result<Value, RpcError> {
        let exports = Arc::clone(&self.state.read().await.exports);
        serde_json::to_value(exports.list()).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// The cameras a pack over a range can hold: each with whether it has
    /// recordings there, is watermarked, and has ONVIF (its clock can be
    /// checked). A camera-limited user's request names their cameras
    /// ([`crate::accounts::access::check_cameras`]).
    async fn pack_cameras(&self, params: &Value) -> Result<Value, RpcError> {
        let (start_ms, end_ms) = range(params)?;
        let wanted = optional_ids(params)?;
        let cameras: Vec<(String, String, bool, bool)> = {
            let st = self.state.read().await;
            st.config
                .cameras
                .iter()
                .filter(|camera| wanted.as_ref().is_none_or(|ids| ids.contains(&camera.id)))
                .take(MAX_LISTED_CAMERAS)
                .map(|camera| {
                    let watermarked = export::watermark::for_camera(
                        &st.config,
                        &camera.id,
                        export::watermark::LOCAL_USER,
                        0,
                        export::watermark::Made::Export,
                    )
                    .is_some();
                    (
                        camera.id.clone(),
                        camera.name.clone(),
                        watermarked,
                        camera.onvif.is_some(),
                    )
                })
                .collect()
        };
        let mut listed = Vec::with_capacity(cameras.len());
        for (id, name, watermarked, onvif) in cameras {
            let has_recordings = !self
                .playback
                .segments_between(&id, start_ms, end_ms)
                .await
                .map_err(RpcError::internal)?
                .is_empty();
            listed.push(json!({
                "id": id,
                "name": name,
                "has_recordings": has_recordings,
                "watermarked": watermarked,
                "onvif": onvif,
            }));
        }
        Ok(json!({ "cameras": listed }))
    }

    async fn pack_start(&self, params: &Value) -> Result<Value, RpcError> {
        let ids = optional_ids(params)?
            .filter(|ids| !ids.is_empty())
            .ok_or_else(|| RpcError::invalid_params("Missing 'camera_ids'"))?;
        if ids.len() > pack::MAX_PACK_CAMERAS {
            return Err(RpcError::invalid_params(format!(
                "Choose 1 to {} cameras for an evidence pack",
                pack::MAX_PACK_CAMERAS
            )));
        }
        let (start_ms, end_ms) = range(params)?;
        let text = |key: &str| -> Result<String, RpcError> {
            match &params[key] {
                Value::Null => Ok(String::new()),
                Value::String(text) => Ok(text.clone()),
                _ => Err(RpcError::invalid_params(format!("'{key}' must be text"))),
            }
        };
        let (title, notes) = (text("title")?, text("notes")?);
        let format = match params["format"].as_str() {
            None | Some("folder") => PackFormat::Folder,
            Some("zip") => PackFormat::Zip,
            Some(_) => return Err(RpcError::invalid_params("'format' must be folder or zip")),
        };
        let compatibility = match params["compatibility"].as_str() {
            None | Some("h264") => Compatibility::H264,
            Some("original") => Compatibility::Original,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "'compatibility' must be h264 or original",
                ))
            }
        };
        let burn_timestamp = match &params["burn_timestamp"] {
            Value::Null => false,
            Value::Bool(burn) => *burn,
            _ => {
                return Err(RpcError::invalid_params(
                    "'burn_timestamp' must be true or false",
                ))
            }
        };
        let source = match &params["source"] {
            Value::Null => PackSource {
                kind: "custom".into(),
                event_ids: Vec::new(),
            },
            Value::Object(source) => PackSource {
                kind: source
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("custom")
                    .to_owned(),
                event_ids: source
                    .get("event_ids")
                    .and_then(Value::as_array)
                    .map(|ids| ids.iter().filter_map(Value::as_i64).take(64).collect())
                    .unwrap_or_default(),
            },
            _ => return Err(RpcError::invalid_params("'source' must be an object")),
        };
        let output = match &params["path"] {
            Value::Null => None,
            Value::String(path) if path.trim().is_empty() => None,
            Value::String(path) => Some(PathBuf::from(path)),
            _ => return Err(RpcError::invalid_params("'path' must be a string")),
        };
        let user = export::watermark::user_of(params);

        let (configured, recorder_name, exports, events_hub, db) = {
            let st = self.state.read().await;
            let mut configured = Vec::with_capacity(ids.len());
            for id in &ids {
                let camera = st
                    .config
                    .cameras
                    .iter()
                    .find(|c| &c.id == id)
                    .ok_or_else(|| RpcError::invalid_params(format!("Unknown camera '{id}'")))?;
                let watermark = export::watermark::for_camera(
                    &st.config,
                    id,
                    &user,
                    crate::events::now_ms(),
                    export::watermark::Made::Export,
                );
                configured.push((
                    camera.id.clone(),
                    camera.name.clone(),
                    watermark,
                    camera.onvif.as_ref().map(|onvif| onvif.device_url.clone()),
                ));
            }
            (
                configured,
                st.config.site_name.clone(),
                Arc::clone(&st.exports),
                Arc::clone(&st.events),
                Arc::clone(&st.db),
            )
        };
        let mut cameras = Vec::with_capacity(configured.len());
        let mut onvif = Vec::new();
        for (id, name, watermark, device_url) in configured {
            let segments = self
                .playback
                .segments_between(&id, start_ms, end_ms)
                .await
                .map_err(RpcError::internal)?;
            if let Some(url) = &device_url {
                onvif.push((id.clone(), url.clone()));
            }
            cameras.push(PackCamera {
                id,
                name,
                segments,
                watermark,
                has_onvif: device_url.is_some(),
            });
        }
        // The events of the range: the newest changes stored first.
        let _ = events_hub.flush_async().await;
        let filter = crate::events::store::Filter {
            cameras: ids.clone(),
            from_ms: Some(start_ms),
            to_ms: Some(end_ms),
            limit: pack::MAX_EVENTS + 1,
            ..Default::default()
        };
        let mut events = tokio::task::spawn_blocking(move || {
            db.lock()
                .ok()
                .and_then(|conn| crate::events::store::list(&conn, &filter).ok())
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default();
        let events_truncated = events.len() > pack::MAX_EVENTS as usize;
        events.truncate(pack::MAX_EVENTS as usize);

        let clocks = pack::clock::ClockResults::default();
        let request = PackRequest {
            cameras,
            start_ms,
            end_ms,
            title,
            notes,
            format,
            compatibility,
            burn_timestamp,
            source,
            output,
            recorder_name,
            exported_by: user,
            events,
            events_truncated,
            clocks: Arc::clone(&clocks),
        };
        request.validate().map_err(rpc_error)?;
        // Checking the destination touches the disk.
        let status = tokio::task::spawn_blocking(move || exports.start_pack(request))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?
            .map_err(rpc_error)?;
        // The cameras' clocks, while the clips are made: best effort, read
        // only, a few seconds at most.
        if !onvif.is_empty() {
            tokio::spawn(pack::clock::check_all(onvif, clocks));
        }
        serde_json::to_value(status).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn pack_status(&self, params: &Value) -> Result<Value, RpcError> {
        let job_id = job_id(params)?;
        let exports = Arc::clone(&self.state.read().await.exports);
        let status = exports
            .pack_status(job_id)
            .ok_or_else(|| RpcError::invalid_params(format!("Unknown evidence pack '{job_id}'")))?;
        serde_json::to_value(status).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn pack_cancel(&self, params: &Value) -> Result<Value, RpcError> {
        let job_id = job_id(params)?;
        let exports = Arc::clone(&self.state.read().await.exports);
        Ok(json!({ "cancelled": exports.pack_cancel(job_id) }))
    }

    async fn pack_list(&self) -> Result<Value, RpcError> {
        let exports = Arc::clone(&self.state.read().await.exports);
        serde_json::to_value(exports.pack_list()).map_err(|e| RpcError::internal(e.to_string()))
    }
}

/// Most cameras `export.pack_cameras` lists.
const MAX_LISTED_CAMERAS: usize = 256;

/// `start_ms` and `end_ms`, checked as an export range.
fn range(params: &Value) -> Result<(i64, i64), RpcError> {
    let start_ms = params["start_ms"]
        .as_i64()
        .ok_or_else(|| RpcError::invalid_params("Missing 'start_ms'"))?;
    let end_ms = params["end_ms"]
        .as_i64()
        .ok_or_else(|| RpcError::invalid_params("Missing 'end_ms'"))?;
    export::validate_range(start_ms, end_ms).map_err(rpc_error)?;
    Ok((start_ms, end_ms))
}

/// `camera_ids`, when given: a list of camera ids.
fn optional_ids(params: &Value) -> Result<Option<Vec<String>>, RpcError> {
    match &params["camera_ids"] {
        Value::Null => Ok(None),
        Value::Array(ids) => ids
            .iter()
            .map(|id| {
                id.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| RpcError::invalid_params("'camera_ids' must be camera ids"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err(RpcError::invalid_params("'camera_ids' must be a list")),
    }
}

fn job_id(params: &Value) -> Result<&str, RpcError> {
    params["job_id"]
        .as_str()
        .ok_or_else(|| RpcError::invalid_params("Missing 'job_id'"))
}

fn rpc_error(error: ExportError) -> RpcError {
    if error.is_request_error() {
        RpcError::invalid_params(error.to_string())
    } else {
        RpcError::internal(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;

    fn handler() -> (ExportHandler, Arc<RwLock<AppState>>) {
        let mut config = AppConfig::default();
        let mut camera = nw_core::camera::CameraConfig::new("Front", "rtsp://example.invalid/s");
        camera.id = "cam".into();
        config.cameras.push(camera);
        config.recording.storage_path = std::env::temp_dir()
            .join(format!("nw-export-ipc-{}", uuid::Uuid::new_v4().simple()))
            .to_string_lossy()
            .into_owned();
        let mut app = AppState::new(
            config,
            std::env::temp_dir().join("nw-export-ipc.json"),
            HwAccelKind::Software,
        );
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::apply_migrations(&conn).unwrap();
        app.db = Arc::new(std::sync::Mutex::new(conn));
        let state = Arc::new(RwLock::new(app));
        (ExportHandler::new(Arc::clone(&state)), state)
    }

    async fn error_of(handler: &ExportHandler, method: &str, params: Value) -> (i32, String) {
        let error = handler.dispatch(method, &params).await.unwrap_err();
        (error.code, error.message)
    }

    #[tokio::test]
    async fn requests_are_checked_before_anything_runs() {
        let (handler, _state) = handler();
        let cases = [
            ("export.start", json!({}), "Missing 'camera_id'"),
            (
                "export.start",
                json!({"camera_id": "cam", "start_ms": 5, "end_ms": 5}),
                "later than its start",
            ),
            (
                "export.start",
                json!({"camera_id": "nope", "start_ms": 0, "end_ms": 5}),
                "Unknown camera",
            ),
            (
                "export.start",
                json!({"camera_id": "cam", "start_ms": 0, "end_ms": 5, "path": 3}),
                "'path' must be a string",
            ),
            (
                "export.start",
                json!({"camera_id": "cam", "start_ms": 0, "end_ms": 5}),
                "No recordings",
            ),
            (
                "export.start",
                json!({"camera_id":"cam", "start_ms":0, "end_ms":1000,
                "timelapse":{"interval_sec":0,"fps":25}}),
                "Timelapse interval",
            ),
            (
                "export.start",
                json!({"camera_id":"nope", "start_ms":0, "end_ms":172800000,
                "timelapse":{"interval_sec":10,"fps":25}}),
                "Unknown camera",
            ),
            ("export.status", json!({}), "Missing 'job_id'"),
            ("export.status", json!({"job_id": "x"}), "Unknown export"),
        ];
        for (method, params, message) in cases {
            let (code, text) = error_of(&handler, method, params).await;
            assert_eq!(code, -32602, "{method}: {text}");
            assert!(text.contains(message), "{method}: {text}");
        }
        assert_eq!(
            handler
                .dispatch("export.cancel", &json!({"job_id": "x"}))
                .await
                .unwrap(),
            json!({"cancelled": false})
        );
        assert_eq!(
            handler.dispatch("export.list", &json!({})).await.unwrap(),
            json!([])
        );
        assert_eq!(
            handler
                .dispatch("export.nope", &json!({}))
                .await
                .unwrap_err()
                .code,
            -32601
        );
    }

    #[tokio::test]
    async fn pack_requests_are_checked_before_anything_runs() {
        let (handler, _state) = handler();
        let range = |extra: Value| {
            let mut params = json!({"camera_ids": ["cam"], "start_ms": 0, "end_ms": 5_000});
            for (key, value) in extra.as_object().unwrap() {
                params[key] = value.clone();
            }
            params
        };
        let cases = [
            (
                "export.pack_start",
                json!({"start_ms": 0, "end_ms": 5}),
                "Missing 'camera_ids'",
            ),
            (
                "export.pack_start",
                json!({"camera_ids": [], "start_ms": 0, "end_ms": 5}),
                "Missing 'camera_ids'",
            ),
            (
                "export.pack_start",
                json!({"camera_ids": [1], "start_ms": 0, "end_ms": 5}),
                "camera ids",
            ),
            (
                "export.pack_start",
                range(json!({"end_ms": 0})),
                "later than its start",
            ),
            (
                "export.pack_start",
                range(json!({"camera_ids": ["nope"]})),
                "Unknown camera",
            ),
            (
                "export.pack_start",
                range(json!({"format": "rar"})),
                "'format'",
            ),
            (
                "export.pack_start",
                range(json!({"compatibility": "vp9"})),
                "'compatibility'",
            ),
            (
                "export.pack_start",
                range(json!({"burn_timestamp": "yes"})),
                "'burn_timestamp'",
            ),
            (
                "export.pack_start",
                range(json!({"title": 5})),
                "'title' must be text",
            ),
            (
                "export.pack_start",
                range(json!({"path": 3})),
                "'path' must be a string",
            ),
            (
                "export.pack_start",
                range(json!({"source": {"kind": "other"}})),
                "source",
            ),
            ("export.pack_start", range(json!({})), "No recordings"),
            (
                "export.pack_cameras",
                json!({"start_ms": 5, "end_ms": 5}),
                "later than its start",
            ),
            ("export.pack_status", json!({}), "Missing 'job_id'"),
            (
                "export.pack_status",
                json!({"job_id": "x"}),
                "Unknown evidence pack",
            ),
        ];
        for (method, params, message) in cases {
            let (code, text) = error_of(&handler, method, params.clone()).await;
            assert_eq!(code, -32602, "{method} {params}: {text}");
            assert!(text.contains(message), "{method} {params}: {text}");
        }
        let many: Vec<String> = (0..17).map(|n| n.to_string()).collect();
        let (_, text) = error_of(
            &handler,
            "export.pack_start",
            range(json!({"camera_ids": many})),
        )
        .await;
        assert!(text.contains("1 to 16"), "{text}");
        assert_eq!(
            handler
                .dispatch("export.pack_cancel", &json!({"job_id": "x"}))
                .await
                .unwrap(),
            json!({"cancelled": false})
        );
        assert_eq!(
            handler
                .dispatch("export.pack_list", &json!({}))
                .await
                .unwrap(),
            json!([])
        );
        let listed = handler
            .dispatch(
                "export.pack_cameras",
                &json!({"start_ms": 0, "end_ms": 5_000}),
            )
            .await
            .unwrap();
        assert_eq!(
            listed,
            json!({"cameras": [{"id": "cam", "name": "Front", "has_recordings": false,
                "watermarked": false, "onvif": false}]})
        );
        let none = handler
            .dispatch(
                "export.pack_cameras",
                &json!({"start_ms": 0, "end_ms": 5_000, "camera_ids": ["other"]}),
            )
            .await
            .unwrap();
        assert_eq!(none, json!({"cameras": []}));
    }

    #[tokio::test]
    async fn a_limited_user_reaches_only_packs_of_their_cameras_and_the_default_folder() {
        let (handler, _state) = handler();
        let session = crate::accounts::Session {
            username: "ana".into(),
            role: crate::accounts::Role::Operator,
            cameras: vec!["cam".into()],
        };
        let outside = std::env::temp_dir()
            .join("nw-not-the-export-folder")
            .join("Pack");
        let refused = handler
            .authorize_job(
                &session,
                "export.pack_start",
                &json!({"path": outside.to_string_lossy()}),
            )
            .await
            .unwrap_err();
        assert!(
            refused.message.contains("administrator"),
            "{}",
            refused.message
        );
        assert!(handler
            .authorize_job(&session, "export.pack_start", &json!({}))
            .await
            .is_ok());
        // Unknown packs are left to the method (which says so).
        assert!(handler
            .authorize_job(&session, "export.pack_status", &json!({"job_id": "x"}))
            .await
            .is_ok());
    }

    #[test]
    fn only_a_file_directly_in_the_export_folder_counts() {
        let root =
            std::env::temp_dir().join(format!("nw-export-in-{}", uuid::Uuid::new_v4().simple()));
        let folder = root.join("exports");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(inside_folder(&folder.join("a.mp4"), &folder));
        assert!(inside_folder(&folder.join("../exports/a.mp4"), &folder));
        assert!(!inside_folder(&root.join("a.mp4"), &folder));
        assert!(!inside_folder(&folder.join("../a.mp4"), &folder));
        assert!(!inside_folder(std::path::Path::new("a.mp4"), &folder));
        assert!(!inside_folder(&folder.join("missing/a.mp4"), &folder));
        let _ = std::fs::remove_dir_all(&root);
    }
}
