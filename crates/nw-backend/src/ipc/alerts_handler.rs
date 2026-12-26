//! IPC handler for `alerts.*` ([`crate::alerts`]).
//!
//! Methods:
//!   alerts.get     — {} → {channels, rules, snoozes, ignore_spots, explain_supported}
//!                    (secrets as `KEPT_SECRET`); a rule has `kinds` and `plugins`
//!                    (plugin ids, or "*" for any plugin); `snoozes` lists only
//!                    running ones, `{camera_id: {until_ms}}`
//!   alerts.set     — {channels, rules, snoozes?, ignore_spots?} → the saved settings,
//!                    masked; a secret sent as `KEPT_SECRET` keeps the stored one, and
//!                    `snoozes` / `ignore_spots` left out keep the stored ones
//!   alerts.test    — {channel_id} or {channel} → {ok, error?} after sending a test alert
//!   alerts.history — {limit?} → {deliveries: [Delivery]}, newest first
//!   alerts.desktop — {after?} → {seq, alerts: [DesktopAlert]}; without `after` only `seq`
//!   alerts.explain — {event_id} → {event_id, camera_id, retrospective, fired, summary,
//!                    lines, trace}: why the event did or did not send an alert. From
//!                    the decision kept when it came, else (`retrospective`) worked out
//!                    now against the current settings
//!   alerts.snooze  — {camera_id, duration_sec?} → {camera_id, until_ms, snoozes,
//!                    ignore_spots}: no alerts for the camera for `duration_sec` (default
//!                    an hour, at most 7 days; 0 ends the snooze)
//!   alerts.unsnooze — {camera_id} → {camera_id, until_ms: null, snoozes, ignore_spots}
//!   alerts.add_ignore_spot — {camera_id, object_kind, box: [x1, y1, x2, y2], label?,
//!                    note?} → {spot, snoozes, ignore_spots}: that kind of object in that
//!                    spot sends no alert ("This was nothing")
//!   alerts.remove_ignore_spot — {id, camera_id} → {removed, snoozes, ignore_spots}
//!
//! Snoozes and ignore spots only keep alerts back: recording, live view,
//! detection and the event list go on as before.

use std::sync::Arc;

use nw_core::ipc::RpcError;
use nw_core::json::ValueExt;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::alerts::config::{DEFAULT_SNOOZE_SEC, MAX_SNOOZE_SEC};
use crate::alerts::{AlertChannel, AlertSnooze, AlertsConfig, IgnoreSpot};
use crate::app_state::AppState;

pub struct AlertsHandler {
    state: Arc<RwLock<AppState>>,
}

impl AlertsHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "alerts.get" => {
                let masked = self.state.read().await.config.alerts.masked();
                settings_reply(&masked)
            }
            "alerts.set" => self.set(params).await,
            "alerts.explain" => self.explain(params).await,
            "alerts.snooze" => self.snooze(params).await,
            "alerts.unsnooze" => {
                let camera_id = camera_param(params)?;
                let lists = self
                    .update_alerts(|_, alerts| {
                        alerts.snoozes.remove(&camera_id);
                        Ok(())
                    })
                    .await?
                    .1;
                Ok(with_lists(
                    json!({ "camera_id": camera_id, "until_ms": null }),
                    lists,
                ))
            }
            "alerts.add_ignore_spot" => self.add_ignore_spot(params).await,
            "alerts.remove_ignore_spot" => self.remove_ignore_spot(params).await,
            "alerts.test" => self.test(params).await,
            "alerts.history" => {
                let limit = params["limit"].as_u64().unwrap_or(50).clamp(1, 100) as usize;
                let alerts = Arc::clone(&self.state.read().await.alerts);
                Ok(json!({ "deliveries": alerts.history(limit) }))
            }
            "alerts.desktop" => {
                let after = match &params["after"] {
                    Value::Null => None,
                    value => Some(
                        value
                            .as_u64()
                            .ok_or_else(|| RpcError::invalid_params("'after' must be a number"))?,
                    ),
                };
                let alerts = Arc::clone(&self.state.read().await.alerts);
                let (seq, list) = alerts.desktop_since(after);
                Ok(json!({ "seq": seq, "alerts": list }))
            }
            _ => Err(RpcError::method_not_found()),
        }
    }

    async fn set(&self, params: &Value) -> Result<Value, RpcError> {
        if let Some(rules) = params.get("rules") {
            crate::alerts::config::refuse_removed_kinds(rules).map_err(RpcError::invalid_params)?;
        }
        let mut document = json!({
            "channels": params.get("channels").cloned().unwrap_or(json!([])),
            "rules": params.get("rules").cloned().unwrap_or(json!([])),
        });
        // Clients that know only channels and rules (an older app, the
        // portal, the assistant) leave these out: the stored ones are kept.
        let sent = |key: &str| params.get(key).filter(|value| !value.is_null());
        for key in ["snoozes", "ignore_spots"] {
            if let Some(value) = sent(key) {
                document.set(key, value.clone());
            }
        }
        let mut changes: AlertsConfig = serde_json::from_value(document)
            .map_err(|e| RpcError::invalid_params(format!("Invalid alert settings: {e}")))?;
        let mut st = self.state.write().await;
        if sent("snoozes").is_none() {
            changes.snoozes = st.config.alerts.snoozes.clone();
        }
        if sent("ignore_spots").is_none() {
            changes.ignore_spots = st.config.alerts.ignore_spots.clone();
        }
        changes.prune_snoozes(now_ms());
        let next = st
            .config
            .alerts
            .replaced_by(changes)
            .map_err(RpcError::invalid_params)?;
        let previous = std::mem::replace(&mut st.config.alerts, next);
        if let Err(error) = st.save_config() {
            st.config.alerts = previous;
            return Err(RpcError::internal(error.to_string()));
        }
        tracing::info!(
            channels = st.config.alerts.channels.len(),
            rules = st.config.alerts.rules.len(),
            "Alert settings changed"
        );
        settings_reply(&st.config.alerts.masked())
    }

    async fn test(&self, params: &Value) -> Result<Value, RpcError> {
        let (channel, site, headless, alerts) = {
            let st = self.state.read().await;
            let stored = &st.config.alerts;
            let channel = match (params.get("channel"), params["channel_id"].as_str()) {
                // An unsaved channel; its kept secrets come from the stored one.
                (Some(raw), _) => {
                    let channel: AlertChannel = serde_json::from_value(raw.clone())
                        .map_err(|e| RpcError::invalid_params(format!("Invalid channel: {e}")))?;
                    let probe = AlertsConfig {
                        channels: vec![channel],
                        ..AlertsConfig::default()
                    };
                    stored
                        .replaced_by(probe)
                        .map_err(RpcError::invalid_params)?
                        .channels
                        .remove(0)
                }
                (None, Some(id)) => stored
                    .channels
                    .iter()
                    .find(|c| c.id == id)
                    .cloned()
                    .ok_or_else(|| RpcError::invalid_params("Channel not found"))?,
                (None, None) => return Err(RpcError::invalid_params("Missing 'channel_id'")),
            };
            (
                channel,
                st.config.site_name.clone(),
                st.headless(),
                Arc::clone(&st.alerts),
            )
        };
        Ok(match alerts.test(&channel, &site, headless).await {
            Ok(()) => json!({ "ok": true }),
            Err(error) => json!({ "ok": false, "error": error }),
        })
    }
}

fn now_ms() -> i64 {
    crate::events::now_ms()
}

/// The running snoozes and the ignore spots, as replies carry them.
fn lists(config: &AlertsConfig) -> Value {
    json!({
        "snoozes": config.active_snoozes(now_ms()),
        "ignore_spots": config.ignore_spots,
    })
}

fn with_lists(mut reply: Value, lists: Value) -> Value {
    if let (Some(reply), Value::Object(lists)) = (reply.as_object_mut(), lists) {
        reply.extend(lists);
    }
    reply
}

/// The request's `camera_id`.
fn camera_param(params: &Value) -> Result<String, RpcError> {
    params["camera_id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params("Missing 'camera_id'"))
}

/// A camera the recorder has.
fn known_camera(st: &AppState, camera_id: &str) -> Result<(), RpcError> {
    if st
        .config
        .cameras
        .iter()
        .any(|camera| camera.id == camera_id)
    {
        Ok(())
    } else {
        Err(RpcError::invalid_params("Camera not found"))
    }
}

/// An optional text field, trimmed; empty is none.
fn optional_text(params: &Value, key: &str) -> Result<Option<String>, RpcError> {
    match &params[key] {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.trim().to_owned()).filter(|text| !text.is_empty())),
        _ => Err(RpcError::invalid_params(format!("'{key}' must be text"))),
    }
}

fn settings_reply(config: &AlertsConfig) -> Result<Value, RpcError> {
    let mut value = serde_json::to_value(config).map_err(|e| RpcError::internal(e.to_string()))?;
    value.set("clip_supported", json!(true));
    value.set("explain_supported", json!(true));
    if let Value::Object(lists) = lists(config) {
        for (key, list) in lists {
            value.set(&key, list);
        }
    }
    Ok(value)
}

impl AlertsHandler {
    /// Change the alert settings with `change` and save them; on a refused
    /// change or a failed save nothing changes. What `change` returned, and
    /// the [`lists`] after it.
    async fn update_alerts<T>(
        &self,
        change: impl FnOnce(&AppState, &mut AlertsConfig) -> Result<T, RpcError>,
    ) -> Result<(T, Value), RpcError> {
        let mut st = self.state.write().await;
        let mut next = st.config.alerts.clone();
        let out = change(&st, &mut next)?;
        next.prune_snoozes(now_ms());
        next.validate_quieting().map_err(RpcError::invalid_params)?;
        let previous = std::mem::replace(&mut st.config.alerts, next);
        if let Err(error) = st.save_config() {
            st.config.alerts = previous;
            return Err(RpcError::internal(error.to_string()));
        }
        Ok((out, lists(&st.config.alerts)))
    }

    async fn explain(&self, params: &Value) -> Result<Value, RpcError> {
        let event_id = params["event_id"]
            .as_i64()
            .ok_or_else(|| RpcError::invalid_params("Missing 'event_id'"))?;
        let (alerts, names, config, hub, db) = {
            let st = self.state.read().await;
            let names: std::collections::HashMap<String, String> = st
                .config
                .cameras
                .iter()
                .map(|camera| (camera.id.clone(), camera.name.clone()))
                .collect();
            (
                Arc::clone(&st.alerts),
                names,
                st.config.alerts.clone(),
                Arc::clone(&st.events),
                Arc::clone(&st.db),
            )
        };
        let trace = match alerts.trace(event_id) {
            Some(trace) => trace,
            None => {
                // Older than the decisions kept: explain it against the
                // settings as they are now.
                let _ = hub.flush_async().await;
                let event = tokio::task::spawn_blocking(move || {
                    let conn = db.lock().ok()?;
                    crate::events::store::get(&conn, event_id).ok()?
                })
                .await
                .ok()
                .flatten()
                .ok_or_else(|| RpcError::invalid_params("Event not found"))?;
                crate::alerts::explain_now(&config, &event, now_ms())
            }
        };
        let (summary, lines) = trace.summary(&names);
        Ok(json!({
            "event_id": event_id,
            "camera_id": trace.camera_id,
            "retrospective": trace.retrospective,
            "fired": trace.fired,
            "summary": summary,
            "lines": lines,
            "trace": trace,
        }))
    }

    async fn snooze(&self, params: &Value) -> Result<Value, RpcError> {
        let camera_id = camera_param(params)?;
        let duration_sec = match &params["duration_sec"] {
            Value::Null => DEFAULT_SNOOZE_SEC,
            value => value.as_u64().ok_or_else(|| {
                RpcError::invalid_params("'duration_sec' must be a whole number of seconds")
            })?,
        };
        if duration_sec > MAX_SNOOZE_SEC {
            return Err(RpcError::invalid_params("A snooze lasts at most 7 days"));
        }
        let until_ms = (duration_sec > 0).then(|| now_ms() + (duration_sec as i64) * 1000);
        let lists = self
            .update_alerts(|st, alerts| {
                match until_ms {
                    Some(until_ms) => {
                        known_camera(st, &camera_id)?;
                        alerts
                            .snoozes
                            .insert(camera_id.clone(), AlertSnooze { until_ms });
                    }
                    None => {
                        alerts.snoozes.remove(&camera_id);
                    }
                }
                Ok(())
            })
            .await?
            .1;
        tracing::info!(camera = %camera_id, duration_sec, "Camera alerts snoozed");
        Ok(with_lists(
            json!({ "camera_id": camera_id, "until_ms": until_ms }),
            lists,
        ))
    }

    async fn add_ignore_spot(&self, params: &Value) -> Result<Value, RpcError> {
        let camera_id = camera_param(params)?;
        let object_kind = params["object_kind"]
            .as_str()
            .and_then(nw_core::event::EventKind::parse)
            .ok_or_else(|| RpcError::invalid_params("Missing or unknown 'object_kind'"))?;
        let area: [f32; 4] = serde_json::from_value(params["box"].clone()).map_err(|_| {
            RpcError::invalid_params("'box' must be [x1, y1, x2, y2], each from 0 to 1")
        })?;
        let mut spot = IgnoreSpot {
            id: String::new(),
            camera_id: camera_id.clone(),
            object_kind,
            label: optional_text(params, "label")?,
            area,
            note: optional_text(params, "note")?,
            created_at_ms: Some(now_ms()),
        };
        let (spot, lists) = self
            .update_alerts(move |st, alerts| {
                known_camera(st, &camera_id)?;
                spot.id = loop {
                    let hex = uuid::Uuid::new_v4().simple().to_string();
                    let id = format!("spot-{}", hex.get(..8).unwrap_or(&hex));
                    if !alerts.ignore_spots.iter().any(|other| other.id == id) {
                        break id;
                    }
                };
                spot.validate().map_err(RpcError::invalid_params)?;
                alerts.ignore_spots.push(spot.clone());
                Ok(spot)
            })
            .await?;
        tracing::info!(camera = %spot.camera_id, spot = %spot.id, "Alert ignore spot added");
        Ok(with_lists(json!({ "spot": spot }), lists))
    }

    async fn remove_ignore_spot(&self, params: &Value) -> Result<Value, RpcError> {
        let camera_id = camera_param(params)?;
        let id = params["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?
            .to_owned();
        let stored = {
            let st = self.state.read().await;
            st.config
                .alerts
                .ignore_spots
                .iter()
                .find(|spot| spot.id == id)
                .map(|spot| spot.camera_id.clone())
        };
        match stored {
            None => {
                let st = self.state.read().await;
                return Ok(with_lists(
                    json!({ "removed": false }),
                    lists(&st.config.alerts),
                ));
            }
            Some(owner) if owner != camera_id => {
                return Err(RpcError::invalid_params(
                    "This ignore spot belongs to another camera",
                ));
            }
            Some(_) => {}
        }
        let (removed, lists) = self
            .update_alerts(|_, alerts| {
                let before = alerts.ignore_spots.len();
                alerts
                    .ignore_spots
                    .retain(|spot| !(spot.id == id && spot.camera_id == camera_id));
                Ok(alerts.ignore_spots.len() < before)
            })
            .await?;
        Ok(with_lists(json!({ "removed": removed }), lists))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::KEPT_SECRET;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;

    fn handler() -> (AlertsHandler, Arc<RwLock<AppState>>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nw-alerts-{}.json", uuid::Uuid::new_v4()));
        let state = Arc::new(RwLock::new(AppState::with_database(
            AppConfig::default(),
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        (AlertsHandler::new(Arc::clone(&state)), state, path)
    }

    #[tokio::test]
    async fn settings_are_saved_validated_and_returned_without_secrets() {
        let (handler, state, path) = handler();
        let settings = json!({
            "channels": [{"id": "bot", "name": "Family", "kind": "telegram",
                          "bot_token": "123456:ABCDEFGHIJKLMNOPQRSTUVWXYZ", "chat_id": "-100", "attach_clip": true},
                         {"id": "desk", "name": "Desktop", "kind": "desktop"}],
            "rules": [{"id": "r", "name": "Motion", "kinds": ["motion"], "channels": ["bot", "desk"]}]
        });
        let saved = handler.dispatch("alerts.set", &settings).await.unwrap();
        assert_eq!(saved["channels"][0]["bot_token"], KEPT_SECRET);
        assert_eq!(saved["clip_supported"], true);
        assert_eq!(saved["channels"][0]["attach_clip"], true);
        assert_eq!(saved["channels"][1]["attach_clip"], false);
        let read = handler.dispatch("alerts.get", &json!({})).await.unwrap();
        assert_eq!(read, saved);
        // Sending the masked settings back keeps the token.
        handler.dispatch("alerts.set", &read).await.unwrap();
        let stored = state.read().await.config.alerts.clone();
        assert!(matches!(&stored.channels[0].target,
            crate::alerts::ChannelTarget::Telegram { bot_token, .. } if bot_token.starts_with("123456:")));
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("\"alerts\""));
        // Invalid settings change nothing.
        let mut bad = read.clone();
        bad["rules"][0]["channels"] = json!(["nope"]);
        assert!(handler.dispatch("alerts.set", &bad).await.is_err());
        assert_eq!(state.read().await.config.alerts, stored);
        let mut bad = read.clone();
        bad["channels"][0]["attach_clip"] = json!("yes");
        assert!(handler.dispatch("alerts.set", &bad).await.is_err());
        assert_eq!(state.read().await.config.alerts, stored);
        // A desktop test lands in the desktop list.
        let (seq_before, _) = state.read().await.alerts.desktop_since(None);
        let tested = handler
            .dispatch("alerts.test", &json!({"channel_id": "desk"}))
            .await
            .unwrap();
        assert_eq!(tested, json!({"ok": true}));
        let desktop = handler
            .dispatch("alerts.desktop", &json!({"after": seq_before}))
            .await
            .unwrap();
        assert_eq!(desktop["alerts"].as_array().map(Vec::len), Some(1));
        let history = handler
            .dispatch("alerts.history", &json!({}))
            .await
            .unwrap();
        assert_eq!(history["deliveries"][0]["test"], true);
        let _ = std::fs::remove_file(&path);
    }
    fn with_camera() -> (AlertsHandler, Arc<RwLock<AppState>>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nw-alerts-{}.json", uuid::Uuid::new_v4()));
        let mut config = AppConfig::default();
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://cam.invalid/1");
        camera.id = "cam-1".into();
        config.cameras.push(camera);
        config.alerts = serde_json::from_value(json!({
            "channels": [{"id": "desk", "name": "Desktop", "kind": "desktop"}],
            "rules": [{"id": "r", "name": "Motion", "kinds": ["motion"], "channels": ["desk"]}]
        }))
        .unwrap();
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        (AlertsHandler::new(Arc::clone(&state)), state, path)
    }

    fn on_disk(path: &std::path::Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_camera_is_snoozed_for_an_hour_and_unsnoozed() {
        let (handler, state, path) = with_camera();
        let before = now_ms();
        let reply = handler
            .dispatch("alerts.snooze", &json!({"camera_id": "cam-1"}))
            .await
            .unwrap();
        let until = reply["until_ms"].as_i64().unwrap();
        assert!((before + 3_600_000..=now_ms() + 3_600_000).contains(&until));
        assert_eq!(reply["snoozes"]["cam-1"]["until_ms"], until);
        assert_eq!(reply["ignore_spots"], json!([]));
        let read = handler.dispatch("alerts.get", &json!({})).await.unwrap();
        assert_eq!(read["snoozes"]["cam-1"]["until_ms"], until);
        assert_eq!(read["explain_supported"], true);
        assert_eq!(
            on_disk(&path)["alerts"]["snoozes"]["cam-1"]["until_ms"],
            until
        );
        // Zero ends it, and so does unsnooze (twice is fine).
        let cleared = handler
            .dispatch(
                "alerts.snooze",
                &json!({"camera_id": "cam-1", "duration_sec": 0}),
            )
            .await
            .unwrap();
        assert_eq!(
            (cleared["until_ms"].clone(), cleared["snoozes"].clone()),
            (Value::Null, json!({}))
        );
        handler
            .dispatch(
                "alerts.snooze",
                &json!({"camera_id": "cam-1", "duration_sec": 60}),
            )
            .await
            .unwrap();
        for _ in 0..2 {
            let reply = handler
                .dispatch("alerts.unsnooze", &json!({"camera_id": "cam-1"}))
                .await
                .unwrap();
            assert_eq!(reply["snoozes"], json!({}));
            assert_eq!(reply["until_ms"], Value::Null);
        }
        assert!(state.read().await.config.alerts.snoozes.is_empty());
        assert!(on_disk(&path)["alerts"].get("snoozes").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_snooze_is_refused_for_an_unknown_camera_or_a_bad_length() {
        let (handler, state, path) = with_camera();
        for params in [
            json!({"camera_id": "cam-9"}),
            json!({}),
            json!({"camera_id": ""}),
            json!({"camera_id": "cam-1", "duration_sec": MAX_SNOOZE_SEC + 1}),
            json!({"camera_id": "cam-1", "duration_sec": -1}),
            json!({"camera_id": "cam-1", "duration_sec": "1h"}),
        ] {
            assert!(
                handler.dispatch("alerts.snooze", &params).await.is_err(),
                "{params}"
            );
        }
        assert!(state.read().await.config.alerts.snoozes.is_empty());
        assert!(handler
            .dispatch(
                "alerts.snooze",
                &json!({"camera_id": "cam-1", "duration_sec": MAX_SNOOZE_SEC})
            )
            .await
            .is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_ended_snooze_is_left_out_and_dropped_on_the_next_change() {
        let (handler, state, path) = with_camera();
        state
            .write()
            .await
            .config
            .alerts
            .snoozes
            .insert("cam-1".into(), AlertSnooze { until_ms: 1 });
        let read = handler.dispatch("alerts.get", &json!({})).await.unwrap();
        assert_eq!(read["snoozes"], json!({}));
        handler
            .dispatch("alerts.unsnooze", &json!({"camera_id": "cam-9"}))
            .await
            .unwrap();
        assert!(
            state.read().await.config.alerts.snoozes.is_empty(),
            "pruned"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn ignore_spots_are_added_with_an_id_and_removed_by_their_camera() {
        let (handler, state, path) = with_camera();
        let added = handler
            .dispatch(
                "alerts.add_ignore_spot",
                &json!({"camera_id": "cam-1", "object_kind": "object", "label": " Person ",
                        "box": [0.1, 0.2, 0.4, 0.6], "note": "flag"}),
            )
            .await
            .unwrap();
        let spot = &added["spot"];
        let id = spot["id"].as_str().unwrap().to_owned();
        assert!(id.starts_with("spot-") && id.len() == 13, "{id}");
        assert_eq!(spot["label"], "Person");
        assert_eq!(spot["object_kind"], "object");
        assert!(spot["created_at_ms"].as_i64().unwrap() > 0);
        assert_eq!(added["ignore_spots"][0]["id"], id.as_str());
        assert_eq!(
            on_disk(&path)["alerts"]["ignore_spots"][0]["id"],
            id.as_str()
        );
        let read = handler.dispatch("alerts.get", &json!({})).await.unwrap();
        assert_eq!(read["ignore_spots"], added["ignore_spots"]);
        // Refused: a bad box, a kind that is not activity, an unknown camera.
        for params in [
            json!({"camera_id": "cam-1", "object_kind": "object", "box": [0.5, 0.2, 0.4, 0.6]}),
            json!({"camera_id": "cam-1", "object_kind": "object", "box": [0.1, 0.2]}),
            json!({"camera_id": "cam-1", "object_kind": "disk_low", "box": [0.1, 0.2, 0.4, 0.6]}),
            json!({"camera_id": "cam-1", "object_kind": "nope", "box": [0.1, 0.2, 0.4, 0.6]}),
            json!({"camera_id": "cam-9", "object_kind": "motion", "box": [0.1, 0.2, 0.4, 0.6]}),
            json!({"camera_id": "cam-1", "object_kind": "motion", "box": [0.1, 0.2, 0.4, 0.6], "label": 5}),
        ] {
            assert!(
                handler
                    .dispatch("alerts.add_ignore_spot", &params)
                    .await
                    .is_err(),
                "{params}"
            );
        }
        assert_eq!(state.read().await.config.alerts.ignore_spots.len(), 1);
        // Removing names the spot's camera.
        assert!(handler
            .dispatch(
                "alerts.remove_ignore_spot",
                &json!({"id": id, "camera_id": "cam-2"})
            )
            .await
            .is_err());
        assert!(handler
            .dispatch("alerts.remove_ignore_spot", &json!({"id": id}))
            .await
            .is_err());
        let removed = handler
            .dispatch(
                "alerts.remove_ignore_spot",
                &json!({"id": id, "camera_id": "cam-1"}),
            )
            .await
            .unwrap();
        assert_eq!(
            (removed["removed"].clone(), removed["ignore_spots"].clone()),
            (json!(true), json!([]))
        );
        let again = handler
            .dispatch(
                "alerts.remove_ignore_spot",
                &json!({"id": id, "camera_id": "cam-1"}),
            )
            .await
            .unwrap();
        assert_eq!(again["removed"], false);
        assert!(on_disk(&path)["alerts"].get("ignore_spots").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn saving_channels_and_rules_keeps_snoozes_and_spots() {
        let (handler, state, path) = with_camera();
        handler
            .dispatch("alerts.snooze", &json!({"camera_id": "cam-1"}))
            .await
            .unwrap();
        handler
            .dispatch(
                "alerts.add_ignore_spot",
                &json!({"camera_id": "cam-1", "object_kind": "motion", "box": [0.1, 0.2, 0.4, 0.6]}),
            )
            .await
            .unwrap();
        // What the app, the portal and the assistant send: channels and rules only.
        let settings = json!({
            "channels": [{"id": "desk", "name": "Desktop", "kind": "desktop"}],
            "rules": [{"id": "r2", "name": "Tamper", "kinds": ["tamper"], "channels": ["desk"]}]
        });
        let saved = handler.dispatch("alerts.set", &settings).await.unwrap();
        assert_eq!(saved["rules"][0]["id"], "r2");
        assert!(saved["snoozes"]["cam-1"]["until_ms"].is_i64());
        assert_eq!(saved["ignore_spots"].as_array().map(Vec::len), Some(1));
        {
            let st = state.read().await;
            assert_eq!(st.config.alerts.snoozes.len(), 1);
            assert_eq!(st.config.alerts.ignore_spots.len(), 1);
        }
        // Sent, they replace the stored ones (and are validated).
        let mut cleared = settings.clone();
        cleared["snoozes"] = json!({});
        cleared["ignore_spots"] = json!([]);
        handler.dispatch("alerts.set", &cleared).await.unwrap();
        {
            let st = state.read().await;
            assert!(
                st.config.alerts.snoozes.is_empty() && st.config.alerts.ignore_spots.is_empty()
            );
        }
        let mut bad = settings;
        bad["ignore_spots"] = json!([{"id": "spot-1", "camera_id": "cam-1",
                                      "object_kind": "motion", "box": [0.9, 0.2, 0.4, 0.6]}]);
        assert!(handler.dispatch("alerts.set", &bad).await.is_err());
        assert!(state.read().await.config.alerts.ignore_spots.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_event_is_explained_from_its_decision_or_later() {
        let (handler, state, path) = with_camera();
        let (hub, alerts, config) = {
            let st = state.read().await;
            (
                Arc::clone(&st.events),
                Arc::clone(&st.alerts),
                st.config.alerts.clone(),
            )
        };
        // Decided as it came: the kept decision.
        let motion = hub.start(crate::events::NewEvent::new(
            Some("cam-1".into()),
            nw_core::event::EventKind::Motion,
            nw_core::event::EventSource::Builtin,
        ));
        alerts.route(
            &config,
            &std::collections::HashMap::new(),
            &motion,
            None,
            std::time::Instant::now(),
        );
        let reply = handler
            .dispatch("alerts.explain", &json!({"event_id": motion.id}))
            .await
            .unwrap();
        assert_eq!(reply["retrospective"], false);
        assert_eq!(reply["fired"], true);
        assert_eq!(reply["camera_id"], "cam-1");
        assert_eq!(
            reply["summary"],
            "An alert was sent by “Motion” to Desktop."
        );
        assert_eq!(reply["trace"]["rules"][0]["outcome"], "fired");
        // Not decided here (no decision kept): explained against today's settings.
        let tamper = hub.start(crate::events::NewEvent::new(
            Some("cam-1".into()),
            nw_core::event::EventKind::Tamper,
            nw_core::event::EventSource::Onvif,
        ));
        let reply = handler
            .dispatch("alerts.explain", &json!({"event_id": tamper.id}))
            .await
            .unwrap();
        assert_eq!(reply["retrospective"], true);
        assert_eq!(reply["fired"], false);
        let summary = reply["summary"].as_str().unwrap();
        assert!(
            summary.starts_with("Explained now against the current alert settings"),
            "{summary}"
        );
        assert!(
            summary.ends_with("No alert rule covers Camera tampering on Gate."),
            "{summary}"
        );
        // A snoozed camera: decided as it came. (An event explained later
        // says nothing about a snooze of now.)
        handler
            .dispatch("alerts.snooze", &json!({"camera_id": "cam-1"}))
            .await
            .unwrap();
        let later = hub.start(crate::events::NewEvent::new(
            Some("cam-1".into()),
            nw_core::event::EventKind::Motion,
            nw_core::event::EventSource::Builtin,
        ));
        let snoozed = state.read().await.config.alerts.clone();
        alerts.route(
            &snoozed,
            &std::collections::HashMap::new(),
            &later,
            None,
            std::time::Instant::now(),
        );
        let reply = handler
            .dispatch("alerts.explain", &json!({"event_id": later.id}))
            .await
            .unwrap();
        assert_eq!(reply["trace"]["event_outcome"]["outcome"], "snoozed");
        assert!(reply["summary"].as_str().unwrap().contains("snoozed until"));
        // Unknown or missing ids.
        assert!(handler
            .dispatch("alerts.explain", &json!({"event_id": 999_999}))
            .await
            .is_err());
        assert!(handler
            .dispatch("alerts.explain", &json!({}))
            .await
            .is_err());
        let _ = std::fs::remove_file(&path);
    }
}
