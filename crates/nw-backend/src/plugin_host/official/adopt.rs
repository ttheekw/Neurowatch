//! **Enable** for an official plugin installed on this computer.
//!
//! 1. A server for the plugin added elsewhere (another computer, or another
//!    address here) stops it: `added_elsewhere`, and nothing changes. A
//!    server at the plugin's default address is reused whatever its id (a
//!    bundled-era `nw-motion-bundled` keeps its bindings and settings).
//! 2. **Starting**: a plugin not answering is started ([`super::start`]).
//! 3. **Adding**: without a server, it is added as `plugins.add` adds one.
//! 4. **Checking**: one connection reads the program behind it and the
//!    signed hello ([`session::inspect_local`]); [`trust::decide`] decides.
//!    A failed check leaves the plugin added and waiting for an
//!    administrator, with the reason.
//! 5. **Approving**: the recorder's own connection to the plugin must show
//!    the key that was checked (within `timing.live_key`); then exactly that
//!    key is approved with the permissions checked, through the same write
//!    as `plugins.approve`.
//!
//! The add and the approval are audited as `plugins.add` and
//! `plugins.approve` requests are ([`crate::audit::hook`]), as the user who
//! started the job, each entry marked as done by Enable ([`BY_ENABLE`]) or
//! by its automatic check ([`BY_CHECK`]). A check that fails approves
//! nothing, so it writes no approval entry.
//!
//! [`session::inspect_local`]: crate::plugin_host::session::inspect_local
use super::catalogue::Os;
use super::jobs::{JobHandle, Outcome, Step};
use super::trust::{self, TrustDecision};
use super::{start, Failure, Host};
use crate::app_state::AppState;
use crate::audit::{hook::record_config_change, Caller};
use crate::ipc::plugins_handler::{add_server, store_approval, KEY_CHANGED};
use crate::plugin_host::discovery::address_key;
use crate::plugin_host::provenance::{OfficialPlugin, Provenance};
use crate::plugin_host::{legacy_motion, PluginServer, ServerStatus};
use nw_analytics_protocol::address::Address;
use serde_json::Value;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

/// The audit entries' `by` for the server Enable added.
pub(crate) const BY_ENABLE: &str = "official_plugin_enable";
/// The audit entries' `by` for the approval Enable's automatic check stored.
pub(crate) const BY_CHECK: &str = "official_plugin_automatic_check";

/// The configuration as the audit log compares it.
pub(super) fn config_json(state: &AppState) -> Value {
    serde_json::to_value(&state.config).unwrap_or(Value::Null)
}

/// Where an official plugin is among the configured servers.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Found {
    /// A server at its default address on this computer.
    AtDefault(PluginServer),
    /// A server for it at another address.
    Elsewhere(PluginServer),
    None,
}

/// A `unix:` or `pipe:` address.
pub(crate) fn local(address: &str) -> bool {
    matches!(
        Address::parse(address),
        Ok(Address::Unix(_) | Address::Pipe(_))
    )
}

/// The server for `plugin`: the one at `default_address`, whatever its id;
/// else one that is that plugin by its manifest id (saved or reported) or,
/// for Motion, by its bundled-era id.
pub(crate) fn find(
    plugin: OfficialPlugin,
    default_address: &str,
    servers: &[PluginServer],
    statuses: &[ServerStatus],
) -> Found {
    let default = address_key(default_address).ok();
    if let Some(server) = servers
        .iter()
        .find(|server| default.is_some() && address_key(&server.address).ok() == default)
    {
        return Found::AtDefault(server.clone());
    }
    let id = plugin.manifest_id();
    servers
        .iter()
        .find(|server| {
            server.plugin_id.as_deref() == Some(id)
                || statuses.iter().any(|status| {
                    status.id == server.id
                        && status
                            .manifest
                            .as_ref()
                            .is_some_and(|manifest| manifest.id == id)
                })
                || (plugin == OfficialPlugin::Motion && server.id == legacy_motion::ID)
        })
        .map_or(Found::None, |server| Found::Elsewhere(server.clone()))
}

pub(crate) fn added_elsewhere(plugin: OfficialPlugin, server: &PluginServer) -> Failure {
    let name = plugin.name();
    let message = if local(&server.address) {
        format!(
            "{name} is already added at another address on this computer ({}, as \"{}\"); remove it on the Plugins page to use its usual address",
            server.address, server.id
        )
    } else {
        format!(
            "{name} is already added from another computer ({}, as \"{}\"); remove it on the Plugins page to use the copy on this computer",
            server.address, server.id
        )
    };
    Failure::new(super::ADDED_ELSEWHERE, message)
}

/// The key the recorder's own connection to server `id` shows now.
fn live_key(state: &AppState, id: &str) -> Option<String> {
    state
        .plugins
        .status(&state.config.plugins.servers)
        .into_iter()
        .find(|status| status.id == id)?
        .manifest?
        .identity
        .map(|identity| identity.public_key)
}

fn server_of(state: &AppState, id: &str) -> Option<PluginServer> {
    state
        .config
        .plugins
        .servers
        .iter()
        .find(|server| server.id == id)
        .cloned()
}

/// Approved, and the recorder's connection is up with the approved key:
/// nothing to do.
fn approved_and_connected(state: &AppState, server: &PluginServer) -> bool {
    let Some(approval) = &server.approval else {
        return false;
    };
    state
        .plugins
        .status(&state.config.plugins.servers)
        .into_iter()
        .find(|status| status.id == server.id)
        .is_some_and(|status| {
            matches!(status.state, "connected" | "authorizing")
                && status
                    .manifest
                    .and_then(|manifest| manifest.identity)
                    .is_some_and(|identity| identity.public_key == approval.public_key)
        })
}

/// Already approved for `key` and every one of `permissions`.
fn approval_covers(server: &PluginServer, key: &str, permissions: &[String]) -> bool {
    server.approval.as_ref().is_some_and(|approval| {
        approval.public_key == key
            && permissions
                .iter()
                .all(|permission| approval.permissions.contains(permission))
    })
}

pub(crate) async fn enable(
    host: &Host,
    state: &RwLock<AppState>,
    plugin: OfficialPlugin,
    job: &JobHandle,
    caller: &Caller,
) -> Result<Outcome, Failure> {
    let name = plugin.name();
    host.platform
        .supported(plugin)
        .map_err(|reason| Failure::new(super::UNSUPPORTED_PLATFORM, reason))?;
    let address = host.addresses.of(plugin).to_owned();

    job.step(Step::Starting)?;
    let (found, connected) = {
        let st = state.read().await;
        let servers = &st.config.plugins.servers;
        let found = find(plugin, &address, servers, &st.plugins.status(servers));
        let connected =
            matches!(&found, Found::AtDefault(server) if approved_and_connected(&st, server));
        (found, connected)
    };
    let existing = match found {
        Found::Elsewhere(server) => return Err(added_elsewhere(plugin, &server)),
        Found::AtDefault(server) => {
            job.server(&server.id);
            if connected {
                return Ok(Outcome {
                    server_id: server.id,
                    approved: true,
                    reason: None,
                });
            }
            Some(server)
        }
        Found::None => None,
    };
    if super::hello(&address, host.timing.probe).await.is_none() {
        start_and_wait(host, plugin, &address, job).await?;
    }

    job.step(Step::Adding)?;
    let server_id = match existing {
        Some(server) => server.id,
        None => {
            // Compared as the audit hook compares a `plugins.add` request.
            let (audit, before) = {
                let st = state.read().await;
                (Arc::clone(&st.audit), config_json(&st))
            };
            let added = add_server(state, &address, None).await;
            let after = match &added {
                Ok(_) => Ok(config_json(&*state.read().await)),
                Err(error) => Err(error),
            };
            record_config_change(
                &audit,
                caller,
                "plugins.add",
                &before,
                after.as_ref().map_err(|error| *error),
                BY_ENABLE,
            );
            added
                .map_err(|error| Failure::new(super::ADD_FAILED, error.message))?
                .id
        }
    };
    job.server(&server_id);

    job.step(Step::Checking)?;
    let inspected = super::inspect_local(&address, host.timing.inspect).await;
    let provenance = match &inspected {
        Ok(inspection) => host
            .witness
            .provenance(&inspection.peer, &inspection.manifest.id),
        Err(error) => Provenance::Manual {
            reason: error.clone(),
        },
    };
    let Some(server) = server_of(&*state.read().await, &server_id) else {
        return Err(Failure::new(
            super::NOT_FOUND,
            format!("{name} was removed from the recorder's plugins meanwhile"),
        ));
    };
    let not_approved = |reason: &str| Outcome {
        server_id: server_id.clone(),
        approved: false,
        reason: Some(reason.to_owned()),
    };
    let decision = trust::decide(
        plugin,
        &address,
        &trust::Checked {
            address: &server.address,
            hello: match &inspected {
                Ok(inspection) => Ok(&inspection.manifest),
                Err(error) => Err(error.as_str()),
            },
            provenance: &provenance,
        },
    );
    let manifest = match (&inspected, decision) {
        (Ok(inspection), decision) => {
            let key = inspection
                .manifest
                .identity
                .as_ref()
                .map(|identity| identity.public_key.as_str());
            // An administrator approved this very key and these permissions
            // already: nothing to change, whatever the checks say.
            if key
                .is_some_and(|key| approval_covers(&server, key, &inspection.manifest.permissions))
            {
                return Ok(Outcome {
                    server_id,
                    approved: true,
                    reason: None,
                });
            }
            match decision {
                TrustDecision::Official { plugin, source } => {
                    tracing::info!(plugin = plugin.manifest_id(), server = %server_id, ?source,
                        "Official plugin checked: approving its key");
                    &inspection.manifest
                }
                TrustDecision::Manual { reason } => return Ok(not_approved(&reason)),
            }
        }
        (Err(_), TrustDecision::Manual { reason }) => return Ok(not_approved(&reason)),
        (Err(error), TrustDecision::Official { .. }) => return Ok(not_approved(error)),
    };
    let Some(key) = manifest
        .identity
        .as_ref()
        .map(|identity| identity.public_key.clone())
    else {
        return Ok(not_approved(&format!("{name} did not prove its identity")));
    };
    if !server.enabled {
        return Ok(not_approved(&format!(
            "{name} is switched off on the Plugins page; switch it on, then choose Enable again"
        )));
    }

    job.step(Step::Approving)?;
    let deadline = Instant::now() + host.timing.live_key;
    loop {
        let shown = live_key(&*state.read().await, &server_id);
        if shown.as_deref() == Some(key.as_str()) {
            break;
        }
        if job.cancelled() {
            return Err(Failure::cancelled());
        }
        if Instant::now() >= deadline {
            return Ok(not_approved(match shown {
                Some(_) => KEY_CHANGED,
                None => "NeuroWatch could not confirm its own connection to the plugin in time; try again",
            }));
        }
        tokio::time::sleep(host.timing.poll).await;
    }
    let mut st = state.write().await;
    // Under the lock that writes: still the key that was checked.
    if live_key(&st, &server_id).as_deref() != Some(key.as_str()) {
        return Ok(not_approved(KEY_CHANGED));
    }
    if job.cancelled() {
        return Err(Failure::cancelled());
    }
    // Compared as the audit hook compares a `plugins.approve` request; under
    // this one lock, so only the approval is in it. Nothing below waits.
    let before = config_json(&st);
    let stored = store_approval(&mut st, &server_id, &key, manifest.permissions.clone());
    let after = match &stored {
        Ok(()) => Ok(config_json(&st)),
        Err(error) => Err(error),
    };
    record_config_change(
        &st.audit,
        caller,
        "plugins.approve",
        &before,
        after.as_ref().map_err(|error| *error),
        BY_CHECK,
    );
    drop(st);
    stored.map_err(|error| {
        // `RpcError::internal`: the configuration could not be saved (and
        // the approval was taken back).
        let code = if error.code == -32603 {
            super::SAVE_FAILED
        } else {
            super::APPROVE_FAILED
        };
        Failure::new(code, error.message)
    })?;
    Ok(Outcome {
        server_id,
        approved: true,
        reason: None,
    })
}

/// Start `plugin`'s installed copy and wait (bounded) until it answers.
async fn start_and_wait(
    host: &Host,
    plugin: OfficialPlugin,
    address: &str,
    job: &JobHandle,
) -> Result<(), Failure> {
    let name = plugin.name();
    let action = start::plan(plugin, &host.platform, &host.places, host.services.as_ref())?;
    let services = Arc::clone(&host.services);
    let run = action.clone();
    tokio::task::spawn_blocking(move || start::run(&run, services.as_ref()))
        .await
        .map_err(|_| Failure::new(super::DID_NOT_START, format!("Starting {name} stopped")))?
        .map_err(|error| {
            Failure::new(
                super::DID_NOT_START,
                format!("{name} did not start: {error}"),
            )
        })?;
    tracing::info!(
        plugin = plugin.manifest_id(),
        ?action,
        "Started an official plugin"
    );
    let deadline = Instant::now() + host.timing.start;
    loop {
        if super::hello(address, host.timing.probe).await.is_some() {
            return Ok(());
        }
        if job.cancelled() {
            return Err(Failure::cancelled());
        }
        if Instant::now() >= deadline {
            let check = match host.platform.os {
                Os::Linux => format!(
                    "; see: systemctl --user status {}",
                    super::catalogue::entry(plugin).linux_unit
                ),
                Os::Windows | Os::Other => String::new(),
            };
            return Err(Failure::new(
                super::DID_NOT_START,
                format!("{name} was started but does not answer yet; wait a moment and try again{check}"),
            ));
        }
        tokio::time::sleep(host.timing.poll).await;
    }
}
