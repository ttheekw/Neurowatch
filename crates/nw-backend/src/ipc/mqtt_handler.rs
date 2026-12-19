//! IPC handler for `mqtt.*` ([`crate::mqtt`]).
//!
//! Methods (administrators, like every unlisted method):
//!   mqtt.get    — {} → {config (password as `KEPT_SECRET`), status}
//!   mqtt.set    — MqttConfig → the same as `mqtt.get`; a password sent as
//!                 `KEPT_SECRET` keeps the stored one; reconnects at once
//!   mqtt.status — {} → MqttStatus {state off|connecting|connected|error, detail?, broker?}
//!                 plus `credentials_without_tls`, also in the `status` of
//!                 `mqtt.get`/`mqtt.set`: whether the saved settings have a
//!                 user name or password with TLS off
//!                 ([`MqttConfig::credentials_without_tls`]), read from the
//!                 saved settings on every call, whether MQTT is on or not
//!   mqtt.test   — MqttConfig (unsaved) → {ok, error?, certificate_fingerprint?}
//!                 after trying to connect; the fingerprint (SHA-256) is of a
//!                 broker certificate that was refused. No login was sent to
//!                 it, and nothing trusts it until `mqtt.set` has it in
//!                 `fingerprint`

use std::sync::Arc;

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::mqtt::{MqttConfig, MqttService, MqttStatus};

pub struct MqttHandler {
    state: Arc<RwLock<AppState>>,
}

impl MqttHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "mqtt.get" => Ok(self.current().await),
            "mqtt.status" => {
                let reply = status(&*self.state.read().await);
                serde_json::to_value(reply).map_err(|e| RpcError::internal(e.to_string()))
            }
            "mqtt.set" => self.set(params).await,
            "mqtt.test" => {
                let config = {
                    let st = self.state.read().await;
                    st.config
                        .mqtt
                        .replaced_by(parse(params)?)
                        .map_err(RpcError::invalid_params)?
                };
                if config.host.is_empty() {
                    return Err(RpcError::invalid_params("Enter the MQTT broker's address"));
                }
                Ok(match MqttService::test(&config).await {
                    Ok(()) => json!({ "ok": true }),
                    Err(failure) => match failure.certificate {
                        Some(fingerprint) => json!({
                            "ok": false,
                            "error": failure.error,
                            "certificate_fingerprint": fingerprint,
                        }),
                        None => json!({ "ok": false, "error": failure.error }),
                    },
                })
            }
            _ => Err(RpcError::method_not_found()),
        }
    }

    async fn current(&self) -> Value {
        let st = self.state.read().await;
        json!({ "config": st.config.mqtt.masked(), "status": status(&st) })
    }

    async fn set(&self, params: &Value) -> Result<Value, RpcError> {
        let changes = parse(params)?;
        let mqtt = {
            let mut st = self.state.write().await;
            let next = st
                .config
                .mqtt
                .replaced_by(changes)
                .map_err(RpcError::invalid_params)?;
            let previous = std::mem::replace(&mut st.config.mqtt, next);
            if let Err(error) = st.save_config() {
                st.config.mqtt = previous;
                return Err(RpcError::internal(error.to_string()));
            }
            tracing::info!(
                enabled = st.config.mqtt.enabled,
                discovery = st.config.mqtt.discovery,
                "MQTT settings changed"
            );
            Arc::clone(&st.mqtt)
        };
        mqtt.reconfigured();
        Ok(self.current().await)
    }
}

/// The connection state, and whether the saved login goes to the broker without TLS.
#[derive(serde::Serialize)]
struct StatusReply {
    #[serde(flatten)]
    status: MqttStatus,
    credentials_without_tls: bool,
}

/// Read from the saved settings on every call, so it follows `mqtt.set` at
/// once, while MQTT is off too (like the settings form's warning).
fn status(st: &AppState) -> StatusReply {
    StatusReply {
        status: st.mqtt.status(),
        credentials_without_tls: st.config.mqtt.credentials_without_tls(),
    }
}

fn parse(params: &Value) -> Result<MqttConfig, RpcError> {
    let raw = params.get("config").unwrap_or(params);
    serde_json::from_value(raw.clone())
        .map_err(|e| RpcError::invalid_params(format!("Invalid MQTT settings: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::mqtt::config::KEPT_SECRET;
    use crate::pipeline::hwaccel::HwAccelKind;

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn handler() -> (MqttHandler, Arc<RwLock<AppState>>, Cleanup) {
        let path = std::env::temp_dir().join(format!("nw-mqtt-{}.json", uuid::Uuid::new_v4()));
        let state = Arc::new(RwLock::new(AppState::with_database(
            AppConfig::default(),
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        (MqttHandler::new(Arc::clone(&state)), state, Cleanup(path))
    }

    #[tokio::test]
    async fn settings_are_saved_checked_and_returned_without_the_password() {
        let (handler, state, _dir) = handler();
        let settings = json!({"enabled": true, "host": "broker.local", "username": "nw", "password": "s3cret"});
        let saved = handler.dispatch("mqtt.set", &settings).await.unwrap();
        assert_eq!(saved["config"]["password"], KEPT_SECRET);
        assert_eq!(saved["config"]["topic_prefix"], "neurowatch");
        assert_eq!(state.read().await.config.mqtt.password, "s3cret");
        // Sent back as read, the password is kept.
        let read = handler.dispatch("mqtt.get", &json!({})).await.unwrap();
        handler.dispatch("mqtt.set", &read["config"]).await.unwrap();
        assert_eq!(state.read().await.config.mqtt.password, "s3cret");
        let bad = json!({"enabled": true, "host": ""});
        assert!(handler.dispatch("mqtt.set", &bad).await.is_err());
        assert!(state.read().await.config.mqtt.enabled);
    }

    #[tokio::test]
    async fn a_trust_change_needs_the_password_again_to_save_or_test() {
        let (handler, state, _dir) = handler();
        let pinned = ["AB"; 32].join(":");
        let settings = json!({
            "enabled": true, "host": "127.0.0.1", "port": 1, "tls": true,
            "fingerprint": pinned, "username": "nw", "password": "s3cret"
        });
        handler.dispatch("mqtt.set", &settings).await.unwrap();
        let read = handler.dispatch("mqtt.get", &json!({})).await.unwrap()["config"].clone();

        let mut cleared = read.clone();
        cleared["fingerprint"] = json!("");
        for method in ["mqtt.set", "mqtt.test"] {
            let refused = handler.dispatch(method, &cleared).await.unwrap_err();
            assert!(
                refused.message.contains("password again"),
                "{method}: {refused:?}"
            );
        }
        assert_eq!(
            state.read().await.config.mqtt.fingerprint,
            pinned,
            "nothing saved"
        );

        let mut plain = read.clone();
        plain["tls"] = json!(false);
        let refused = handler.dispatch("mqtt.set", &plain).await.unwrap_err();
        assert!(
            refused.message.contains("without an encrypted connection"),
            "{refused:?}"
        );
        assert!(state.read().await.config.mqtt.tls);

        // An unrelated edit keeps the stored password; typed again, a trust change is saved.
        let mut topics = read.clone();
        topics["topic_prefix"] = json!("site-a");
        handler.dispatch("mqtt.set", &topics).await.unwrap();
        assert_eq!(state.read().await.config.mqtt.password, "s3cret");
        cleared["password"] = json!("typed");
        handler.dispatch("mqtt.set", &cleared).await.unwrap();
        let saved = state.read().await.config.mqtt.clone();
        assert!(saved.fingerprint.is_empty() && saved.password == "typed");
    }

    /// `mqtt.status`, and the `status` of `mqtt.get` and of the `mqtt.set`
    /// reply, which must agree.
    async fn statuses(handler: &MqttHandler, set: &Value) -> [Value; 3] {
        let saved = handler.dispatch("mqtt.set", set).await.unwrap();
        let status = handler.dispatch("mqtt.status", &json!({})).await.unwrap();
        let read = handler.dispatch("mqtt.get", &json!({})).await.unwrap();
        [status, read["status"].clone(), saved["status"].clone()]
    }

    async fn login_without_tls(handler: &MqttHandler, set: Value) -> bool {
        let [status, read, saved] = statuses(handler, &set).await;
        assert_eq!(status, read, "{set}");
        assert_eq!(status, saved, "{set}");
        let text = status.to_string();
        assert!(
            !text.contains("s3cret") && !text.contains("\"nw\""),
            "{text}"
        );
        status["credentials_without_tls"]
            .as_bool()
            .unwrap_or_else(|| panic!("always a boolean: {status}"))
    }

    #[tokio::test]
    async fn the_status_says_when_a_login_is_saved_without_tls() {
        let (handler, _state, _dir) = handler();
        let on = |extra: Value| {
            let mut settings = json!({"enabled": true, "host": "broker.local"});
            for (key, value) in extra.as_object().unwrap() {
                settings[key] = value.clone();
            }
            settings
        };
        let cases = [
            (json!({"username": "nw", "password": "s3cret"}), true),
            (json!({"password": "s3cret"}), true),
            (json!({"username": "nw"}), true),
            (json!({}), false),
            (
                json!({"tls": true, "username": "nw", "password": "s3cret"}),
                false,
            ),
        ];
        for (extra, expected) in cases {
            let settings = on(extra);
            assert_eq!(
                login_without_tls(&handler, settings.clone()).await,
                expected,
                "{settings}"
            );
        }
        // Like the settings form's warning, the saved settings count while
        // MQTT is off too: turning it on would send them so.
        let off = json!({"enabled": false, "host": "broker.local", "username": "nw", "password": "s3cret"});
        assert!(login_without_tls(&handler, off).await);
        assert!(!login_without_tls(&handler, json!({"enabled": false})).await);
    }

    #[tokio::test]
    async fn an_unconfigured_recorder_reports_false_with_the_usual_fields() {
        let (handler, _state, _dir) = handler();
        let status = handler.dispatch("mqtt.status", &json!({})).await.unwrap();
        assert_eq!(
            status,
            json!({"state": "off", "credentials_without_tls": false})
        );
        let read = handler.dispatch("mqtt.get", &json!({})).await.unwrap();
        assert_eq!(read["status"], status);
    }

    #[tokio::test]
    async fn the_status_follows_each_save_and_keeps_its_fields() {
        let (handler, state, _dir) = handler();
        let plain = json!({"enabled": true, "host": "broker.local", "username": "nw", "password": "s3cret"});
        handler.dispatch("mqtt.set", &plain).await.unwrap();
        // The connection loop is not running here; its state is reported as set.
        let mqtt = Arc::clone(&state.read().await.mqtt);
        mqtt.set_status_for_test("connected", None, Some("broker.local:1883".into()));
        let status = handler.dispatch("mqtt.status", &json!({})).await.unwrap();
        assert_eq!(
            status,
            json!({"state": "connected", "broker": "broker.local:1883", "credentials_without_tls": true})
        );

        // Turning TLS on keeps the saved password and clears the flag at once,
        // before the connection loop has seen the change.
        let mut read = handler.dispatch("mqtt.get", &json!({})).await.unwrap()["config"].clone();
        read["tls"] = json!(true);
        let saved = handler.dispatch("mqtt.set", &read).await.unwrap();
        assert_eq!(saved["status"]["credentials_without_tls"], false);
        assert_eq!(saved["status"]["state"], "connected");
        let status = handler.dispatch("mqtt.status", &json!({})).await.unwrap();
        assert_eq!(status["credentials_without_tls"], false);

        // Off again (the password typed again), then without a login.
        read["tls"] = json!(false);
        read["password"] = json!("typed");
        handler.dispatch("mqtt.set", &read).await.unwrap();
        mqtt.set_status_for_test(
            "error",
            Some("Could not reach".into()),
            Some("broker.local:1883".into()),
        );
        let status = handler.dispatch("mqtt.status", &json!({})).await.unwrap();
        assert_eq!(
            status,
            json!({
                "state": "error", "detail": "Could not reach", "broker": "broker.local:1883",
                "credentials_without_tls": true
            })
        );
        read["username"] = json!("");
        read["password"] = json!("");
        let saved = handler.dispatch("mqtt.set", &read).await.unwrap();
        assert_eq!(saved["status"]["credentials_without_tls"], false);
        let status = handler.dispatch("mqtt.status", &json!({})).await.unwrap();
        assert_eq!(status["credentials_without_tls"], false);
    }

    #[tokio::test]
    async fn a_test_reports_an_unreachable_broker() {
        let (handler, _state, _dir) = handler();
        let reply = handler
            .dispatch(
                "mqtt.test",
                &json!({"enabled": true, "host": "127.0.0.1", "port": 1}),
            )
            .await
            .unwrap();
        assert_eq!(reply["ok"], false);
        assert!(reply["error"].as_str().unwrap().contains("Could not reach"));
    }

    /// The certificate of a broker that is not trusted comes back with the
    /// failed test, and testing stores nothing.
    #[tokio::test]
    async fn a_failed_test_names_the_refused_certificate_and_saves_nothing() {
        let (handler, state, _cleanup) = handler();
        let made = rcgen::generate_simple_self_signed(vec!["broker".into()]).unwrap();
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![made.cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(made.key_pair.serialize_der().into()),
        )
        .unwrap();
        let broker = crate::mqtt::test_broker::start_tls(server).await;
        let mut settings = json!({"host": "127.0.0.1", "port": broker.port, "tls": true,
            "username": "nw", "password": "s3cret"});
        let failed = handler.dispatch("mqtt.test", &settings).await.unwrap();
        assert_eq!(failed["ok"], false);
        let presented = crate::camera_tls::fingerprint(made.cert.der());
        assert_eq!(failed["certificate_fingerprint"], presented.as_str());
        assert!(!failed.to_string().contains("s3cret"));
        assert_eq!(broker.connects(), 0);
        assert!(state.read().await.config.mqtt.is_default());

        settings["fingerprint"] = failed["certificate_fingerprint"].clone();
        let passed = handler.dispatch("mqtt.test", &settings).await.unwrap();
        assert_eq!(passed, json!({"ok": true}));
        assert!(state.read().await.config.mqtt.is_default());
    }
}
