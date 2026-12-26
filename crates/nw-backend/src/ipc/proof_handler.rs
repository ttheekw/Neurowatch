//! IPC handler for `recording.proof.*` ([`crate::recording::proof`]): the
//! daily recording proof's settings, and the on-demand "Test my system"
//! check, which runs as a background job so no request waits for it.
//!
//! Methods (administrators only, `accounts::access`):
//!   recording.proof.config.get  — {} → {config, channels, timezone, last_digest}
//!   recording.proof.config.set  — {enabled?, send_time?, include_clock_check?,
//!                                  channel_ids?} → as `config.get`
//!   recording.proof.start       — {window?: "yesterday" | "last_24h" (default),
//!                                  verify_playback? (true), check_clocks? (true),
//!                                  send_digest? (false)} → {job_id, already_running}
//!   recording.proof.status      — {} → {job: ProofJob | null}
//!   recording.proof.cancel      — {job_id?} → {cancelled}
//!   recording.proof.last_report — {} → {report: ProofReport | null, last_digest}
//!   recording.proof.send_digest — {} → the latest report's digest, sent as a
//!                                  test through the digest's channels

use std::sync::Arc;
use std::time::Duration;

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::recording::proof::{runner, DailyProofConfig, ProofOptions, Window};

/// The longest `recording.proof.send_digest` waits for its deliveries (each
/// channel gives up after 12 s on its own).
const SEND_TIMEOUT: Duration = Duration::from_secs(20);

pub struct ProofHandler {
    state: Arc<RwLock<AppState>>,
}

impl ProofHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "recording.proof.config.get" => self.config_get().await,
            "recording.proof.config.set" => self.config_set(params).await,
            "recording.proof.start" => self.start(params).await,
            "recording.proof.status" => {
                let service = Arc::clone(&self.state.read().await.proof);
                Ok(json!({ "job": service.job() }))
            }
            "recording.proof.cancel" => {
                let id =
                    match params.get("job_id") {
                        None | Some(Value::Null) => None,
                        Some(value) => Some(value.as_u64().ok_or_else(|| {
                            RpcError::invalid_params("'job_id' must be a number")
                        })?),
                    };
                let service = Arc::clone(&self.state.read().await.proof);
                Ok(json!({ "cancelled": service.cancel(id) }))
            }
            "recording.proof.last_report" => {
                let service = Arc::clone(&self.state.read().await.proof);
                Ok(json!({
                    "report": service.last_report(),
                    "last_digest": service.last_digest(),
                }))
            }
            "recording.proof.send_digest" => self.send_digest().await,
            _ => Err(RpcError::method_not_found()),
        }
    }

    async fn config_get(&self) -> Result<Value, RpcError> {
        let st = self.state.read().await;
        Ok(config_reply(&st))
    }

    async fn config_set(&self, params: &Value) -> Result<Value, RpcError> {
        let Some(changes) = params.as_object() else {
            return Err(RpcError::invalid_params("Settings must be an object"));
        };
        for key in changes.keys() {
            if !matches!(
                key.as_str(),
                "enabled" | "send_time" | "include_clock_check" | "channel_ids"
            ) {
                return Err(RpcError::invalid_params(format!("Unknown setting '{key}'")));
            }
        }
        let mut st = self.state.write().await;
        let mut merged = match serde_json::to_value(&st.config.daily_proof) {
            Ok(Value::Object(fields)) => fields,
            Ok(_) => return Err(RpcError::internal("Daily proof settings are not an object")),
            Err(e) => return Err(RpcError::internal(e.to_string())),
        };
        for (key, value) in changes {
            merged.insert(key.clone(), value.clone());
        }
        let next: DailyProofConfig = serde_json::from_value(Value::Object(merged))
            .map_err(|e| RpcError::invalid_params(format!("Invalid daily proof settings: {e}")))?;
        let channel_ids: Vec<&str> = st
            .config
            .alerts
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect();
        let next = next
            .validated(&channel_ids)
            .map_err(RpcError::invalid_params)?;
        let previous = std::mem::replace(&mut st.config.daily_proof, next);
        if let Err(error) = st.save_config() {
            st.config.daily_proof = previous;
            return Err(RpcError::internal(error.to_string()));
        }
        tracing::info!(
            enabled = st.config.daily_proof.enabled,
            send_time = %st.config.daily_proof.send_time,
            "Daily recording proof settings changed"
        );
        Ok(config_reply(&st))
    }

    async fn start(&self, params: &Value) -> Result<Value, RpcError> {
        let flag = |key: &str, default: bool| -> Result<bool, RpcError> {
            match params.get(key) {
                None | Some(Value::Null) => Ok(default),
                Some(value) => value.as_bool().ok_or_else(|| {
                    RpcError::invalid_params(format!("'{key}' must be true or false"))
                }),
            }
        };
        let window = match params.get("window") {
            None | Some(Value::Null) => Window::Last24h,
            Some(value) => value.as_str().and_then(Window::parse).ok_or_else(|| {
                RpcError::invalid_params("'window' must be \"yesterday\" or \"last_24h\"")
            })?,
        };
        let options = ProofOptions {
            window,
            verify_playback: flag("verify_playback", true)?,
            check_clocks: flag("check_clocks", true)?,
        };
        let send = flag("send_digest", false)?;
        let service = Arc::clone(&self.state.read().await.proof);
        Ok(
            match runner::start(Arc::clone(&self.state), service, options, send) {
                Ok(id) => json!({ "job_id": id, "already_running": false }),
                Err(id) => json!({ "job_id": id, "already_running": true }),
            },
        )
    }

    async fn send_digest(&self) -> Result<Value, RpcError> {
        let service = Arc::clone(&self.state.read().await.proof);
        let report = service
            .last_report()
            .ok_or_else(|| RpcError::invalid_params("There is no report yet; run a check first"))?;
        let outcome = tokio::time::timeout(
            SEND_TIMEOUT,
            runner::send_digest(&self.state, &report, true),
        )
        .await
        .map_err(|_| RpcError::internal("The digest is still being sent; see Recently sent"))?;
        serde_json::to_value(outcome).map_err(|e| RpcError::internal(e.to_string()))
    }
}

/// The settings, the alert channels they can name (no secrets), the time
/// zone the send time is in, and the latest digest.
fn config_reply(st: &AppState) -> Value {
    let channels: Vec<Value> = st
        .config
        .alerts
        .channels
        .iter()
        .map(|channel| {
            json!({
                "id": channel.id,
                "name": channel.name,
                "kind": channel.target.kind(),
                "enabled": channel.enabled,
            })
        })
        .collect();
    json!({
        "config": st.config.daily_proof,
        "channels": channels,
        "timezone": crate::local_time::effective(),
        "last_digest": st.proof.last_digest(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;

    fn handler() -> (ProofHandler, Arc<RwLock<AppState>>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nw-proof-{}.json", uuid::Uuid::new_v4()));
        let mut config = AppConfig::default();
        config.alerts = serde_json::from_value(json!({
            "channels": [
                {"id": "desk", "name": "This computer", "kind": "desktop"},
                {"id": "bot", "name": "Family", "kind": "telegram",
                 "bot_token": "123456:ABCDEFGHIJKLMNOPQRSTUVWXYZ", "chat_id": "-100"}
            ]
        }))
        .unwrap();
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        (ProofHandler::new(Arc::clone(&state)), state, path)
    }

    #[tokio::test]
    async fn settings_are_read_checked_and_saved() {
        let (handler, state, path) = handler();
        let read = handler
            .dispatch("recording.proof.config.get", &json!({}))
            .await
            .unwrap();
        assert_eq!(read["config"]["enabled"], false);
        assert_eq!(read["config"]["send_time"], "08:00");
        assert_eq!(read["channels"][1]["kind"], "telegram");
        assert!(
            !read.to_string().contains("ABCDEFGH"),
            "channel secrets are never returned"
        );
        assert!(read["timezone"]["utc_offset_minutes"].is_number());
        let saved = handler
            .dispatch(
                "recording.proof.config.set",
                &json!({"enabled": true, "send_time": "07:30", "channel_ids": ["bot"]}),
            )
            .await
            .unwrap();
        assert_eq!(saved["config"]["enabled"], true);
        assert_eq!(saved["config"]["send_time"], "07:30");
        assert_eq!(saved["config"]["include_clock_check"], true, "unchanged");
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk["daily_proof"]["channel_ids"], json!(["bot"]));
        // Refused settings change nothing.
        for bad in [
            json!({"send_time": "25:00"}),
            json!({"send_time": 800}),
            json!({"channel_ids": ["nope"]}),
            json!({"enabled": "yes"}),
            json!({"color": "red"}),
            json!("on"),
        ] {
            let refused = handler.dispatch("recording.proof.config.set", &bad).await;
            assert_eq!(refused.unwrap_err().code, -32602, "{bad}");
        }
        assert_eq!(state.read().await.config.daily_proof.send_time, "07:30");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_check_runs_in_the_background_and_its_report_is_kept() {
        let (handler, _state, path) = handler();
        let empty = handler
            .dispatch("recording.proof.last_report", &json!({}))
            .await
            .unwrap();
        assert_eq!(empty["report"], Value::Null);
        assert!(handler
            .dispatch("recording.proof.send_digest", &json!({}))
            .await
            .is_err());
        for bad in [json!({"window": "week"}), json!({"verify_playback": "yes"})] {
            assert!(handler
                .dispatch("recording.proof.start", &bad)
                .await
                .is_err());
        }
        let started = handler
            .dispatch(
                "recording.proof.start",
                &json!({"window": "yesterday", "check_clocks": false}),
            )
            .await
            .unwrap();
        let id = started["job_id"].as_u64().unwrap();
        let mut job = Value::Null;
        for _ in 0..200 {
            job = handler
                .dispatch("recording.proof.status", &json!({}))
                .await
                .unwrap()["job"]
                .clone();
            if job["state"] != "running" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(job["id"], id);
        assert_eq!(job["state"], "done", "{job}");
        assert_eq!(job["window"], "yesterday");
        assert!(job["report"]["summary"]
            .as_str()
            .unwrap()
            .starts_with("No cameras are set up."));
        let last = handler
            .dispatch("recording.proof.last_report", &json!({}))
            .await
            .unwrap();
        assert_eq!(last["report"], job["report"]);
        assert_eq!(
            handler
                .dispatch("recording.proof.cancel", &json!({}))
                .await
                .unwrap()["cancelled"],
            false
        );
        // The digest of that report, through its channels (the desktop one
        // works; the Telegram bot's token is not real).
        handler
            .dispatch(
                "recording.proof.config.set",
                &json!({"channel_ids": ["desk"]}),
            )
            .await
            .unwrap();
        let sent = handler
            .dispatch("recording.proof.send_digest", &json!({}))
            .await
            .unwrap();
        assert_eq!(sent["test"], true);
        assert_eq!(sent["deliveries"].as_array().unwrap().len(), 1);
        assert_eq!(sent["deliveries"][0]["channel_id"], "desk");
        assert_eq!(sent["deliveries"][0]["ok"], true);
        let read = handler
            .dispatch("recording.proof.config.get", &json!({}))
            .await
            .unwrap();
        assert_eq!(read["last_digest"]["summary"], job["report"]["summary"]);
        assert!(handler
            .dispatch("recording.proof.nope", &json!({}))
            .await
            .is_err());
        let _ = std::fs::remove_file(&path);
    }
}
