//! IPC handler for `plugins.*` ([`crate::plugin_host`]). Admin only (the
//! accounts gate requires admin for methods it does not list), except the
//! two reads a live view needs: `plugins.cameras` and `plugins.overlays`.
//!
//! Methods:
//!   plugins.get    — {} → {servers, bindings}
//!   plugins.set    — {servers, bindings} → the saved settings; validated
//!                    (addresses, ids, bound cameras exist); applied within a second
//!   plugins.status — {} → {plugins: [ServerStatus], hosted}: connection, manifest,
//!                    and per bound camera the node's and the plugin's state;
//!                    `hosted` is the portal check for hosted plugins
//!                    (`phase`, `message`, skipped `problems`)
//!   plugins.cameras — {} → {cameras: {camera_id: [CameraAnalytics]}}: which
//!                    plugins analyse each camera, their drawing layers (viewer)
//!   plugins.overlays — {after?, timeout_ms? (≤ 10000), camera_ids?} →
//!                    {seq, overlays: [Shown]}: the drawings shown now; with
//!                    `after`, waits until something changed after it (viewer)
//!   plugins.official.list   — {} → {plugins: [PluginView]}: NeuroWatch's own
//!                    plugins, whether installed, running and added here
//!   plugins.official.run    — {plugin, action} → {job}: `enable` adds and,
//!                    when every check passes, approves an installed copy;
//!                    `install` / `update` download its signed release, install
//!                    it, then enable it; `uninstall` removes the copy the
//!                    recorder installed, then the plugin's server at its
//!                    default address with its approval and bindings
//!                    (`plugin_host::official`); errors
//!                    carry `data.code`; changes are audited as the caller's
//!   plugins.official.check_update — {plugin} → {latest, installed?, newer}:
//!                    asks GitHub for the latest release (the only method
//!                    that reaches the network without installing)
//!   plugins.official.job    — {job} → the job's step and outcome
//!   plugins.official.cancel — {job} → {ok: true}: stop at the next step

use std::sync::Arc;

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::audit::Caller;
use crate::plugin_host::PluginsConfig;
use nw_core::json::ValueExt;

/// Longest `plugins.overlays` wait.
const MAX_WAIT_MS: u64 = 10_000;

pub struct PluginsHandler {
    state: Arc<RwLock<AppState>>,
    /// This computer, for the official plugins' methods.
    official: Arc<crate::plugin_host::official::Host>,
    /// Install, Update and Uninstall of the official plugins; `None`: not
    /// available (tests that do not install).
    installer: Option<Arc<crate::plugin_host::official::manage::Installer>>,
}

impl PluginsHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        let host = crate::plugin_host::official::Host::for_this_computer();
        let installer = crate::plugin_host::official::manage::Installer::for_this_computer(&host);
        Self {
            state,
            official: Arc::new(host),
            installer: Some(Arc::new(installer)),
        }
    }

    /// With the official plugins looked for in `host` (tests: never this
    /// computer's own plugins), and nothing installed.
    #[cfg(test)]
    pub(crate) fn with_official_host(
        state: Arc<RwLock<AppState>>,
        host: crate::plugin_host::official::Host,
    ) -> Self {
        Self {
            state,
            official: Arc::new(host),
            installer: None,
        }
    }

    /// With the official plugins looked for in `host` and installed by
    /// `installer` (tests: a release server on this computer).
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_official_installer(
        state: Arc<RwLock<AppState>>,
        host: crate::plugin_host::official::Host,
        installer: crate::plugin_host::official::manage::Installer,
    ) -> Self {
        Self {
            state,
            official: Arc::new(host),
            installer: Some(Arc::new(installer)),
        }
    }

    /// [`Self::dispatch_as`] made by the recorder itself.
    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        self.dispatch_as(method, params, &Caller::system()).await
    }

    /// A request made by `caller`: the official plugins' Enable names them
    /// in the audit log for what it adds and approves after answering.
    pub async fn dispatch_as(
        &self,
        method: &str,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        match method {
            "plugins.discover" => {
                let (path, servers, statuses) = {
                    let state = self.state.read().await;
                    (
                        state.config_path.clone(),
                        state.config.plugins.servers.clone(),
                        state.plugins.status(&state.config.plugins.servers),
                    )
                };
                Ok(
                    json!({"plugins":crate::plugin_host::discovery::discover(&path,&servers,&statuses).await}),
                )
            }
            "plugins.inspect" => {
                let address = params
                    .at("address")
                    .as_str()
                    .filter(|address| address.len() <= 2048)
                    .ok_or_else(|| RpcError::invalid_params("Plugin address is required"))?;
                let manifest = crate::plugin_host::discovery::inspect(address.into())
                    .await
                    .map_err(RpcError::invalid_params)?;
                let state = self.state.read().await;
                let added_as = crate::plugin_host::discovery::existing(
                    address,
                    Some(&manifest),
                    &state.config.plugins.servers,
                    &state.plugins.status(&state.config.plugins.servers),
                );
                Ok(
                    json!({"address":crate::plugin_host::discovery::address_key(address).map_err(RpcError::invalid_params)?,"manifest":manifest,"added_as":added_as}),
                )
            }
            "plugins.add" => self.add(params).await,
            m if m.starts_with("plugins.official.") => self.official(m, params, caller).await,
            "plugins.pages" | "plugins.web.request" | "plugins.web.read" => {
                let viewer = match params.get("_nw_web_viewer") {
                    Some(viewer) => serde_json::from_value(viewer.clone())
                        .map_err(|_| RpcError::invalid_params("Invalid viewer context"))?,
                    None if !self.state.read().await.config.accounts.enabled => {
                        crate::plugin_host::web::Viewer::owner()
                    }
                    _ => {
                        return Err(RpcError::invalid_params(
                            "A signed-in viewer context is required",
                        ))
                    }
                };
                crate::plugin_host::web::dispatch(&self.state, method, params, &viewer)
                    .await
                    .map_err(RpcError::invalid_params)
            }
            "plugins.get" => {
                let plugins = self.state.read().await.config.plugins.clone();
                serde_json::to_value(plugins).map_err(|e| RpcError::internal(e.to_string()))
            }
            "plugins.set" => self.set(params).await,
            "plugins.approve" => self.approve(params).await,
            "plugins.credentials" => self.credentials(params).await,
            "plugins.cameras" => {
                let st = self.state.read().await;
                Ok(json!({ "cameras": st.plugins.cameras(&st.config.plugins) }))
            }
            "plugins.overlays" => self.overlays(params).await,
            "plugins.history" => self.history(params).await,
            "plugins.status" => {
                let (servers, host) = {
                    let st = self.state.read().await;
                    (st.config.plugins.servers.clone(), Arc::clone(&st.plugins))
                };
                Ok(json!({ "plugins": host.status(&servers), "hosted": host.hosted_report() }))
            }
            _ => Err(RpcError::method_not_found()),
        }
    }

    async fn approve(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .at("server")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("'server' is required"))?;
        let key = params
            .at("public_key")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("'public_key' is required"))?;
        let mut state = self.state.write().await;
        refuse_managed(&state, id)?;
        let shown = state
            .plugins
            .status(&state.config.plugins.servers)
            .into_iter()
            .find(|server| server.id == id)
            .and_then(|server| server.manifest)
            .ok_or_else(|| RpcError::invalid_params("Wait for the plugin's signed manifest"))?;
        let identity = shown
            .identity
            .ok_or_else(|| RpcError::invalid_params("The plugin did not prove its identity"))?;
        if identity.public_key != key {
            return Err(RpcError::invalid_params(KEY_CHANGED));
        }
        store_approval(&mut state, id, key, shown.permissions)?;
        Ok(json!({"ok":true}))
    }

    async fn credentials(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .at("server")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("'server' is required"))?;
        let credential = params
            .at("credential")
            .as_str()
            .filter(|value| value.len() <= 8192)
            .ok_or_else(|| {
                RpcError::invalid_params(
                    "A credential is at most 8192 bytes; use an empty string to clear it",
                )
            })?;
        let mut state = self.state.write().await;
        refuse_managed(&state, id)?;
        let server = state
            .config
            .plugins
            .servers
            .iter()
            .find(|server| server.id == id)
            .ok_or_else(|| RpcError::invalid_params("Plugin not found"))?;
        let approval = server.approval.as_ref().ok_or_else(|| {
            RpcError::invalid_params("Approve the plugin's key before supplying a credential")
        })?;
        let path =
            crate::plugin_host::credentials::path(&state.config_path, id, &approval.public_key)
                .map_err(RpcError::invalid_params)?;
        if credential.is_empty() {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(RpcError::internal(error.to_string())),
            }
        } else {
            nw_analytics_sdk::secrets::write(
                &path,
                crate::plugin_host::credentials::PURPOSE,
                credential.as_bytes(),
                true,
            )
            .map_err(|error| RpcError::internal(error.to_string()))?;
        }
        if let Some(server) = state
            .config
            .plugins
            .servers
            .iter_mut()
            .find(|server| server.id == id)
        {
            server.credential_revision = server.credential_revision.wrapping_add(1);
        }
        state
            .save_config()
            .map_err(|error| RpcError::internal(error.to_string()))?;
        Ok(json!({"ok":true,"credential_set":!credential.is_empty()}))
    }

    async fn history(&self, params: &Value) -> Result<Value, RpcError> {
        let camera = params
            .get("camera_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 64)
            .ok_or_else(|| RpcError::invalid_params("'camera_id' is required"))?
            .to_owned();
        let from = params
            .get("from_us")
            .and_then(Value::as_i64)
            .ok_or_else(|| RpcError::invalid_params("'from_us' is required"))?;
        let to = params
            .get("to_us")
            .and_then(Value::as_i64)
            .ok_or_else(|| RpcError::invalid_params("'to_us' is required"))?;
        if from > to {
            return Err(RpcError::invalid_params(
                "Drawing history range is reversed",
            ));
        }
        let after = match (
            params.get("after_us").and_then(Value::as_i64),
            params.get("after_id").and_then(Value::as_i64),
        ) {
            (None, None) => None,
            (Some(time), Some(id)) => Some((time, id)),
            _ => {
                return Err(RpcError::invalid_params(
                    "'after_us' and 'after_id' go together",
                ))
            }
        };
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(128)
            .clamp(1, 128) as usize;
        let history = self
            .state
            .read()
            .await
            .plugins
            .overlays
            .history
            .clone()
            .ok_or_else(|| RpcError::internal("Drawing history is unavailable"))?;
        let rows =
            tokio::task::spawn_blocking(move || history.list(&camera, from, to, after, limit))
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
                .map_err(RpcError::internal)?;
        // Leave room for the sealed reply envelope and base64 expansion. A
        // pathological layer is trimmed just as it is for the live data channel.
        let mut drawings = Vec::new();
        let mut bytes = 0;
        let mut trimmed = false;
        let count = rows.len();
        for mut row in rows {
            let mut size = serde_json::to_vec(&row)
                .map_err(|e| RpcError::internal(e.to_string()))?
                .len();
            if !drawings.is_empty() && bytes + size > 96 * 1024 {
                break;
            }
            while size > 96 * 1024 && !row.items.is_empty() {
                row.items.truncate(row.items.len() / 2);
                trimmed = true;
                size = serde_json::to_vec(&row)
                    .map_err(|e| RpcError::internal(e.to_string()))?
                    .len();
            }
            bytes += size;
            drawings.push(row);
        }
        let more = drawings.len() < count || count == limit;
        let next = drawings
            .last()
            .filter(|_| more)
            .map(|row| json!({"after_us":row.time_us,"after_id":row.id}));
        Ok(json!({"drawings":drawings,"next":next,"trimmed":trimmed}))
    }

    async fn overlays(&self, params: &Value) -> Result<Value, RpcError> {
        let cameras: Option<Vec<String>> = match params.get("camera_ids") {
            None | Some(Value::Null) => None,
            Some(ids) => Some(
                serde_json::from_value(ids.clone())
                    .map_err(|_| RpcError::invalid_params("'camera_ids' must be a list of ids"))?,
            ),
        };
        let store = Arc::clone(&self.state.read().await.plugins.overlays);
        if let Some(after) = params.get("after").and_then(Value::as_u64) {
            let timeout = params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(MAX_WAIT_MS);
            // A long poll: waiting for drawings is not the recorder being slow
            // (a stopped plugin sends none, so every poll waits its timeout).
            let waiting = std::time::Instant::now();
            store
                .wait(after, std::time::Duration::from_millis(timeout))
                .await;
            crate::stats::ipc_metrics::record_idle_wait(waiting.elapsed());
        }
        let seq = store.seq();
        // The figures too: a count changing is a change, shown as soon as drawings are.
        Ok(json!({
            "seq": seq,
            "overlays": store.snapshot(cameras.as_deref()),
            "figures": store.figures_by_camera(cameras.as_deref()),
        }))
    }

    async fn set(&self, params: &Value) -> Result<Value, RpcError> {
        let mut next: PluginsConfig = serde_json::from_value(json!({
            "servers": params.get("servers").cloned().unwrap_or(json!([])),
            "bindings": params.get("bindings").cloned().unwrap_or(json!([])),
        }))
        .map_err(|e| RpcError::invalid_params(format!("Invalid plugin settings: {e}")))?;
        let mut st = self.state.write().await;
        // Hosted servers follow the portal alone: whatever was sent, they stay.
        // A client that sends one back without its `managed` part (the desktop
        // before 0.1.8) must not add a second server of that name.
        let hosted: Vec<String> = st
            .config
            .plugins
            .servers
            .iter()
            .filter(|server| server.managed.is_some())
            .map(|server| server.id.clone())
            .collect();
        next.servers
            .retain(|server| server.managed.is_none() && !hosted.contains(&server.id));
        next.servers.extend(
            st.config
                .plugins
                .servers
                .iter()
                .filter(|server| server.managed.is_some())
                .cloned(),
        );
        // Whether a hosted plugin covers a camera is the portal's to say.
        for binding in &mut next.bindings {
            let withdrawn = st.config.plugins.bindings.iter().any(|current| {
                current.withdrawn
                    && current.server == binding.server
                    && current.camera_id == binding.camera_id
            });
            if withdrawn {
                binding.withdrawn = true;
                binding.enabled = false;
            }
        }
        // Which hosted plugin covers a camera is the portal's to say: a
        // hosted binding cannot be taken away here (a withdrawn one, which no
        // client lists, is simply kept with its settings).
        let mut kept_withdrawn = Vec::new();
        for current in st
            .config
            .plugins
            .bindings
            .iter()
            .filter(|binding| hosted.contains(&binding.server))
        {
            let sent = next.bindings.iter_mut().find(|binding| {
                binding.server == current.server && binding.camera_id == current.camera_id
            });
            match sent {
                Some(binding) => binding.withdrawn_at = current.withdrawn_at,
                None if current.withdrawn => kept_withdrawn.push(current.clone()),
                None => return Err(RpcError::invalid_params(UNBIND_HOSTED)),
            }
        }
        next.bindings.extend(kept_withdrawn);
        next.hosted_org = st.config.plugins.hosted_org.clone();
        for server in next
            .servers
            .iter_mut()
            .filter(|server| server.managed.is_none())
        {
            if let Some(current) = st
                .config
                .plugins
                .servers
                .iter()
                .find(|current| current.id == server.id && current.address == server.address)
            {
                server.plugin_id = current.plugin_id.clone().or_else(|| {
                    st.plugins
                        .status(&st.config.plugins.servers)
                        .into_iter()
                        .find(|status| status.id == server.id)
                        .and_then(|status| status.manifest.map(|manifest| manifest.id))
                });
            }
        }
        next.validate(st.config.all_camera_ids())
            .map_err(RpcError::invalid_params)?;
        replace_plugins(&mut st, next)?;
        tracing::info!(
            plugins = st.config.plugins.servers.len(),
            bindings = st.config.plugins.bindings.len(),
            "Analytics plugin settings changed"
        );
        serde_json::to_value(&st.config.plugins).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn add(&self, params: &Value) -> Result<Value, RpcError> {
        let address = params
            .at("address")
            .as_str()
            .filter(|address| address.len() <= 2048)
            .ok_or_else(|| RpcError::invalid_params("Plugin address is required"))?;
        let server = add_server(&self.state, address, params.at("id").as_str()).await?;
        Ok(json!(server))
    }

    async fn official(
        &self,
        method: &str,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        use crate::plugin_host::official::{self, manage, Failure};
        use crate::plugin_host::provenance::OfficialPlugin;
        let jobs = self.state.read().await.plugins.official_jobs();
        let plugin = || {
            params
                .at("plugin")
                .as_str()
                .and_then(OfficialPlugin::from_manifest_id)
                .ok_or_else(|| {
                    official_error(Failure::new(
                        official::NOT_FOUND,
                        "Not one of NeuroWatch's own plugins (nw.motion, nw.detect)",
                    ))
                })
        };
        let installer = |what: &str, plugin: OfficialPlugin| {
            self.installer.as_ref().ok_or_else(|| {
                official_error(Failure::new(
                    official::NOT_AVAILABLE,
                    format!(
                        "This recorder cannot {what} plugins: install or update {} from its own download",
                        plugin.name()
                    ),
                ))
            })
        };
        let job_id = || {
            params
                .at("job")
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("'job' is required"))
        };
        let unknown_job = || {
            official_error(Failure::new(
                official::NOT_FOUND,
                "No such job; it may have ended over 10 minutes ago",
            ))
        };
        match method {
            "plugins.official.list" => {
                let plugins = official::list_with(
                    &self.official,
                    self.installer.as_ref(),
                    &self.state,
                    &jobs,
                )
                .await;
                Ok(json!({ "plugins": plugins }))
            }
            "plugins.official.run" => {
                let plugin = plugin()?;
                let action = params.at("action").as_str();
                let job =
                    match (action, action.and_then(manage::Action::parse)) {
                        (Some(official::ENABLE), _) => official::enable(
                            Arc::clone(&self.official),
                            Arc::clone(&self.state),
                            &jobs,
                            plugin,
                            caller.clone(),
                        ),
                        (_, Some(action)) => manage::run(
                            Arc::clone(&self.official),
                            Arc::clone(installer(action.name(), plugin)?),
                            Arc::clone(&self.state),
                            &jobs,
                            plugin,
                            action,
                            caller.clone(),
                        ),
                        _ => return Err(official_error(Failure::new(
                            official::INVALID_ACTION,
                            "'action' must be \"enable\", \"install\", \"update\" or \"uninstall\"",
                        ))),
                    }
                    .map_err(official_error)?;
                Ok(json!({ "job": job }))
            }
            "plugins.official.check_update" => {
                let plugin = plugin()?;
                let installer = installer("update", plugin)?;
                let checked = manage::check_update(&self.official, installer, &jobs, plugin)
                    .await
                    .map_err(official_error)?;
                serde_json::to_value(checked).map_err(|e| RpcError::internal(e.to_string()))
            }
            "plugins.official.job" => {
                let view = jobs.get(job_id()?).ok_or_else(unknown_job)?;
                serde_json::to_value(view).map_err(|e| RpcError::internal(e.to_string()))
            }
            "plugins.official.cancel" => {
                if !jobs.cancel(job_id()?) {
                    return Err(unknown_job());
                }
                Ok(json!({ "ok": true }))
            }
            _ => Err(RpcError::method_not_found()),
        }
    }
}

/// What `plugins.approve` answers when the key shown changed meanwhile.
pub(crate) const KEY_CHANGED: &str = "The plugin key changed; review it again";

/// An official plugin action's failure: its stable code in `data.code`.
fn official_error(failure: crate::plugin_host::official::Failure) -> RpcError {
    RpcError {
        code: -32602,
        message: failure.message,
        data: Some(json!({ "code": failure.code })),
    }
}

/// Add the plugin at `address` (as `plugins.add` does): refused when it was
/// added already (by address, manifest id or key), checked by its signed
/// hello, saved, or nothing changes. `id`: the recorder's name for it, else
/// its manifest id.
pub(crate) async fn add_server(
    state: &RwLock<AppState>,
    address: &str,
    id: Option<&str>,
) -> Result<crate::plugin_host::PluginServer, RpcError> {
    {
        let state = state.read().await;
        if let Some(id) = crate::plugin_host::discovery::existing(
            address,
            None,
            &state.config.plugins.servers,
            &[],
        ) {
            return Err(RpcError::invalid_params(format!(
                "This plugin has already been added as {id:?}"
            )));
        }
    }
    let manifest = crate::plugin_host::discovery::inspect(address.into())
        .await
        .map_err(RpcError::invalid_params)?;
    let mut state = state.write().await;
    let statuses = state.plugins.status(&state.config.plugins.servers);
    if let Some(id) = crate::plugin_host::discovery::existing(
        address,
        Some(&manifest),
        &state.config.plugins.servers,
        &statuses,
    ) {
        return Err(RpcError::invalid_params(format!(
            "This plugin has already been added as {id:?}"
        )));
    }
    let server = crate::plugin_host::PluginServer {
        id: id.unwrap_or(&manifest.id).trim().into(),
        address: crate::plugin_host::discovery::address_key(address)
            .map_err(RpcError::invalid_params)?,
        enabled: true,
        approval: None,
        credential_revision: 0,
        plugin_id: Some(manifest.id),
        managed: None,
    };
    let mut next = state.config.plugins.clone();
    next.servers.push(server.clone());
    next.validate(state.config.all_camera_ids())
        .map_err(RpcError::invalid_params)?;
    let previous = std::mem::replace(&mut state.config.plugins, next);
    if let Err(error) = state.save_config() {
        state.config.plugins = previous;
        return Err(RpcError::internal(error.to_string()));
    }
    Ok(server)
}

/// Approve `key` with `permissions` for server `id` (the one write of an
/// approval, for `plugins.approve` and the official plugins' Enable): not
/// for a hosted plugin; saved, or taken back when saving fails; the previous
/// key's credential is forgotten when the key changes.
pub(crate) fn store_approval(
    state: &mut AppState,
    id: &str,
    key: &str,
    permissions: Vec<String>,
) -> Result<(), RpcError> {
    refuse_managed(state, id)?;
    let server = state
        .config
        .plugins
        .servers
        .iter_mut()
        .find(|server| server.id == id)
        .ok_or_else(|| RpcError::invalid_params("Plugin not found"))?;
    let previous = server.approval.clone();
    server.approval = Some(nw_analytics_protocol::auth::Approval {
        public_key: key.into(),
        permissions,
    });
    if let Err(error) = state.save_config() {
        if let Some(server) = state
            .config
            .plugins
            .servers
            .iter_mut()
            .find(|server| server.id == id)
        {
            server.approval = previous;
        }
        return Err(RpcError::internal(error.to_string()));
    }
    if let Some(previous) = previous.filter(|approval| approval.public_key != key) {
        crate::plugin_host::credentials::forget(&state.config_path, id, &previous.public_key)
            .map_err(RpcError::internal)?;
    }
    Ok(())
}

/// Why [`replace_plugins`] did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplaceFailed {
    /// Not saved: the settings before are back in place.
    Save(String),
    /// Saved, but a removed approval's stored credential is still there.
    Forget(String),
}

impl From<ReplaceFailed> for RpcError {
    fn from(failed: ReplaceFailed) -> Self {
        match failed {
            ReplaceFailed::Save(message) | ReplaceFailed::Forget(message) => {
                RpcError::internal(message)
            }
        }
    }
}

/// Put `next` (already checked) in place of the plugin settings and save
/// them (`plugins.set`, and the official plugins' Uninstall): when saving
/// fails the settings before come back. Then the stored credential of every
/// approval not kept (same server id and key) is forgotten.
pub(crate) fn replace_plugins(st: &mut AppState, next: PluginsConfig) -> Result<(), ReplaceFailed> {
    let previous = std::mem::replace(&mut st.config.plugins, next);
    if let Err(error) = st.save_config() {
        st.config.plugins = previous;
        return Err(ReplaceFailed::Save(error.to_string()));
    }
    for server in previous.servers {
        if let Some(approval) = server.approval {
            let retained = st.config.plugins.servers.iter().any(|current| {
                current.id == server.id
                    && current
                        .approval
                        .as_ref()
                        .is_some_and(|current| current.public_key == approval.public_key)
            });
            if !retained {
                crate::plugin_host::credentials::forget(
                    &st.config_path,
                    &server.id,
                    &approval.public_key,
                )
                .map_err(ReplaceFailed::Forget)?;
            }
        }
    }
    Ok(())
}

/// Why a hosted plugin's camera cannot be unbound here.
const UNBIND_HOSTED: &str =
    "Choose cameras for hosted plugins under Subscription in NeuroWatch Cloud";

/// Hosted plugins need no approval or credential here, and take none.
fn refuse_managed(state: &crate::app_state::AppState, id: &str) -> Result<(), RpcError> {
    let managed = state
        .config
        .plugins
        .servers
        .iter()
        .any(|server| server.id == id && server.managed.is_some());
    if managed {
        return Err(RpcError::invalid_params(
            "This plugin is provided by NeuroWatch and cannot be changed here",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;
    use nw_core::camera::CameraConfig;

    fn handler() -> (PluginsHandler, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nw-plugins-{}.json", uuid::Uuid::new_v4()));
        let mut config = AppConfig::default();
        let mut camera = CameraConfig::new("Door", "rtsp://127.0.0.1:1/door");
        camera.id = "cam-1".into();
        config.cameras.push(camera);
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        (PluginsHandler::new(state), path)
    }

    #[tokio::test]
    async fn a_hosted_plugin_sent_back_without_its_managed_part_stays_one_plugin() {
        // The desktop before 0.1.8 sent every server back without `managed`:
        // removing another plugin failed with "Two plugins are named …".
        let (handler, _path) = handler();
        let hosted: crate::plugin_host::PluginServer = serde_json::from_value(json!({
            "id": "hosted.nw.counter", "address": "quic:v1.example.test:443", "enabled": false,
            "managed": {"service": "nw.counter", "instance": "v1.example.test"}}))
        .unwrap();
        handler
            .state
            .write()
            .await
            .config
            .plugins
            .servers
            .push(hosted);
        let sent = json!({"servers": [
            {"id": "hosted.nw.counter", "address": "quic:v1.example.test:443", "enabled": false}
        ]});
        let saved = handler.dispatch("plugins.set", &sent).await.unwrap();
        let servers = saved["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 1, "{servers:?}");
        assert!(
            servers[0]["managed"].is_object(),
            "kept as the portal set it"
        );
    }

    #[tokio::test]
    async fn a_hosted_plugin_cannot_be_changed_through_the_settings() {
        let (handler, _path) = handler();
        let hosted: crate::plugin_host::PluginServer = serde_json::from_value(json!({
            "id": "hosted.nw.counter", "address": "quic:v1.example.test:443",
            "managed": {"service": "nw.counter", "instance": "v1.example.test"}}))
        .unwrap();
        handler
            .state
            .write()
            .await
            .config
            .plugins
            .servers
            .push(hosted.clone());
        let forged = json!({"servers": [
            {"id": "hosted.nw.counter", "address": "quic:evil.example.test:443", "managed": {"service": "x", "instance": "y"}},
            {"id": "other", "address": "quic:evil.example.test:444", "managed": {"service": "x", "instance": "y"}},
            {"id": "motion", "address": "unix:/tmp/nw-motion-test.sock"}
        ]});
        let saved = handler.dispatch("plugins.set", &forged).await.unwrap();
        let servers = saved["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 2);
        assert!(servers.iter().any(|s| s["id"] == "motion"));
        let kept = servers
            .iter()
            .find(|s| s["id"] == "hosted.nw.counter")
            .unwrap();
        assert_eq!(kept["address"], "quic:v1.example.test:443");
        let refused = handler
            .dispatch(
                "plugins.credentials",
                &json!({"server": "hosted.nw.counter", "credential": "x"}),
            )
            .await;
        assert!(refused.is_err());
    }

    async fn with_hosted_camera(handler: &PluginsHandler) {
        let mut state = handler.state.write().await;
        state.config.plugins = serde_json::from_value(json!({
            "servers": [{"id": "hosted.nw.counter", "address": "quic:v1.example.test:443",
                "managed": {"service": "nw.counter", "instance": "v1.example.test"}}],
            "bindings": [
                {"server": "hosted.nw.counter", "camera_id": "cam-1", "config": {"lane": 2}},
                {"server": "hosted.nw.counter", "camera_id": "gone", "enabled": false,
                 "withdrawn": true, "withdrawn_at": 5}]
        }))
        .unwrap();
    }

    #[tokio::test]
    async fn a_hosted_camera_cannot_be_unbound_here_or_by_the_portal() {
        let (handler, path) = handler();
        with_hosted_camera(&handler).await;
        let before = handler.dispatch("plugins.get", &json!({})).await.unwrap();
        // A client that leaves the hosted binding out is unbinding it.
        let unbind = json!({"servers": [], "bindings": []});
        let refused = handler.dispatch("plugins.set", &unbind).await.unwrap_err();
        assert_eq!(
            refused.message,
            "Choose cameras for hosted plugins under Subscription in NeuroWatch Cloud"
        );
        assert_eq!(
            handler.dispatch("plugins.get", &json!({})).await.unwrap(),
            before,
            "nothing changed"
        );
        // Sent back (as the desktop does, without the withdrawn one), its
        // settings may change and the withdrawn one is kept with its time.
        let edit = json!({"servers": [], "bindings": [
            {"server": "hosted.nw.counter", "camera_id": "cam-1", "config": {"lane": 9}}]});
        let saved = handler.dispatch("plugins.set", &edit).await.unwrap();
        let bindings = saved["bindings"].as_array().unwrap();
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0]["config"]["lane"], 9);
        assert_eq!(bindings[1]["camera_id"], "gone");
        assert_eq!(bindings[1]["withdrawn_at"], 5);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_binding_on_a_camera_held_over_the_limit_is_valid() {
        let (handler, path) = handler();
        {
            let mut state = handler.state.write().await;
            let mut held = CameraConfig::new("Held", "rtsp://127.0.0.1:1/held");
            held.id = "held-1".into();
            state.config.cameras_over_limit.push(held);
        }
        let settings = json!({
            "servers": [{"id": "motion", "address": "unix:/tmp/nw-held-test.sock"}],
            "bindings": [{"server": "motion", "camera_id": "held-1"}]
        });
        assert!(handler.dispatch("plugins.set", &settings).await.is_ok());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn plugins_status_says_how_the_portal_check_went() {
        let (handler, path) = handler();
        let status = handler
            .dispatch("plugins.status", &json!({}))
            .await
            .unwrap();
        assert_eq!(status["hosted"]["phase"], "waiting");
        assert_eq!(status["hosted"]["message"], "Waiting for NeuroWatch Cloud");
        handler.state.read().await.plugins.set_hosted(
            crate::plugin_host::HostedPhase::Removed,
            vec![crate::plugin_host::HostedProblem {
                service: Some("nw.counter".into()),
                detail: "skipped".into(),
            }],
        );
        let status = handler
            .dispatch("plugins.status", &json!({}))
            .await
            .unwrap();
        assert_eq!(status["hosted"]["phase"], "removed");
        assert_eq!(status["hosted"]["problems"][0]["service"], "nw.counter");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn settings_are_validated_saved_and_reported() {
        let (handler, path) = handler();
        let settings = json!({
            "servers": [{"id": "motion", "address": "unix:/tmp/nw-motion-test.sock"}],
            "bindings": [{"server": "motion", "camera_id": "cam-1", "config": {"sensitivity": 7}}]
        });
        let saved = handler.dispatch("plugins.set", &settings).await.unwrap();
        assert_eq!(saved["bindings"][0]["config"]["sensitivity"], 7);
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(stored.contains("nw-motion-test.sock"));
        assert_eq!(
            handler.dispatch("plugins.get", &json!({})).await.unwrap(),
            saved
        );
        let status = handler
            .dispatch("plugins.status", &json!({}))
            .await
            .unwrap();
        assert_eq!(status["plugins"][0]["id"], "motion");
        assert_eq!(status["plugins"][0]["state"], "connecting");
        let cameras = handler
            .dispatch("plugins.cameras", &json!({}))
            .await
            .unwrap();
        assert_eq!(cameras["cameras"]["cam-1"][0]["plugin"], "motion");
        assert_eq!(cameras["cameras"]["cam-1"][0]["state"], "offline");

        let unknown_camera = json!({
            "servers": [{"id": "motion", "address": "unix:/tmp/x.sock"}],
            "bindings": [{"server": "motion", "camera_id": "nope"}]
        });
        assert!(handler
            .dispatch("plugins.set", &unknown_camera)
            .await
            .is_err());
        assert_eq!(
            handler.dispatch("plugins.get", &json!({})).await.unwrap(),
            saved
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn overlays_are_read_at_once_or_after_a_change() {
        use nw_analytics_protocol::messages::{OverlayItem, Style};
        let (handler, path) = handler();
        let store = Arc::clone(&handler.state.read().await.plugins.overlays);
        let item = OverlayItem::Box {
            rect: [0.1, 0.1, 0.2, 0.2],
            label: Some("Motion".into()),
            style: Style::Accent,
            fill: false,
        };
        store.put(
            "cam-1",
            "motion",
            "detections",
            vec![item.clone()],
            Some(3),
            None,
        );
        store.put(
            "cam-2",
            "motion",
            "detections",
            vec![item.clone()],
            None,
            None,
        );
        let now = handler
            .dispatch("plugins.overlays", &json!({"camera_ids": ["cam-1"]}))
            .await
            .unwrap();
        assert_eq!(now["seq"], 2);
        assert_eq!(now["overlays"].as_array().unwrap().len(), 1);
        assert_eq!(now["overlays"][0]["items"][0]["type"], "box");
        assert_eq!(now["overlays"][0]["frame"], 3);

        let writer = Arc::clone(&store);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            writer.put("cam-1", "motion", "detections", vec![], None, None);
        });
        let started = std::time::Instant::now();
        let changed = handler
            .dispatch("plugins.overlays", &json!({"after": 2, "timeout_ms": 5000}))
            .await
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(changed["seq"], 3);
        assert_eq!(changed["overlays"][0]["camera_id"], "cam-2");

        // A count changing wakes the poll too, and the reply carries it.
        let writer = Arc::clone(&store);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            writer.put_figures(
                "cam-1",
                "counter",
                vec![nw_analytics_protocol::messages::Figure {
                    label: "Cars".into(),
                    value: "7".into(),
                    icon: None,
                    style: None,
                }],
            );
        });
        let started = std::time::Instant::now();
        let counted = handler
            .dispatch(
                "plugins.overlays",
                &json!({"after": 3, "timeout_ms": 5000, "camera_ids": ["cam-1"]}),
            )
            .await
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(counted["figures"]["cam-1"][0]["value"], "7");
        assert_eq!(counted["figures"]["cam-1"][0]["plugin"], "counter");
        assert!(handler
            .dispatch("plugins.overlays", &json!({"camera_ids": "cam-1"}))
            .await
            .is_err());
        // An analysed picture with nothing to draw is a layer with no items.
        store.put("cam-1", "motion", "detections", vec![], Some(9), None);
        let quiet = handler
            .dispatch("plugins.overlays", &json!({"camera_ids": ["cam-1"]}))
            .await
            .unwrap();
        assert_eq!(quiet["overlays"][0]["items"], json!([]));
        assert_eq!(quiet["overlays"][0]["frame"], 9);
        assert_eq!(quiet["overlays"][0]["layer"], "detections");
        assert!(quiet["overlays"][0]["time_us"].as_i64().unwrap() > 0);
        // An empty result keeps the picture's own clocks, and replaces the
        // layer's earlier drawing, so a viewer follows the plugin's pictures.
        store.put_identified(
            "cam-1",
            "motion",
            "detections",
            vec![],
            Some(crate::streams::frames::Identity {
                seq: 10,
                time_us: 77_000_010,
                observed_us: 88_000_010,
            }),
            None,
        );
        let identified = handler
            .dispatch("plugins.overlays", &json!({"camera_ids": ["cam-1"]}))
            .await
            .unwrap();
        let layer = identified["overlays"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|shown| shown["layer"] == "detections")
            .collect::<Vec<_>>();
        assert_eq!(layer.len(), 1, "one entry per layer: {layer:?}");
        assert_eq!(layer[0]["items"], json!([]));
        assert_eq!(layer[0]["frame"], 10);
        assert_eq!(layer[0]["time_us"], 77_000_010);
        assert_eq!(layer[0]["observed_us"], 88_000_010);
        assert_eq!(layer[0]["camera_id"], "cam-1");
        assert_eq!(layer[0]["plugin"], "motion");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn waiting_for_drawings_is_not_counted_as_a_slow_request() {
        // A stopped plugin sends no drawings, so each long poll waits its whole
        // timeout: that must not read as the recorder answering slowly.
        let (handler, path) = handler();
        let ((answer, _), idle) = crate::stats::ipc_metrics::measure_handler(async {
            let started = std::time::Instant::now();
            let answer = handler
                .dispatch("plugins.overlays", &json!({"after": 0, "timeout_ms": 200}))
                .await;
            (answer, started.elapsed())
        })
        .await;
        assert!(answer.is_ok());
        assert!(
            idle >= std::time::Duration::from_millis(180),
            "idle {idle:?}"
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn history_is_paged_bounded_and_rejects_ambiguous_ranges() {
        let (handler, path) = handler();
        let store = Arc::clone(&handler.state.read().await.plugins.overlays);
        store.put_identified("cam-1", "m", "boxes", vec![], None, None);
        let history = store.history.as_ref().unwrap();
        for time in [100, 200, 300] {
            assert!(history.offer(crate::plugin_host::history::DrawingRecord {
                id: 0,
                camera_id: "cam-1".into(),
                plugin: "m".into(),
                layer: "boxes".into(),
                frame: Some(time as u64),
                time_us: time,
                ttl_ms: 1000,
                on_wall: true,
                items: vec![],
            }));
        }
        assert!(history.flush());
        let first = handler
            .dispatch(
                "plugins.history",
                &json!({"camera_id":"cam-1","from_us":0,"to_us":300,"limit":2}),
            )
            .await
            .unwrap();
        assert_eq!(first["drawings"].as_array().unwrap().len(), 2);
        assert_eq!(first["next"]["after_us"], 200);
        let next = handler.dispatch("plugins.history",&json!({"camera_id":"cam-1","from_us":0,"to_us":300,"after_us":200,"after_id":first["next"]["after_id"]})).await.unwrap();
        assert_eq!(next["drawings"].as_array().unwrap().len(), 1);
        assert!(next["next"].is_null());
        for bad in [
            json!({}),
            json!({"camera_id":"cam-1","from_us":300,"to_us":100}),
            json!({"camera_id":"cam-1","from_us":0,"to_us":300,"after_id":1}),
        ] {
            assert!(handler.dispatch("plugins.history", &bad).await.is_err());
        }
        let _ = std::fs::remove_file(path);
    }

    fn approved_server(id: &str) -> Value {
        let key = nw_analytics_sdk::identity::public_key(
            &nw_analytics_sdk::identity::SigningKey::from_bytes(&[5; 32]),
        );
        json!({"id": id, "address": "unix:/tmp/nw-approved-test.sock",
               "approval": {"public_key": key, "permissions": ["video"]}})
    }

    #[tokio::test]
    async fn approving_needs_the_plugins_signed_manifest() {
        let (handler, path) = handler();
        for bad in [json!({}), json!({"server": "motion"})] {
            let e = handler.dispatch("plugins.approve", &bad).await.unwrap_err();
            assert_eq!(e.code, -32602, "{}", e.message);
        }
        let e = handler
            .dispatch(
                "plugins.approve",
                &json!({"server": "motion", "public_key": "abc"}),
            )
            .await
            .unwrap_err();
        assert!(e.message.contains("signed manifest"), "{}", e.message);
        let hosted: crate::plugin_host::PluginServer = serde_json::from_value(json!({
            "id": "hosted.nw.counter", "address": "quic:v1.example.test:443",
            "managed": {"service": "nw.counter", "instance": "v1.example.test"}}))
        .unwrap();
        handler
            .state
            .write()
            .await
            .config
            .plugins
            .servers
            .push(hosted);
        let e = handler
            .dispatch(
                "plugins.approve",
                &json!({"server": "hosted.nw.counter", "public_key": "abc"}),
            )
            .await
            .unwrap_err();
        assert!(e.message.contains("provided by NeuroWatch"));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_credential_is_stored_for_the_approved_key_and_forgotten_with_it() {
        let (handler, path) = handler();
        for bad in [
            json!({}),
            json!({"server": "m"}),
            json!({"server": "m", "credential": "x".repeat(8193)}),
        ] {
            let e = handler
                .dispatch("plugins.credentials", &bad)
                .await
                .unwrap_err();
            assert_eq!(e.code, -32602);
        }
        let e = handler
            .dispatch(
                "plugins.credentials",
                &json!({"server": "m", "credential": "secret"}),
            )
            .await
            .unwrap_err();
        assert!(e.message.contains("Plugin not found"));
        handler
            .dispatch(
                "plugins.set",
                &json!({"servers": [{"id": "m", "address": "unix:/tmp/nw-unapproved.sock"}]}),
            )
            .await
            .unwrap();
        let e = handler
            .dispatch(
                "plugins.credentials",
                &json!({"server": "m", "credential": "secret"}),
            )
            .await
            .unwrap_err();
        assert!(e.message.contains("Approve the plugin's key"));

        handler
            .dispatch("plugins.set", &json!({"servers": [approved_server("m")]}))
            .await
            .unwrap();
        let key = handler.state.read().await.config.plugins.servers[0]
            .approval
            .as_ref()
            .unwrap()
            .public_key
            .clone();
        let stored = crate::plugin_host::credentials::path(&path, "m", &key).unwrap();
        let set = handler
            .dispatch(
                "plugins.credentials",
                &json!({"server": "m", "credential": "secret"}),
            )
            .await
            .unwrap();
        assert_eq!(set, json!({"ok": true, "credential_set": true}));
        assert!(stored.is_file());
        assert_eq!(
            handler.state.read().await.config.plugins.servers[0].credential_revision,
            1
        );
        // Removing the plugin forgets its credential.
        handler
            .dispatch("plugins.set", &json!({"servers": []}))
            .await
            .unwrap();
        assert!(!stored.exists());
        // Clearing an absent credential is fine.
        handler
            .dispatch("plugins.set", &json!({"servers": [approved_server("m")]}))
            .await
            .unwrap();
        let cleared = handler
            .dispatch(
                "plugins.credentials",
                &json!({"server": "m", "credential": ""}),
            )
            .await
            .unwrap();
        assert_eq!(cleared["credential_set"], false);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn plugin_pages_need_a_viewer_once_sign_in_is_on() {
        let (handler, path) = handler();
        // Sign-in off: the owner sees the (empty) page list.
        let pages = handler.dispatch("plugins.pages", &json!({})).await.unwrap();
        assert_eq!(pages["viewer"]["role"], "admin");
        assert_eq!(pages["plugins"], json!([]));
        let e = handler
            .dispatch("plugins.pages", &json!({"_nw_web_viewer": "nobody"}))
            .await
            .unwrap_err();
        assert!(e.message.contains("Invalid viewer context"));
        let named = handler
            .dispatch(
                "plugins.pages",
                &json!({"_nw_web_viewer": {"user": "ann", "role": "viewer"}}),
            )
            .await
            .unwrap();
        assert_eq!(named["viewer"]["user"], "ann");
        let e = handler
            .dispatch(
                "plugins.pages",
                &json!({"_nw_web_viewer": {"user": "ann", "role": "root"}}),
            )
            .await
            .unwrap_err();
        assert!(e.message.contains("Invalid viewer"));
        handler.state.write().await.config.accounts.enabled = true;
        let e = handler
            .dispatch("plugins.web.read", &json!({}))
            .await
            .unwrap_err();
        assert!(e.message.contains("signed-in viewer"));
        assert_eq!(
            handler
                .dispatch("plugins.nope", &json!({}))
                .await
                .unwrap_err()
                .code,
            -32601
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn inspecting_and_adding_need_a_reachable_address() {
        let (handler, path) = handler();
        for method in ["plugins.inspect", "plugins.add"] {
            let e = handler.dispatch(method, &json!({})).await.unwrap_err();
            assert!(e.message.contains("address is required"));
            let long = "u".repeat(3000);
            let e = handler
                .dispatch(method, &json!({"address": long}))
                .await
                .unwrap_err();
            assert!(e.message.contains("address is required"));
            let e = handler
                .dispatch(
                    method,
                    &json!({"address": "unix:/nonexistent-nw/none.sock"}),
                )
                .await
                .unwrap_err();
            assert_eq!(e.code, -32602, "{}", e.message);
        }
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn history_reports_what_it_lacks() {
        let (handler, path) = handler();
        for bad in [
            json!({"camera_id": "cam-1"}),
            json!({"camera_id": "cam-1", "from_us": 0}),
            json!({"camera_id": "x".repeat(65), "from_us": 0, "to_us": 1}),
            json!({"camera_id": "cam-1", "from_us": 0, "to_us": 1, "after_us": 1}),
        ] {
            assert_eq!(
                handler
                    .dispatch("plugins.history", &bad)
                    .await
                    .unwrap_err()
                    .code,
                -32602
            );
        }
        let empty = handler
            .dispatch(
                "plugins.history",
                &json!({"camera_id": "cam-1", "from_us": 0, "to_us": 1}),
            )
            .await
            .unwrap();
        assert!(empty["next"].is_null() && empty["trimmed"] == false);
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(all(test, unix))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unreachable
)] // test code
mod discovery_tests {
    use super::*;
    use std::{
        os::unix::net::UnixListener,
        time::{Duration, Instant},
    };
    fn daemon(listener: UnixListener, calls: usize, key: u8) -> std::thread::JoinHandle<()> {
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            use nw_analytics_protocol::{
                frame::{read_frame, write_frame, Frame},
                messages::Manifest,
                rpc::Message,
            };
            for _ in 0..calls {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let Frame::Message(message) = read_frame(&mut socket).unwrap() else {
                    panic!("hello expected")
                };
                let Message::Request { id, method, params } = Message::from_value(message).unwrap()
                else {
                    panic!("hello expected")
                };
                assert_eq!(method, "hello");
                assert!(params.get("locality").is_none());
                let mut manifest:Manifest=serde_json::from_value(json!({"id":"test.discovery","name":"Discovery fixture","vendor":"Test","version":"1","protocol":1,"media":{"video":{"stream":"main","codecs":["h264"]}}})).unwrap();
                nw_analytics_sdk::identity::sign_manifest(
                    &mut manifest,
                    &nw_analytics_sdk::identity::SigningKey::from_bytes(&[key; 32]),
                    params["challenge"].as_str().unwrap(),
                    "",
                )
                .unwrap();
                write_frame(
                    &mut socket,
                    &Frame::Message(
                        Message::reply(id, Ok::<_, nw_analytics_protocol::rpc::RpcError>(manifest))
                            .to_value(),
                    ),
                )
                .unwrap();
                assert_eq!(
                    read_frame(&mut socket).unwrap_err().kind(),
                    std::io::ErrorKind::UnexpectedEof,
                    "discovery must not authorize or attach cameras"
                );
            }
        })
    }
    #[tokio::test]
    async fn local_discovery_and_atomic_add_reject_a_second_instance_of_the_plugin() {
        gstreamer::init().unwrap();
        let dir = std::env::temp_dir().join(format!("nw-discovery-{}", uuid::Uuid::new_v4()));
        let folder = dir.join("plugins");
        std::fs::create_dir_all(&folder).unwrap();
        let first = format!("unix:{}", folder.join("p.sock").display());
        let server = daemon(UnixListener::bind(folder.join("p.sock")).unwrap(), 2, 1);
        let config = crate::config::AppConfig::default();
        let state = Arc::new(RwLock::new(crate::app_state::AppState::new(
            config,
            dir.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
        )));
        let handler = PluginsHandler::new(Arc::clone(&state));
        let found = handler
            .dispatch("plugins.discover", &json!({}))
            .await
            .unwrap();
        assert!(found["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["address"] == first && item["manifest"]["id"] == "test.discovery"));
        let added = handler
            .dispatch("plugins.add", &json!({"id":"first","address":first}))
            .await
            .unwrap();
        assert_eq!(added["plugin_id"], "test.discovery");
        assert!(added["approval"].is_null());
        server.join().unwrap();
        let second = format!("unix:{}", folder.join("q.sock").display());
        let server = daemon(UnixListener::bind(folder.join("q.sock")).unwrap(), 1, 2);
        let before = std::fs::read(dir.join("config.json")).unwrap();
        let refused = handler
            .dispatch(
                "plugins.add",
                &json!({"id":"another-name","address":second}),
            )
            .await
            .unwrap_err();
        assert!(refused.message.contains("already been added"));
        assert_eq!(state.read().await.config.plugins.servers.len(), 1);
        assert_eq!(
            std::fs::read(dir.join("config.json")).unwrap(),
            before,
            "duplicate adds must not change saved config"
        );
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn inspecting_a_plugin_reports_its_manifest_and_whether_it_was_added() {
        gstreamer::init().unwrap();
        let dir = std::env::temp_dir().join(format!("nw-inspect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let address = format!("unix:{}", dir.join("p.sock").display());
        let server = daemon(UnixListener::bind(dir.join("p.sock")).unwrap(), 1, 4);
        let state = Arc::new(RwLock::new(crate::app_state::AppState::new(
            crate::config::AppConfig::default(),
            dir.join("config.json"),
            crate::pipeline::hwaccel::HwAccelKind::Software,
        )));
        let handler = PluginsHandler::new(state);
        let inspected = handler
            .dispatch("plugins.inspect", &json!({"address": address}))
            .await
            .unwrap();
        assert_eq!(inspected["manifest"]["id"], "test.discovery");
        assert!(inspected["added_as"].is_null());
        assert!(inspected["address"].as_str().unwrap().starts_with("unix:"));
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
