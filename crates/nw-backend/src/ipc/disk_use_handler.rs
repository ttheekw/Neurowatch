//! IPC handler for `disk_use.*`: Settings → Disk Space ([`crate::disk_use`]).
//!
//! Methods (admins only: they are in none of `accounts::access`'s lists):
//!   disk_use.get:    {refresh?} → the last measurement and the removal under
//!                    way, at once; an old one (or `refresh`) starts a new
//!                    measurement in the background
//!   disk_use.clear:  {items: [key], older_than_months: 0..120} → the same;
//!                    starts removing what is older (0: everything but the
//!                    last day); recordings are no item
//!   disk_use.cancel: stops after the current step → the same

use std::sync::Arc;

use nw_core::ipc::RpcError;
use serde_json::Value;
use tokio::sync::RwLock;

use crate::app_state::{expand_user_path, AppState};
use crate::disk_use::{measure::Source, DiskUse, Item, Places, MAX_MONTHS};

pub struct DiskUseHandler {
    state: Arc<RwLock<AppState>>,
}

/// What `disk_use.clear` asks for.
fn request(params: &Value) -> Result<(Vec<Item>, u32), RpcError> {
    let items = params
        .get("items")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| RpcError::invalid_params("Choose what to delete"))?
        .iter()
        .map(|item| {
            item.as_str()
                .and_then(Item::parse_clearable)
                .ok_or_else(|| RpcError::invalid_params(format!("{item} cannot be deleted here")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let months = params
        .get("older_than_months")
        .and_then(Value::as_u64)
        .and_then(|months| u32::try_from(months).ok())
        .filter(|months| *months <= MAX_MONTHS)
        .ok_or_else(|| {
            RpcError::invalid_params(format!("Choose an age of 0 to {MAX_MONTHS} months"))
        })?;
    Ok((items, months))
}

/// What to measure or clear, from the running recorder.
fn source(st: &AppState) -> Source {
    let mut recording_roots = st.pool_roots();
    recording_roots.extend(st.failover_root());
    recording_roots.extend(
        st.config
            .cameras
            .iter()
            .chain(&st.config.cameras_over_limit)
            .filter_map(crate::app_state::own_folder)
            .chain([st.config.recording.archive.path.as_str()])
            .filter(|path| !path.trim().is_empty())
            .map(expand_user_path),
    );
    Source {
        places: Places::of_recorder(&st.config_path),
        db: Arc::clone(&st.db),
        history: st.plugins.overlays.history.clone(),
        recorded: st.retention_forecast.get().map(|last| last.overall.bytes),
        recording_roots,
    }
}

impl DiskUseHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    async fn disk_use(&self) -> Arc<DiskUse> {
        Arc::clone(&self.state.read().await.disk_use)
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let disk_use = self.disk_use().await;
        match method {
            "disk_use.get" => {
                let refresh = params
                    .get("refresh")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let st = self.state.read().await;
                disk_use.measure_if_due(|| source(&st), refresh);
            }
            "disk_use.clear" => {
                let (items, months) = request(params)?;
                let source = source(&*self.state.read().await);
                disk_use
                    .start(source, &items, months)
                    .map_err(RpcError::internal)?;
            }
            "disk_use.cancel" => disk_use.cancel(),
            _ => return Err(RpcError::method_not_found()),
        }
        Ok(disk_use.to_json())
    }
}
