//! The audit log's one hook into the IPC router
//! (`crate::ipc::handler::RpcHandler::dispatch_as`): [`before`] notes what
//! an audited request needs from the state before it runs, [`after`] writes
//! its entries once the request has its answer.
//!
//! Methods that are not audited (live view, playback, status polling) make
//! [`before`] return at its first `match`, without taking any lock.
//!
//! Settings and camera changes are found by comparing the configuration
//! before and after the request ([`super::diff`]). Two admins saving at the
//! same moment could have their changes credited to each other; serializing
//! every configuration write to avoid that would change how settings work.

use std::sync::Arc;

use nw_core::ipc::RpcError;
use nw_core::json::ValueExt;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use super::redact::scrub_text;
use super::{Action, AuditLog, Caller, NewEntry};
use crate::app_state::AppState;

/// What an audited request needs remembered until it is answered.
#[derive(Debug)]
pub enum Pending {
    SignIn {
        /// Sign-in is turned on (otherwise nobody can sign in, nor fail to).
        enabled: bool,
        /// The name belongs to a user.
        known: bool,
        /// Both a name and a password were sent.
        well_formed: bool,
        username: String,
    },
    SignOut {
        /// Whose live session the token was.
        username: Option<String>,
    },
    PasswordChange {
        username: Option<String>,
    },
    /// A request that may change the configuration.
    Config {
        before: Value,
        /// Recorded when the request fails.
        failed_action: Action,
        failed_target: String,
    },
    PluginCredentials {
        plugin: String,
    },
    Export {
        camera_name: String,
        details: Value,
    },
    EventDelete {
        ids: Vec<i64>,
    },
    /// Older data removed to free disk space (`disk_use.clear`).
    DiskSpace {
        items: Vec<String>,
        months: Option<i64>,
    },
    /// A local admin's change to the web portal's approved devices
    /// (`cloud.devices.revoke`, `.set_role`, `.reset`).
    Devices {
        action: Action,
        /// The device named, if any.
        device_id: Option<String>,
    },
}

/// Requests compared before and after against the configuration.
const CONFIG_METHODS: &[&str] = &[
    "accounts.set_user",
    "accounts.remove_user",
    "accounts.set_enabled",
    "config.set",
    "storage.select",
    "storage.add",
    "storage.add_folder",
    "storage.remove",
    "recording.set_config",
    "recording.copy_policy",
    "recording.use_location",
    "mqtt.set",
    "restream.update",
    "restream.add_stream",
    "restream.update_stream",
    "restream.remove_stream",
    "alerts.set",
    "recording.proof.config.set",
    "alerts.snooze",
    "alerts.unsnooze",
    "alerts.add_ignore_spot",
    "alerts.remove_ignore_spot",
    "plugins.set",
    "plugins.add",
    "plugins.approve",
    "motion.configure",
    "camera.add",
    "camera.discovery.add",
    "camera.update",
    "camera.remove",
    "camera.onvif.detect",
    // A camera found at another address moves there (`camera_recovery`).
    "camera.relocate.apply",
    "camera.relocate.find",
];

/// The attempted user name as a target: never anything a name cannot be
/// (a password typed into the name field, for one).
fn attempted_name(params: &Value) -> String {
    params
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| crate::accounts::valid_username(name))
        .map_or_else(|| "[invalid name]".to_owned(), str::to_owned)
}

fn text<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

/// Before `method` runs: what its entries will need, or None when it is
/// not audited.
pub async fn before(
    method: &str,
    params: &Value,
    state: &Arc<RwLock<AppState>>,
) -> Option<Pending> {
    // First a plain match on the name: unaudited methods (most, and every
    // frequent one) return here.
    let config_method = CONFIG_METHODS.contains(&method);
    if !config_method
        && !matches!(
            method,
            "auth.login"
                | "auth.logout"
                | "auth.change_password"
                | "plugins.credentials"
                | "export.start"
                | "export.pack_start"
                | "events.delete"
                | "disk_use.clear"
                | "cloud.devices.revoke"
                | "cloud.devices.set_role"
                | "cloud.devices.reset"
        )
    {
        return None;
    }
    match method {
        "cloud.devices.revoke" | "cloud.devices.set_role" | "cloud.devices.reset" => {
            Some(Pending::Devices {
                action: match method {
                    "cloud.devices.revoke" => Action::DeviceRevoked,
                    "cloud.devices.set_role" => Action::DeviceRoleChanged,
                    _ => Action::DeviceListReset,
                },
                device_id: text(params, "device_id").map(scrub_text),
            })
        }
        "auth.login" => {
            let st = state.read().await;
            // Directory sign-ins are audited by the accounts handler, which
            // knows why the directory refused one.
            let route = crate::accounts::directory::route(
                &st.config.accounts,
                text(params, "auth_source"),
                text(params, "username").unwrap_or_default(),
            );
            if route == Ok(crate::accounts::directory::Route::Directory) {
                return None;
            }
            let username = attempted_name(params);
            Some(Pending::SignIn {
                enabled: st.config.accounts.enabled,
                known: st.config.accounts.user(&username).is_some(),
                well_formed: text(params, "username").is_some()
                    && text(params, "password").is_some(),
                username,
            })
        }
        "auth.logout" | "auth.change_password" => {
            let username = match text(params, "token") {
                Some(token) => {
                    let st = state.read().await;
                    st.sessions
                        .session(&st.config.accounts, token)
                        .map(|session| session.username)
                }
                None => None,
            };
            Some(if method == "auth.logout" {
                Pending::SignOut { username }
            } else {
                Pending::PasswordChange { username }
            })
        }
        "plugins.credentials" => Some(Pending::PluginCredentials {
            plugin: text(params, "server").unwrap_or_default().to_owned(),
        }),
        "export.start" => {
            let camera_id = text(params, "camera_id").unwrap_or_default().to_owned();
            let camera_name = {
                let st = state.read().await;
                st.config
                    .cameras
                    .iter()
                    .find(|camera| camera.id == camera_id)
                    .map(|camera| camera.name.clone())
            };
            Some(Pending::Export {
                camera_name: camera_name.unwrap_or_else(|| camera_id.clone()),
                details: json!({
                    "camera_id": camera_id,
                    "start_ms": params.get("start_ms"),
                    "end_ms": params.get("end_ms"),
                    "path": text(params, "path").map(scrub_text),
                    "timelapse": params.get("timelapse").is_some_and(|t| !t.is_null()),
                }),
            })
        }
        "export.pack_start" => {
            let ids: Vec<String> = params
                .get("camera_ids")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let names: Vec<String> = {
                let st = state.read().await;
                ids.iter()
                    .map(|id| {
                        st.config
                            .cameras
                            .iter()
                            .find(|camera| &camera.id == id)
                            .map_or_else(|| id.clone(), |camera| camera.name.clone())
                    })
                    .collect()
            };
            Some(Pending::Export {
                camera_name: names.join(", "),
                details: json!({
                    "kind": "evidence_pack",
                    "camera_ids": ids,
                    "start_ms": params.get("start_ms"),
                    "end_ms": params.get("end_ms"),
                    "format": text(params, "format").unwrap_or("folder"),
                    "compatibility": text(params, "compatibility").unwrap_or("h264"),
                    "burn_timestamp": params.get("burn_timestamp").and_then(Value::as_bool).unwrap_or(false),
                    "path": text(params, "path").map(scrub_text),
                }),
            })
        }
        "disk_use.clear" => Some(Pending::DiskSpace {
            items: params
                .get("items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(16)
                .map(scrub_text)
                .collect(),
            months: params.get("older_than_months").and_then(Value::as_i64),
        }),
        "events.delete" => Some(Pending::EventDelete {
            ids: params
                .get("ids")
                .and_then(Value::as_array)
                .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default(),
        }),
        _ => {
            let st = state.read().await;
            let (failed_action, failed_target) = failure(method, params, &st);
            let before = serde_json::to_value(&st.config).unwrap_or(Value::Null);
            Some(Pending::Config {
                before,
                failed_action,
                failed_target,
            })
        }
    }
}

/// What a failed configuration request is recorded as, and its target.
fn failure(method: &str, params: &Value, st: &AppState) -> (Action, String) {
    let camera_name = |id: Option<&str>| {
        id.and_then(|id| {
            st.config
                .cameras
                .iter()
                .chain(&st.config.cameras_over_limit)
                .find(|camera| camera.id == id)
                .map(|camera| camera.name.clone())
                .or_else(|| Some(id.to_owned()))
        })
        .unwrap_or_default()
    };
    match method {
        "camera.add" | "camera.discovery.add" => (
            Action::CameraAdded,
            text(params, "name")
                .or_else(|| text(params, "id"))
                .unwrap_or_default()
                .to_owned(),
        ),
        "camera.update" => (Action::CameraChanged, camera_name(text(params, "id"))),
        "camera.relocate.apply" | "camera.relocate.find" => (
            Action::CameraChanged,
            camera_name(text(params, "camera_id")),
        ),
        "camera.remove" => (Action::CameraRemoved, camera_name(text(params, "id"))),
        "accounts.set_user" => {
            let name = attempted_name(params);
            let action = if st.config.accounts.user(&name).is_some() {
                Action::UserChanged
            } else {
                Action::UserCreated
            };
            (action, name)
        }
        "accounts.remove_user" => {
            let name = text(params, "username").map(str::trim).unwrap_or_default();
            let directory = (crate::accounts::directory::is_directory_name(name)
                || crate::accounts::oidc::is_oidc_name(name)
                || crate::accounts::saml::is_saml_name(name))
                && crate::accounts::directory::valid_typed_name(name);
            let target = if directory {
                scrub_text(name)
            } else {
                attempted_name(params)
            };
            (Action::UserDeleted, target)
        }
        "accounts.set_enabled" => (Action::SignInRequirementChanged, "accounts.enabled".into()),
        _ => (Action::SettingChanged, method.to_owned()),
    }
}

fn error_details(error: &RpcError) -> Value {
    json!({ "error": scrub_text(&error.message) })
}

/// After the request was answered: write its entries. Never fails it.
pub async fn after(
    pending: Pending,
    caller: &Caller,
    result: &Result<Value, RpcError>,
    state: &Arc<RwLock<AppState>>,
) {
    let audit: Arc<AuditLog> = Arc::clone(&state.read().await.audit);
    let ok = result.is_ok();
    match pending {
        Pending::SignIn {
            enabled,
            known,
            well_formed,
            username,
        } => match result {
            // A right password of a two-step user gives a challenge, not a
            // session: not signed in yet. `auth.login_code` records the
            // outcome (the accounts handler), and an abandoned challenge
            // leaves no entry.
            Ok(answer) if answer.get("token").is_none() => {}
            Ok(answer) => {
                let name = answer
                    .pointer("/user/username")
                    .and_then(Value::as_str)
                    .unwrap_or(&username)
                    .to_owned();
                let who = Caller {
                    actor: name.clone(),
                    source: caller.source.clone(),
                    label: None,
                };
                audit.record(NewEntry::new(
                    &who,
                    Action::SignInOk,
                    name,
                    Value::Null,
                    true,
                ));
            }
            // Sign-in is off: there was nothing to sign in to.
            Err(_) if !enabled => {}
            Err(error) => {
                let reason = if error
                    .message
                    .starts_with(crate::accounts::LOCKED_OUT_PREFIX)
                {
                    "locked_out"
                } else if error.code == crate::ipc::accounts_handler::TWO_STEP_REQUIRED {
                    // The right password, from a client that cannot ask for
                    // the code: no session (as for a directory user).
                    "second_step_not_supported"
                } else if !well_formed {
                    "invalid_request"
                } else if known {
                    "wrong_password"
                } else {
                    "unknown_user"
                };
                let who = Caller {
                    actor: "unknown".into(),
                    source: caller.source.clone(),
                    label: None,
                };
                audit.record(NewEntry::new(
                    &who,
                    Action::SignInFailed,
                    username,
                    json!({ "reason": reason }),
                    false,
                ));
            }
        },
        Pending::SignOut { username } => {
            // Only the end of a live session is a sign-out.
            if let (Some(name), true) = (username, ok) {
                let who = Caller {
                    actor: name.clone(),
                    source: caller.source.clone(),
                    label: None,
                };
                audit.record(NewEntry::new(
                    &who,
                    Action::SignOut,
                    name,
                    Value::Null,
                    true,
                ));
            }
        }
        Pending::PasswordChange { username } => {
            let who = Caller {
                actor: username.clone().unwrap_or_else(|| caller.actor.clone()),
                source: caller.source.clone(),
                label: None,
            };
            let details = match result {
                Ok(_) => Value::Null,
                Err(error) => error_details(error),
            };
            audit.record(NewEntry::new(
                &who,
                Action::PasswordChanged,
                who.actor.clone(),
                details,
                ok,
            ));
        }
        Pending::Config {
            before,
            failed_action,
            failed_target,
        } => match result {
            Ok(_) => {
                let after = serde_json::to_value(&state.read().await.config).unwrap_or(Value::Null);
                for entry in super::diff::entries(caller, &before, &after) {
                    audit.record(entry);
                }
            }
            Err(error) => audit.record(NewEntry::new(
                caller,
                failed_action,
                failed_target,
                error_details(error),
                false,
            )),
        },
        Pending::PluginCredentials { plugin } => {
            let mut details = json!({ "plugin": plugin, "value": super::REDACTED });
            if let Err(error) = result {
                details.set("error", json!(scrub_text(&error.message)));
            }
            audit.record(NewEntry::new(
                caller,
                Action::SettingChanged,
                "plugins.credentials",
                details,
                ok,
            ));
        }
        Pending::Export {
            camera_name,
            mut details,
        } => {
            match result {
                Ok(job) => {
                    if let Some(job_id) = job.get("job_id") {
                        details.set("job_id", job_id.clone());
                    }
                    // Only when it is: entries of other exports stay as they were.
                    if job.get("watermarked") == Some(&Value::Bool(true)) {
                        details.set("watermarked", json!(true));
                    }
                }
                Err(error) => {
                    details.set("error", json!(scrub_text(&error.message)));
                }
            }
            audit.record(NewEntry::new(
                caller,
                Action::RecordingExported,
                camera_name,
                details,
                ok,
            ));
        }
        Pending::EventDelete { ids } => {
            let target = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            let mut details = json!({ "ids": ids, "count": ids.len() });
            if let Err(error) = result {
                details.set("error", json!(scrub_text(&error.message)));
            }
            audit.record(NewEntry::new(
                caller,
                Action::EventDeleted,
                target,
                details,
                ok,
            ));
        }
        Pending::DiskSpace { items, months } => {
            let mut details = json!({ "items": items, "older_than_months": months });
            if let Err(error) = result {
                details.set("error", json!(scrub_text(&error.message)));
            }
            audit.record(NewEntry::new(
                caller,
                Action::DiskSpaceFreed,
                items.join(", "),
                details,
                ok,
            ));
        }
        Pending::Devices { action, device_id } => {
            let mut details = json!({ "by": "local" });
            let target = match result {
                // A key already revoked, or the role it already has: nothing
                // changed, nothing to record.
                Ok(answer) if answer.get("result") == Some(&json!("no_change")) => return,
                Ok(answer) => {
                    for key in ["role", "list"] {
                        if let Some(value) = answer.get(key) {
                            details.set(key, value.clone());
                        }
                    }
                    answer
                        .get("device_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or(device_id)
                        .unwrap_or_else(|| "devices".to_owned())
                }
                Err(error) => {
                    details.set("error", json!(scrub_text(&error.message)));
                    device_id.unwrap_or_else(|| "devices".to_owned())
                }
            };
            audit.record(NewEntry::new(caller, action, target, details, ok));
        }
    }
}

/// A configuration change NeuroWatch made for `caller` after their request
/// was answered (the official plugins' Enable adds and approves in a job):
/// the entries [`after`] writes for a `method` request (`plugins.add`,
/// `plugins.approve`) that ended with `result`, the configuration `before`
/// it and, when it worked, `after` it. Each entry's details also say `by`
/// (what did it), first.
pub(crate) fn record_config_change(
    audit: &AuditLog,
    caller: &Caller,
    method: &str,
    before: &Value,
    result: Result<&Value, &RpcError>,
    by: &str,
) {
    let marked = |details: Value| match details {
        Value::Object(fields) => {
            let mut out = serde_json::Map::new();
            out.insert("by".into(), json!(by));
            out.extend(fields);
            Value::Object(out)
        }
        Value::Null => json!({ "by": by }),
        other => other,
    };
    match result {
        Ok(after) => {
            for mut entry in super::diff::entries(caller, before, after) {
                entry.details = marked(entry.details);
                audit.record(entry);
            }
        }
        // As `failure` names a failed `plugins.*` request.
        Err(error) => audit.record(NewEntry::new(
            caller,
            Action::SettingChanged,
            method,
            marked(error_details(error)),
            false,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;

    #[tokio::test]
    async fn hot_paths_are_not_audited() {
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            std::env::temp_dir().join(format!("nw-audit-hook-{}.json", uuid::Uuid::new_v4())),
            HwAccelKind::Software,
        )));
        // Held for writing: a `before` that took any lock would wait here.
        let _busy = state.write().await;
        for method in [
            "view.update",
            "view.release",
            "events.wait",
            "events.list",
            "playback.open",
            "playback.frame",
            "viewer.attach",
            "stats.get_performance",
            "stats.stream_health",
            "camera.status_all",
            "camera.set_positions",
            "system.status",
            "config.get",
            "audit.list",
        ] {
            let pending = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                before(method, &json!({}), &state),
            )
            .await;
            assert!(
                matches!(pending, Ok(None)),
                "{method} must not be audited nor wait for a lock"
            );
        }
    }

    /// Snoozing a camera's alerts and changing ignore spots are audited as
    /// configuration changes, with what changed.
    #[tokio::test]
    async fn alert_snoozes_and_ignore_spots_are_audited() {
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            std::env::temp_dir().join(format!("nw-audit-hook-{}.json", uuid::Uuid::new_v4())),
            HwAccelKind::Software,
        )));
        for method in [
            "alerts.snooze",
            "alerts.unsnooze",
            "alerts.add_ignore_spot",
            "alerts.remove_ignore_spot",
        ] {
            assert!(
                matches!(
                    before(method, &json!({"camera_id": "cam-1"}), &state).await,
                    Some(Pending::Config { .. })
                ),
                "{method}"
            );
        }
        assert!(before("alerts.explain", &json!({"event_id": 1}), &state)
            .await
            .is_none());
        let pending = before("alerts.snooze", &json!({"camera_id": "cam-1"}), &state)
            .await
            .unwrap();
        state.write().await.config.alerts.snoozes.insert(
            "cam-1".into(),
            crate::alerts::AlertSnooze { until_ms: 5_000 },
        );
        after(pending, &Caller::system(), &Ok(json!({})), &state).await;
        let audit = Arc::clone(&state.read().await.audit);
        audit.flush().await;
        let entries = {
            let st = state.read().await;
            let db = st.db.lock().unwrap();
            crate::audit::store::list(
                &db,
                &crate::audit::store::Filter {
                    limit: 5,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        assert!(
            entries
                .iter()
                .any(|entry| entry.target == "alerts.snoozes.cam-1.until_ms"),
            "{entries:?}"
        );
    }

    /// A watermarked export says so in its audit entry; any other export's
    /// entry stays as it was.
    #[tokio::test]
    async fn a_watermarked_export_is_audited_as_watermarked() {
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            std::env::temp_dir().join(format!("nw-audit-hook-{}.json", uuid::Uuid::new_v4())),
            HwAccelKind::Software,
        )));
        let audit = Arc::clone(&state.read().await.audit);
        for (job, watermarked) in [
            (json!({"job_id": "a", "watermarked": true}), Some(true)),
            (json!({"job_id": "b"}), None),
        ] {
            let pending = Pending::Export {
                camera_name: "Gate".into(),
                details: json!({"camera_id": "cam"}),
            };
            after(pending, &Caller::system(), &Ok(job), &state).await;
            audit.flush().await;
            let entries = {
                let st = state.read().await;
                let db = st.db.lock().unwrap();
                crate::audit::store::list(
                    &db,
                    &crate::audit::store::Filter {
                        limit: 1,
                        ..Default::default()
                    },
                )
                .unwrap()
            };
            let details: Value = serde_json::from_str(&entries[0].details).unwrap();
            assert_eq!(details["watermarked"].as_bool(), watermarked, "{details}");
        }
    }

    /// Starting an evidence pack is audited as an export of its cameras,
    /// saying it is a pack, with its range, format and job.
    #[tokio::test]
    async fn an_evidence_pack_is_audited_as_an_export_of_its_cameras() {
        let mut config = AppConfig::default();
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://example.invalid/s");
        camera.id = "cam-1".into();
        config.cameras.push(camera);
        let state = Arc::new(RwLock::new(AppState::new(
            config,
            std::env::temp_dir().join(format!("nw-audit-hook-{}.json", uuid::Uuid::new_v4())),
            HwAccelKind::Software,
        )));
        let params = json!({"camera_ids": ["cam-1", "gone"], "start_ms": 1, "end_ms": 2,
            "format": "zip", "path": "/home/someone/Evidence.zip"});
        let Some(pending) = before("export.pack_start", &params, &state).await else {
            panic!("not audited");
        };
        let job = json!({"job_id": "p1", "watermarked": true});
        after(pending, &Caller::system(), &Ok(job), &state).await;
        let audit = Arc::clone(&state.read().await.audit);
        audit.flush().await;
        let entries = {
            let st = state.read().await;
            let db = st.db.lock().unwrap();
            crate::audit::store::list(
                &db,
                &crate::audit::store::Filter {
                    limit: 1,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        assert_eq!(entries[0].target, "Gate, gone");
        let details: Value = serde_json::from_str(&entries[0].details).unwrap();
        assert_eq!(details["kind"], "evidence_pack");
        assert_eq!(details["camera_ids"], json!(["cam-1", "gone"]));
        assert_eq!(details["format"], "zip");
        assert_eq!(details["compatibility"], "h264");
        assert_eq!(details["job_id"], "p1");
        assert_eq!(details["watermarked"], true);
    }

    /// A local admin's changes to the approved devices are audited as that
    /// admin, with what changed; a change that changed nothing is not, and
    /// neither are reading the list or making a pairing code (a code is
    /// never written anywhere).
    #[tokio::test]
    async fn local_changes_to_the_approved_devices_are_audited() {
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            std::env::temp_dir().join(format!("nw-audit-hook-{}.json", uuid::Uuid::new_v4())),
            HwAccelKind::Software,
        )));
        for method in [
            "cloud.devices.list",
            "cloud.devices.pair_code",
            "cloud.devices.pair_cancel",
        ] {
            assert!(
                before(method, &json!({"role": "owner"}), &state)
                    .await
                    .is_none(),
                "{method}"
            );
        }
        let caller = Caller {
            actor: "ann".into(),
            source: String::new(),
            label: None,
        };
        let cases: [(&str, Value, Result<Value, RpcError>); 5] = [
            (
                "cloud.devices.revoke",
                json!({"device_id": "DEV1"}),
                Ok(json!({"result": "accept", "device_id": "DEV1"})),
            ),
            (
                "cloud.devices.set_role",
                json!({"device_id": "DEV2", "role": "admin"}),
                Ok(json!({"result": "accept", "device_id": "DEV2", "role": "admin"})),
            ),
            (
                "cloud.devices.set_role",
                json!({"device_id": "DEV2", "role": "admin"}),
                Ok(json!({"result": "no_change", "device_id": "DEV2", "role": "admin"})),
            ),
            (
                "cloud.devices.reset",
                json!({}),
                Ok(json!({"list": "AAAAAAAAAAAAAAAAAAAAAA", "seq": 0})),
            ),
            (
                "cloud.devices.revoke",
                json!({"device_id": "DEV3"}),
                Err(RpcError::invalid_params("refused: unknown_device")),
            ),
        ];
        for (method, params, result) in cases {
            let pending = before(method, &params, &state).await.unwrap();
            after(pending, &caller, &result, &state).await;
        }
        let audit = Arc::clone(&state.read().await.audit);
        audit.flush().await;
        let mut entries = {
            let st = state.read().await;
            let db = st.db.lock().unwrap();
            crate::audit::store::list(
                &db,
                &crate::audit::store::Filter {
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        entries.reverse();
        let seen: Vec<(String, String, String, Value, &str)> = entries
            .into_iter()
            .map(|entry| {
                (
                    entry.action,
                    entry.actor,
                    entry.target,
                    serde_json::from_str(&entry.details).unwrap(),
                    entry.result,
                )
            })
            .collect();
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert_eq!(
            seen[0],
            (
                "device_revoked".into(),
                "ann".into(),
                "DEV1".into(),
                json!({"by": "local"}),
                "ok"
            )
        );
        assert_eq!(
            seen[1],
            (
                "device_role_changed".into(),
                "ann".into(),
                "DEV2".into(),
                json!({"by": "local", "role": "admin"}),
                "ok"
            )
        );
        assert_eq!(
            seen[2],
            (
                "device_list_reset".into(),
                "ann".into(),
                "devices".into(),
                json!({"by": "local", "list": "AAAAAAAAAAAAAAAAAAAAAA"}),
                "ok"
            )
        );
        assert_eq!(
            (&seen[3].0, &seen[3].2, seen[3].4),
            (&"device_revoked".to_owned(), &"DEV3".to_owned(), "failed")
        );
        assert!(
            seen[3].3["error"]
                .as_str()
                .is_some_and(|error| error.contains("unknown_device")),
            "{:?}",
            seen[3].3
        );
    }

    #[test]
    fn a_name_that_cannot_be_a_user_name_is_never_written() {
        assert_eq!(attempted_name(&json!({"username": " ann "})), "ann");
        assert_eq!(
            attempted_name(&json!({"username": "my password 123!"})),
            "[invalid name]"
        );
        assert_eq!(attempted_name(&json!({})), "[invalid name]");
    }
}
