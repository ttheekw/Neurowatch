//! IPC handler for `storage.*`: the drives a recording location can be put on.
//!
//! The desktop Settings dialog and the web portal (headless nodes, through
//! `remote_config`) both pick a drive from this scan; recordings then go to
//! `<drive>/nw-storage`. `storage.select` never takes a path.
//! `storage.use_folder` takes an existing folder on a drive of the same kinds,
//! for `neurowatch storage set` on the recorder itself; the web portal cannot
//! call it.
//!
//! Several recording drives (`crate::recording::pool`): `storage.add` adds a
//! drive from the scan (`storage.add_folder` a folder, on the recorder
//! itself only), `storage.remove` stops recording to one (its recordings
//! stay where they are). `storage.list` reports every drive in use with its
//! state and the cameras writing there (`pool`).
//!
//! `storage.retention_forecast` reads the retention forecast the background
//! task keeps (how many days are kept and will be, and why).

use std::sync::Arc;

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::{expand_user_path, AppState};
use crate::storage_drives;

pub struct StorageHandler {
    state: Arc<RwLock<AppState>>,
}

impl StorageHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "storage.list" => self.list(params).await,
            "storage.select" => self.select(params).await,
            "storage.use_folder" => self.use_folder(params).await,
            "storage.add" => self.add(params).await,
            "storage.add_folder" => self.add_folder(params).await,
            "storage.remove" => self.remove(params).await,
            "storage.retention_forecast" => Ok(self.retention_forecast().await),
            _ => Err(RpcError::method_not_found()),
        }
    }

    /// The cached retention forecast (`recording::retention_forecast`) with
    /// the current targets applied. Never measures anything: before the
    /// first background measurement it says the forecast is not available.
    async fn retention_forecast(&self) -> Value {
        let (cache, targets) = {
            let st = self.state.read().await;
            (
                Arc::clone(&st.retention_forecast),
                st.config.recording.retention_target.targets(),
            )
        };
        crate::recording::retention_forecast::snapshot_json(cache.get().as_deref(), &targets)
    }

    /// Mounted drives, the current recording location and the folder a
    /// chosen drive records to. Unless `all`, drives smaller than
    /// `recommended_min_bytes` are left out (except the current one).
    async fn list(&self, params: &Value) -> Result<Value, RpcError> {
        let all = params["all"].as_bool().unwrap_or(false);
        let (current, extra, pool) = {
            let st = self.state.read().await;
            (
                st.config.recording.storage_path.clone(),
                st.config.recording.extra_storage_paths.clone(),
                pool_status(&st),
            )
        };
        let current_path = expand_user_path(&current);
        let drives = tokio::task::spawn_blocking(move || storage_drives::list(all, &current_path))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?
            .map_err(RpcError::internal)?;
        Ok(json!({
            "drives": drives,
            "storage_path": current,
            "recommended_min_bytes": storage_drives::RECOMMENDED_MIN_BYTES,
            "folder": storage_drives::STORAGE_FOLDER,
            "extra_storage_paths": extra,
            "pool": pool,
            "pool_supported": true,
        }))
    }

    /// Add `<drive>/nw-storage` of a drive from the scan as another
    /// recording drive.
    async fn add(&self, params: &Value) -> Result<Value, RpcError> {
        let mount_point = params["mount_point"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'mount_point'"))?
            .to_owned();
        let folder = tokio::task::spawn_blocking(move || storage_drives::prepare(&mount_point))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?
            .map_err(RpcError::internal)?;
        self.add_drive(&folder).await
    }

    /// Add `path`, an existing folder NeuroWatch can write (as for
    /// `storage.use_folder`), as another recording drive.
    async fn add_folder(&self, params: &Value) -> Result<Value, RpcError> {
        let path = params["path"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'path'"))?;
        let path = expand_user_path(path);
        let folder = tokio::task::spawn_blocking(move || {
            storage_drives::prepare_folder(&path.to_string_lossy())
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?
        .map_err(RpcError::internal)?;
        self.add_drive(&folder).await
    }

    async fn add_drive(&self, folder: &std::path::Path) -> Result<Value, RpcError> {
        let path = folder.to_string_lossy().into_owned();
        let mut state = self.state.write().await;
        if state.pool_roots().iter().any(|root| root == folder) {
            return Err(RpcError::invalid_params(format!(
                "{path} is already a recording drive"
            )));
        }
        let mut extra = state.config.recording.extra_storage_paths.clone();
        extra.push(path.clone());
        state
            .update_config_settings(&json!({ "recording": { "extra_storage_paths": extra } }))
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        tracing::info!(storage = %path, "Recording drive added");
        Ok(json!({ "path": path, "pool": pool_status(&state) }))
    }

    /// Stop recording to `path`, a recording drive in use. The recording
    /// folder itself can go while another drive remains: the first other
    /// one takes its place. Recordings on it stay where they are (playback
    /// finds them while the drive is there).
    async fn remove(&self, params: &Value) -> Result<Value, RpcError> {
        let path = params["path"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'path'"))?;
        let root = expand_user_path(path);
        let mut state = self.state.write().await;
        let recording = &state.config.recording;
        let mut extra = recording.extra_storage_paths.clone();
        let change = if expand_user_path(&recording.storage_path) == root {
            if extra.is_empty() {
                return Err(RpcError::invalid_params(
                    "the only recording drive cannot be removed; choose another drive instead",
                ));
            }
            let first = extra.remove(0);
            json!({ "recording": { "storage_path": first, "extra_storage_paths": extra } })
        } else {
            let before = extra.len();
            extra.retain(|raw| expand_user_path(raw) != root);
            if extra.len() == before {
                return Err(RpcError::invalid_params(format!(
                    "{} is not a recording drive",
                    root.display()
                )));
            }
            json!({ "recording": { "extra_storage_paths": extra } })
        };
        state
            .update_config_settings(&change)
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        tracing::info!(storage = %root.display(), "Recording drive removed; its recordings stay where they are");
        Ok(
            json!({ "storage_path": state.config.recording.storage_path, "pool": pool_status(&state) }),
        )
    }

    /// Record to `<drive>/nw-storage` from now on. Recordings in the old
    /// location continue in the new one; existing files stay where they are.
    async fn select(&self, params: &Value) -> Result<Value, RpcError> {
        let mount_point = params["mount_point"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'mount_point'"))?
            .to_owned();
        let folder = tokio::task::spawn_blocking(move || storage_drives::prepare(&mount_point))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?
            .map_err(RpcError::internal)?;
        let (storage_path, _) = self.record_to(&folder).await?;
        tracing::info!(storage_path = %storage_path, "Recording location changed to a drive");
        Ok(json!({ "storage_path": storage_path }))
    }

    /// Record to `path`, an existing folder on a disk partition, ZFS dataset
    /// or network share that NeuroWatch can write, from now on. As with
    /// `storage.select`, existing files stay where they are. Returns the
    /// folder (links resolved) and the previous `storage_path`.
    async fn use_folder(&self, params: &Value) -> Result<Value, RpcError> {
        let path = params["path"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'path'"))?;
        let path = expand_user_path(path);
        let folder = tokio::task::spawn_blocking(move || {
            storage_drives::prepare_folder(&path.to_string_lossy())
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?
        .map_err(RpcError::internal)?;
        let (storage_path, previous) = self.record_to(&folder).await?;
        tracing::info!(storage_path = %storage_path, "Recording location changed to a folder");
        Ok(json!({ "storage_path": storage_path, "previous": previous }))
    }

    /// Save `folder` as `recording.storage_path`; returns it and the previous one.
    /// A folder that was another recording drive leaves that list.
    async fn record_to(&self, folder: &std::path::Path) -> Result<(String, String), RpcError> {
        let storage_path = folder.to_string_lossy().into_owned();
        let mut state = self.state.write().await;
        let previous = state.config.recording.storage_path.clone();
        let extra = &state.config.recording.extra_storage_paths;
        let change = if extra.iter().any(|raw| expand_user_path(raw) == folder) {
            let kept: Vec<&String> = extra
                .iter()
                .filter(|raw| expand_user_path(raw) != folder)
                .collect();
            json!({ "recording": { "storage_path": storage_path, "extra_storage_paths": kept } })
        } else {
            json!({ "recording": { "storage_path": storage_path } })
        };
        state
            .update_config_settings(&change)
            .map_err(|e| RpcError::internal(e.to_string()))?;
        Ok((storage_path, previous))
    }
}

/// Every recording drive in use, the recording folder first: whether it can
/// be recorded to now (`state`: `recording`; `missing`, or there but not
/// writable; `full`), why not, its
/// size and free space at the last check, and the cameras writing there.
pub(crate) fn pool_status(st: &AppState) -> Vec<Value> {
    let writing: Vec<(String, std::path::PathBuf)> = st
        .config
        .cameras
        .iter()
        .filter_map(|cam| Some((cam.id.clone(), st.writing_root(cam)?)))
        .collect();
    st.pool_roots()
        .into_iter()
        .enumerate()
        .map(|(index, root)| {
            let drive = st.pool_drives.iter().find(|drive| drive.root == root);
            let missing = st
                .storage
                .status(&root)
                .and_then(|status| status.reason().map(str::to_owned))
                .or_else(|| drive.and_then(|drive| drive.problem.clone()));
            let full = drive.is_some_and(|drive| drive.full());
            let state = if missing.is_some() {
                "missing"
            } else if full {
                "full"
            } else {
                "recording"
            };
            let (total, available) = drive
                .and_then(|drive| drive.space)
                .map_or((Value::Null, Value::Null), |(total, available)| {
                    (json!(total), json!(available))
                });
            let cameras: Vec<&str> = writing
                .iter()
                .filter(|(_, at)| *at == root)
                .map(|(id, _)| id.as_str())
                .collect();
            json!({
                "path": root.to_string_lossy(),
                "primary": index == 0,
                "state": state,
                "reason": missing,
                "total_bytes": total,
                "available_bytes": available,
                "cameras": cameras,
            })
        })
        .collect()
}
