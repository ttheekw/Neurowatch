//! IPC handler for `events.*` and `motion.*` ([`crate::events`],
//! [`crate::onvif_events`]).
//!
//! Methods:
//!   events.list        — {camera_ids?, kinds?, choices?, from_ms?, to_ms?, before_ms?, before_id?,
//!                         unacknowledged?, ongoing?, search?, objects?, zones?, min_score?,
//!                         time_from?, time_to?, sort?, before_score?, limit?}
//!                         → {events: [EventRecord]}, newest first.
//!                         `choices` (`kind:<kind>`: events of that kind no plugin raised,
//!                         `plugin:<id>` / `plugin:*`: a plugin's, any plugin's) replaces `kinds`.
//!                         `objects`: what a plugin detected, by its name ("Person"); `zones`:
//!                         zone ids; `min_score`: 0..1; `time_from`/`time_to`: "HH:MM" on the
//!                         recorder's clock, each day (wrapping past midnight when `time_from`
//!                         is later), by when the event started; `sort`: "time" (newest first)
//!                         or "score" (highest first, unscored last; paging also sends the
//!                         last event's `before_score`, null when it had none).
//!                         An event a plugin raised carries `plugin: {id, name}` (its `detail` is
//!                         the plugin's label); one stored by an older recorder as person, vehicle
//!                         or animal reads as kind `object`, `legacy: true`, `detail` "Person" …
//!   events.sources     — {} → {groups, kinds, cameras: {id: {onvif, onvif_assumed, plugins,
//!                         objects?, zones?: [{id, name?}]}}, list_filters}
//!                         (what a rule or a filter can name: [`crate::event_sources`]; `objects`
//!                         and `zones`: what the camera's events named, with its own zones,
//!                         left out when there are none;
//!                         `list_filters`: the `events.list` filters past the first ones)
//!   events.get         — {id} → EventRecord + current matching zone_names
//!   events.open        — {} → {events: [EventRecord]} still going on
//!   events.wait        — {after?, boot?, timeout_ms?} → {boot, seq, reset, notices: [EventNotice]}
//!   events.acknowledge — {ids, acknowledged?} → {changed}
//!   events.delete      — {ids} → {deleted}
//!   events.bookmark    — {camera_id?, time_ms?, end_ms?, note?, kept?} → EventRecord
//!                        (`end_ms`: a span up to a day; `kept`: never delete its footage)
//!   events.update_bookmark — {id, note?, kept?} → EventRecord (`note` null clears it)
//!   motion.configure   — {camera_id, source?, sensitivity?, cooldown_sec?, min_duration_sec?,
//!                         zones?} → the camera's motion settings
//!   motion.status      — {} → {cameras: {id: {source, onvif?, kinds: [kind], active: [kind]}}}
//!                         (`kinds`: what the camera has reported, from its topics)
//!   camera.onvif.detect — {id} → {device_url, events, pull_point, ptz} (stored on the camera)
//!
//! `events.wait` is a long poll: it answers as soon as there is a notice
//! after `after`, or empty after `timeout_ms` (at most 25 s). Without
//! `after` it only returns the cursor. `reset` means the cursor belongs to
//! another backend run or is too old: list again, then continue from `seq`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use nw_core::camera::{CameraMotionConfig, MotionSource};
use nw_core::event::{EventKind, EventSource};
use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::event_sources;
use crate::events::{self, store, EventHub, NewEvent};
use crate::onvif_events;
use nw_core::json::ValueExt;

pub struct EventsHandler {
    state: Arc<RwLock<AppState>>,
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|e| RpcError::internal(e.to_string()))
}

/// Longest span a bookmark covers.
const MAX_BOOKMARK_SPAN_MS: i64 = 24 * 60 * 60 * 1000;

/// A bookmark's note: printable, at most 500 characters; blank is none.
fn bookmark_note(value: &Value) -> Result<Option<String>, RpcError> {
    let text = match value {
        Value::Null => return Ok(None),
        Value::String(text) => text,
        _ => return Err(RpcError::invalid_params("'note' must be text")),
    };
    let note: String = text.chars().filter(|c| !c.is_control()).take(500).collect();
    let note = note.trim();
    Ok((!note.is_empty()).then(|| note.to_owned()))
}

/// Give an event record a plugin raised its `plugin: {id, name}` (the name
/// the plugin is known by, else its id); its `detail` stays the plugin's label.
fn name_plugin(event: &mut Value, names: &HashMap<String, String>) {
    if event.at("source") != "plugin" {
        return;
    }
    let Some(id) = event.at("topic").as_str().map(str::to_owned) else {
        return;
    };
    let name: String = names
        .get(&id)
        .unwrap_or(&id)
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    event.set("plugin", json!({"id": id, "name": name}));
}

fn ids(params: &Value) -> Result<Vec<i64>, RpcError> {
    let ids = params
        .at("ids")
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("Missing 'ids'"))?;
    ids.iter()
        .map(|id| {
            id.as_i64()
                .ok_or_else(|| RpcError::invalid_params("'ids' must be numbers"))
        })
        .collect()
}

/// A list of 1-to-64-character names (`objects`, `zones`), at most
/// [`store::MAX_NAMED`], blanks dropped.
fn names(value: &Value, name: &str) -> Result<Vec<String>, RpcError> {
    let names: Vec<String> = strings(value, name)?
        .into_iter()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .collect();
    if names.len() > store::MAX_NAMED || names.iter().any(|text| text.chars().count() > 64) {
        return Err(RpcError::invalid_params(format!(
            "'{name}' takes at most {} names of at most 64 characters",
            store::MAX_NAMED
        )));
    }
    Ok(names)
}

/// A score from 0 to 1, or nothing.
fn score(value: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    match value {
        Value::Null => Ok(None),
        value => value
            .as_f64()
            .filter(|score| (0.0..=1.0).contains(score))
            .map(|score| Some(score as f32))
            .ok_or_else(|| RpcError::invalid_params(format!("'{name}' must be from 0 to 1"))),
    }
}

/// `time_from` and `time_to`, "HH:MM" each, both or neither.
fn time_of_day(params: &Value) -> Result<Option<store::TimeOfDay>, RpcError> {
    let clock = |name: &str| match params.at(name) {
        Value::Null => Ok(None),
        Value::String(text) => store::TimeOfDay::parse_clock(text)
            .map(Some)
            .ok_or_else(|| {
                RpcError::invalid_params(format!("'{name}' must be a time of day, \"HH:MM\""))
            }),
        _ => Err(RpcError::invalid_params(format!(
            "'{name}' must be a time of day, \"HH:MM\""
        ))),
    };
    match (clock("time_from")?, clock("time_to")?) {
        (Some(from), Some(to)) => Ok(Some(store::TimeOfDay { from, to })),
        (None, None) => Ok(None),
        _ => Err(RpcError::invalid_params(
            "'time_from' and 'time_to' go together",
        )),
    }
}

fn strings(value: &Value, name: &str) -> Result<Vec<String>, RpcError> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| RpcError::invalid_params(format!("'{name}' must be strings")))
            })
            .collect(),
        _ => Err(RpcError::invalid_params(format!("'{name}' must be a list"))),
    }
}

impl EventsHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "events.list" => self.list(params).await,
            "events.sources" => self.sources().await,
            "events.get" => self.get(params).await,
            "events.open" => self.open().await,
            "events.wait" => self.wait(params).await,
            "events.acknowledge" => self.acknowledge(params).await,
            "events.delete" => self.delete(params).await,
            "events.bookmark" => self.bookmark(params).await,
            "events.update_bookmark" => self.update_bookmark(params).await,
            "events.thumbnail" => self.thumbnail(params).await,
            "snapshot.capture" => self.snapshot(params).await,
            "motion.configure" => self.motion_configure(params).await,
            "motion.status" => self.motion_status(params).await,
            "camera.onvif.detect" => self.onvif_detect(params).await,
            _ => Err(RpcError::method_not_found()),
        }
    }

    async fn hub(&self) -> Arc<EventHub> {
        Arc::clone(&self.state.read().await.events)
    }

    /// Resolve ids before dispatch: a thumbnail's internal get and mutations
    /// must not bypass the accounts gate. Check an entire batch before any
    /// acknowledgement or deletion can change the database.
    pub(crate) async fn authorize_ids(
        &self,
        session: &crate::accounts::Session,
        method: &str,
        params: &Value,
    ) -> Result<(), RpcError> {
        if session.cameras.is_empty() {
            return Ok(());
        }
        let event_ids = match method {
            "events.get" | "events.thumbnail" | "events.update_bookmark" => vec![params
                .at("id")
                .as_i64()
                .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?],
            "events.acknowledge" | "events.delete" => ids(params)?,
            _ => return Ok(()),
        };
        self.flush_events().await?;
        let session = session.clone();
        let denied = self
            .with_db(move |conn| {
                for id in event_ids {
                    if let Some(event) = store::get(conn, id)? {
                        if event
                            .camera_id
                            .as_deref()
                            .is_some_and(|id| !session.sees(id))
                        {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            })
            .await?;
        if denied {
            return Err(RpcError {
                code: super::handler::NOT_ALLOWED as i32,
                message: "You may not access this camera's events".into(),
                data: None,
            });
        }
        Ok(())
    }

    async fn flush_events(&self) -> Result<(), RpcError> {
        self.hub()
            .await
            .flush_async()
            .await
            .map_err(RpcError::internal)
    }

    /// Run a database call off the async workers.
    async fn with_db<T: Send + 'static>(
        &self,
        work: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, RpcError> {
        let db = Arc::clone(&self.state.read().await.db);
        tokio::task::spawn_blocking(move || {
            let conn = db
                .lock()
                .map_err(|_| RpcError::internal("The events database is unavailable"))?;
            work(&conn).map_err(|e| RpcError::internal(e.to_string()))
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?
    }

    async fn list(&self, params: &Value) -> Result<Value, RpcError> {
        let search = match &params.at("search") {
            Value::Null => None,
            Value::String(text) if text.chars().count() <= 200 => {
                let text = text.trim().to_lowercase();
                (!text.is_empty()).then_some(text)
            }
            _ => {
                return Err(RpcError::invalid_params(
                    "'search' must be text (at most 200 characters)",
                ))
            }
        };
        let ongoing = match &params.at("ongoing") {
            Value::Null => None,
            Value::Bool(value) => Some(*value),
            _ => return Err(RpcError::invalid_params("'ongoing' must be a boolean")),
        };
        let search_cameras = if let Some(query) = &search {
            self.state
                .read()
                .await
                .config
                .cameras
                .iter()
                .filter(|c| c.name.to_lowercase().contains(query))
                .map(|c| c.id.clone())
                .collect()
        } else {
            Vec::new()
        };
        let kinds = strings(params.at("kinds"), "kinds")?
            .iter()
            .map(|name| {
                // person, vehicle and animal (removed kinds) find what older
                // recorders stored under them: objects.
                EventKind::parse_any(name)
                    .ok_or_else(|| RpcError::invalid_params(format!("Unknown event kind '{name}'")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let choices = strings(params.at("choices"), "choices")?
            .iter()
            .map(|text| store::Choice::parse(text).map_err(RpcError::invalid_params))
            .collect::<Result<Vec<_>, _>>()?;
        if choices.len() > 64 {
            return Err(RpcError::invalid_params("At most 64 'choices'"));
        }
        let before = match (
            params.at("before_ms").as_i64(),
            params.at("before_id").as_i64(),
        ) {
            (Some(ts), Some(id)) => Some((ts, id)),
            (None, None) => None,
            _ => {
                return Err(RpcError::invalid_params(
                    "'before_ms' and 'before_id' go together",
                ))
            }
        };
        let order = match params.at("sort") {
            Value::Null => store::Order::Time,
            Value::String(sort) if sort == "time" => store::Order::Time,
            Value::String(sort) if sort == "score" => store::Order::Score,
            _ => {
                return Err(RpcError::invalid_params(
                    "'sort' must be \"time\" or \"score\"",
                ))
            }
        };
        let filter = store::Filter {
            objects: names(params.at("objects"), "objects")?,
            zones: names(params.at("zones"), "zones")?,
            min_score: score(params.at("min_score"), "min_score")?,
            time_of_day: time_of_day(params)?,
            order,
            before_score: score(params.at("before_score"), "before_score")?,
            cameras: strings(params.at("camera_ids"), "camera_ids")?,
            kinds,
            choices,
            from_ms: params.at("from_ms").as_i64(),
            to_ms: params.at("to_ms").as_i64(),
            before,
            unacknowledged_only: params.at("unacknowledged").as_bool().unwrap_or(false),
            ongoing,
            search,
            search_cameras,
            source: match &params.at("source") {
                Value::Null => None,
                Value::String(name) => Some(EventSource::parse(name).ok_or_else(|| {
                    RpcError::invalid_params(format!("Unknown event source '{name}'"))
                })?),
                _ => return Err(RpcError::invalid_params("'source' must be text")),
            },
            topic: match &params.at("topic") {
                Value::Null => None,
                Value::String(topic) if topic.len() <= 256 => Some(topic.clone()),
                _ => return Err(RpcError::invalid_params("'topic' must be text")),
            },
            limit: params
                .at("limit")
                .as_u64()
                .map_or(100, |limit| limit.min(u64::from(store::MAX_LIST)) as u32),
        };
        // The writer may not have stored the newest changes yet.
        self.flush_events().await?;
        let events = self.with_db(move |conn| store::list(conn, &filter)).await?;
        let names = self.plugin_names().await;
        let mut events = to_value(&events)?;
        for event in events.as_array_mut().into_iter().flatten() {
            name_plugin(event, &names);
        }
        Ok(json!({ "events": events }))
    }

    /// `events.sources`, with what each camera's events named (objects and
    /// zones) beside its own zones, and the `events.list` filters there are.
    async fn sources(&self) -> Result<Value, RpcError> {
        let (mut answer, configured) = {
            let state = self.state.read().await;
            let configured: HashMap<String, Vec<(String, String)>> = state
                .config
                .cameras
                .iter()
                .chain(&state.config.cameras_over_limit)
                .map(|camera| {
                    let zones = camera
                        .motion
                        .zones
                        .iter()
                        .filter(|zone| zone.kind != nw_core::camera::ZoneKind::Exclude)
                        .map(|zone| (zone.id.clone(), zone.name.trim().to_owned()))
                        .collect();
                    (camera.id.clone(), zones)
                })
                .collect();
            (event_sources::answer(&state), configured)
        };
        // History that cannot be read leaves out only what it named.
        let seen = match self.with_db(store::seen).await {
            Ok(seen) => seen,
            Err(error) => {
                tracing::warn!(error = %error.message, "Events: the objects and zones seen could not be read");
                store::Seen::default()
            }
        };
        if let Some(cameras) = answer.get_mut("cameras").and_then(Value::as_object_mut) {
            for (id, entry) in cameras.iter_mut() {
                let objects: Vec<&String> = seen
                    .objects
                    .get(id)
                    .into_iter()
                    .flatten()
                    .take(store::MAX_NAMED)
                    .collect();
                let mut zones: Vec<Value> = Vec::new();
                let mut listed = std::collections::HashSet::new();
                for (zone, name) in configured.get(id).into_iter().flatten() {
                    if listed.insert(zone.as_str()) {
                        zones.push(if name.is_empty() {
                            json!({"id": zone})
                        } else {
                            json!({"id": zone, "name": name})
                        });
                    }
                }
                for zone in seen.zones.get(id).into_iter().flatten() {
                    if listed.insert(zone.as_str()) {
                        zones.push(json!({"id": zone}));
                    }
                }
                zones.truncate(store::MAX_NAMED);
                // A camera with neither keeps the answer it had before.
                if !objects.is_empty() {
                    entry.set("objects", json!(objects));
                }
                if !zones.is_empty() {
                    entry.set("zones", Value::Array(zones));
                }
            }
        }
        answer.set("list_filters", json!(store::LIST_FILTERS));
        Ok(answer)
    }

    /// Plugin id → name, for the events a plugin raised.
    async fn plugin_names(&self) -> HashMap<String, String> {
        let st = self.state.read().await;
        st.plugins.plugin_names(&st.config.plugins)
    }

    async fn get(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .at("id")
            .as_i64()
            .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?;
        self.flush_events().await?;
        let event = self
            .with_db(move |conn| store::get(conn, id))
            .await?
            .ok_or_else(|| RpcError::invalid_params("Event not found"))?;
        let mut answer = to_value(&event)?;
        // Current names are selection-only metadata; never enlarge bulk history
        // or expose another camera's zones. No state guard survives a DB await.
        let names = {
            let state = self.state.read().await;
            state
                .config
                .cameras
                .iter()
                .find(|camera| Some(&camera.id) == event.camera_id.as_ref())
                .map(|camera| {
                    camera
                        .motion
                        .zones
                        .iter()
                        .filter(|zone| event.zones.contains(&zone.id))
                        .take(32)
                        .map(|zone| (zone.id.clone(), zone.name.clone()))
                        .collect::<std::collections::BTreeMap<_, _>>()
                })
                .unwrap_or_default()
        };
        answer.set("zone_names", to_value(&names)?);
        name_plugin(&mut answer, &self.plugin_names().await);
        Ok(answer)
    }

    async fn snapshot(&self, params: &Value) -> Result<Value, RpcError> {
        use base64::Engine as _;
        let id = params
            .at("camera_id")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing camera_id"))?;
        let (camera, pictures, watermark) = {
            let state = self.state.read().await;
            (
                state
                    .config
                    .cameras
                    .iter()
                    .find(|c| c.id == id)
                    .cloned()
                    .ok_or_else(|| RpcError::invalid_params("Camera not found"))?,
                Arc::clone(&state.snapshots),
                crate::export::watermark::for_camera(
                    &state.config,
                    id,
                    &crate::export::watermark::user_of(params),
                    events::now_ms(),
                    crate::export::watermark::Made::Snapshot,
                ),
            )
        };
        let picture = pictures
            .capture_picture(camera)
            .await
            .map_err(RpcError::internal)?;
        // The watermark goes on the final JPEG, after the masks: it never
        // hides less of a masked camera than the masks do.
        let jpeg = stamp_snapshot(picture.jpeg, watermark).await?;
        // `aspect`: the camera picture's width / height. Another shape than
        // 16:9 is centred between black bars, which a drawing editor leaves
        // out so its coordinates are the camera picture's.
        Ok(
            json!({"jpeg_b64":base64::engine::general_purpose::STANDARD.encode(jpeg),
            "mime":"image/jpeg", "width":640, "height":360, "aspect":picture.aspect,
            "captured_ms":events::now_ms()}),
        )
    }

    async fn thumbnail(&self, params: &Value) -> Result<Value, RpcError> {
        use base64::Engine as _;
        use std::io::Read as _;
        let record = self.get(params).await?;
        let Some(relative) = record.at("thumbnail").as_str() else {
            return Ok(json!({"available":false}));
        };
        let path = crate::snapshot::thumbnail_path(relative).map_err(RpcError::invalid_params)?;
        let jpeg = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
            if std::fs::symlink_metadata(&path)
                .map_err(|_| "Event picture is unavailable")?
                .file_type()
                .is_symlink()
            {
                return Err("Invalid event picture".into());
            }
            let file = std::fs::File::open(path).map_err(|_| "Event picture is unavailable")?;
            let mut data = Vec::new();
            file.take(crate::snapshot::MAX_JPEG_BYTES as u64 + 1)
                .read_to_end(&mut data)
                .map_err(|_| "Event picture is unreadable")?;
            if data.len() > crate::snapshot::MAX_JPEG_BYTES || !data.starts_with(&[255, 216]) {
                return Err("Invalid event picture".into());
            }
            Ok(data)
        })
        .await
        .map_err(|_| RpcError::internal("Event picture worker stopped"))?
        .map_err(RpcError::internal)?;
        Ok(
            json!({"available":true, "mime":"image/jpeg", "jpeg_b64":base64::engine::general_purpose::STANDARD.encode(jpeg)}),
        )
    }

    async fn open(&self) -> Result<Value, RpcError> {
        let names = self.plugin_names().await;
        let mut events = to_value(&self.hub().await.open_events())?;
        for event in events.as_array_mut().into_iter().flatten() {
            name_plugin(event, &names);
        }
        Ok(json!({ "events": events }))
    }

    async fn wait(&self, params: &Value) -> Result<Value, RpcError> {
        let timeout = Duration::from_millis(params.at("timeout_ms").as_u64().unwrap_or(20_000))
            .min(events::MAX_WAIT);
        let hub = self.hub().await;
        let result = hub
            .wait(
                params.at("boot").as_str(),
                params.at("after").as_u64(),
                timeout,
            )
            .await;
        let names = self.plugin_names().await;
        let mut notices = to_value(&result.notices)?;
        for notice in notices.as_array_mut().into_iter().flatten() {
            if let Some(event) = notice.get_mut("event") {
                name_plugin(event, &names);
            }
        }
        Ok(json!({
            "boot": result.boot,
            "seq": result.seq,
            "reset": result.reset,
            "notices": notices,
        }))
    }

    async fn acknowledge(&self, params: &Value) -> Result<Value, RpcError> {
        let ids = ids(params)?;
        let open_ids = ids.clone();
        let acknowledged = params.at("acknowledged").as_bool().unwrap_or(true);
        self.flush_events().await?;
        let changed = self
            .with_db(move |conn| store::acknowledge(conn, &ids, acknowledged))
            .await?;
        // Keep live snapshots and later end notices in step with the DB.
        let hub = self.hub().await;
        for id in open_ids {
            hub.update(id, |event| event.acknowledged = acknowledged);
        }
        Ok(json!({ "changed": changed }))
    }

    async fn delete(&self, params: &Value) -> Result<Value, RpcError> {
        let ids = ids(params)?;
        let count = ids.len();
        self.flush_events().await?;
        let thumbnails = self.with_db(move |conn| store::delete(conn, &ids)).await?;
        events::remove_thumbnails(thumbnails).await;
        Ok(json!({ "deleted": count }))
    }

    async fn bookmark(&self, params: &Value) -> Result<Value, RpcError> {
        let camera_id = match &params.at("camera_id") {
            Value::Null => None,
            Value::String(id) => {
                if !self
                    .state
                    .read()
                    .await
                    .config
                    .cameras
                    .iter()
                    .any(|c| &c.id == id)
                {
                    return Err(RpcError::invalid_params("Camera not found"));
                }
                Some(id.clone())
            }
            _ => return Err(RpcError::invalid_params("'camera_id' must be a string")),
        };
        let note = bookmark_note(params.at("note"))?;
        let kept = match &params.at("kept") {
            Value::Null => false,
            value => value
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params("'kept' must be a boolean"))?,
        };
        let mut event = NewEvent::new(camera_id, EventKind::Bookmark, EventSource::User).kept(kept);
        if let Some(note) = note {
            event = event.detail(note);
        }
        let at = match &params.at("time_ms") {
            Value::Null => events::now_ms(),
            value => value
                .as_i64()
                .filter(|at| *at >= 0)
                .ok_or_else(|| RpcError::invalid_params("'time_ms' must be a time"))?,
        };
        let end = match &params.at("end_ms") {
            Value::Null => None,
            value => Some(
                value
                    .as_i64()
                    .filter(|end| *end > at && *end - at <= MAX_BOOKMARK_SPAN_MS)
                    .ok_or_else(|| {
                        RpcError::invalid_params("A bookmark ends after it starts, within a day")
                    })?,
            ),
        };
        let hub = self.hub().await;
        let record = match end {
            None => hub.instant(event, at),
            Some(end) => {
                let started = hub.start_at(event, at);
                hub.end_at(started.id, end).unwrap_or(started)
            }
        };
        if kept {
            tracing::info!(id = record.id, camera_id = ?record.camera_id, "Bookmark keeps its footage");
        }
        to_value(&record)
    }

    async fn update_bookmark(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .at("id")
            .as_i64()
            .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?;
        let note = match params.get("note") {
            None => None,
            Some(value) => Some(bookmark_note(value)?),
        };
        let kept = match params.get("kept") {
            None => None,
            Some(value) => Some(
                value
                    .as_bool()
                    .ok_or_else(|| RpcError::invalid_params("'kept' must be a boolean"))?,
            ),
        };
        self.flush_events().await?;
        let record = self
            .with_db(move |conn| {
                store::edit_bookmark(conn, id, note.as_ref().map(|n| n.as_deref()), kept)
            })
            .await?
            .ok_or_else(|| RpcError::invalid_params("Bookmark not found"))?;
        if let Some(kept) = kept {
            tracing::info!(id, kept, "Bookmark footage protection changed");
        }
        self.hub().await.changed(record.clone());
        to_value(&record)
    }

    async fn motion_configure(&self, params: &Value) -> Result<Value, RpcError> {
        let camera_id = params
            .at("camera_id")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'camera_id'"))?;
        let mut st = self.state.write().await;
        let cam = st
            .config
            .cameras
            .iter_mut()
            .find(|c| c.id == camera_id)
            .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
        let mut motion = cam.motion.clone();
        apply_motion_params(&mut motion, params)?;
        cam.motion = motion.clone();
        st.save_config()
            .map_err(|e| RpcError::internal(e.to_string()))?;
        st.onvif_events.kick();
        tracing::info!(cam_id = %camera_id, source = ?motion.effective_source(), "Motion settings changed");
        to_value(&motion)
    }

    async fn motion_status(&self, params: &Value) -> Result<Value, RpcError> {
        let camera_id = params
            .get("camera_id")
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| RpcError::invalid_params("'camera_id' must be a string"))
            })
            .transpose()?;
        let include_preview = params
            .get("include_preview")
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| RpcError::invalid_params("'include_preview' must be a boolean"))
            })
            .transpose()?
            .unwrap_or(false);
        if include_preview && camera_id.is_none() {
            return Err(RpcError::invalid_params(
                "Choose one camera for an analysis preview",
            ));
        }
        let (cameras, hub, onvif) = {
            let st = self.state.read().await;
            let cameras: Vec<(String, MotionSource)> = st
                .config
                .cameras
                .iter()
                .filter(|c| camera_id.is_none_or(|id| id == c.id))
                .map(|c| (c.id.clone(), c.motion.effective_source()))
                .collect();
            (
                cameras,
                Arc::clone(&st.events),
                Arc::clone(&st.onvif_events),
            )
        };
        let mut active: HashMap<String, Vec<&'static str>> = HashMap::new();
        for event in hub.open_events() {
            if let Some(camera) = event.camera_id {
                active.entry(camera).or_default().push(event.kind.as_str());
            }
        }
        let cameras: serde_json::Map<String, Value> = cameras
            .into_iter()
            .map(|(id, source)| {
                let camera_status = source.uses_onvif().then(|| onvif.status(&id)).flatten();
                // What the camera reports, as event kinds (its topics name them).
                let mut kinds: Vec<&'static str> = camera_status
                    .iter()
                    .flat_map(|status| status.topics.iter())
                    .filter_map(|topic| onvif_events::tracker::classify(topic))
                    .map(EventKind::as_str)
                    .collect();
                kinds.sort_unstable();
                kinds.dedup();
                let status = json!({
                    "source":source,"onvif":camera_status,"kinds":kinds,
                    "active":active.remove(&id).unwrap_or_default(),
                });
                (id, status)
            })
            .collect();
        Ok(json!({ "cameras": cameras }))
    }

    async fn onvif_detect(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .at("id")
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?;
        let cam = self
            .state
            .read()
            .await
            .config
            .cameras
            .iter()
            .find(|c| c.id == id)
            .cloned()
            .ok_or_else(|| RpcError::invalid_params("Camera not found"))?;
        let detected = onvif_events::detect(&cam)
            .await
            .map_err(|e| RpcError::internal(format!("ONVIF: {e}")))?;
        {
            let mut st = self.state.write().await;
            if let Some(cam) = st.config.cameras.iter_mut().find(|c| c.id == id) {
                if cam.onvif.as_ref() != Some(&detected.endpoint) {
                    cam.onvif = Some(detected.endpoint.clone());
                    st.save_config()
                        .map_err(|e| RpcError::internal(e.to_string()))?;
                }
            }
        }
        // Answers carry no URLs with credentials: the endpoint has none.
        Ok(json!({
            "device_url": detected.endpoint.device_url,
            "events": detected.services.events_url.is_some(),
            "pull_point": detected.services.pull_point,
            "ptz": detected.services.ptz_url.is_some(),
        }))
    }

    /// The event hub of the state (for tests of other handlers).
    #[cfg(test)]
    pub async fn hub_for_test(&self) -> Arc<EventHub> {
        self.hub().await
    }

    #[cfg(test)]
    pub async fn onvif_for_test(&self) -> Arc<onvif_events::OnvifEvents> {
        Arc::clone(&self.state.read().await.onvif_events)
    }
}

/// Change motion settings from request parameters; anything left out stays.
fn apply_motion_params(motion: &mut CameraMotionConfig, params: &Value) -> Result<(), RpcError> {
    let mut merged = serde_json::to_value(&*motion)
        .map_err(|_| RpcError::internal("Invalid saved motion settings"))?;
    for key in [
        "source",
        "sensitivity",
        "cooldown_sec",
        "min_duration_sec",
        "low_cpu",
        "zones",
    ] {
        if let Some(value) = params.get(key).filter(|v| !v.is_null()) {
            merged.set(key, value.clone());
        }
    }
    if !params.at("source").is_null() {
        merged.set("enabled", Value::Bool(false));
    }
    *motion = crate::onvif_events::validate_settings(&merged).map_err(RpcError::invalid_params)?;
    Ok(())
}

/// A snapshot with the camera's watermark drawn in, when it has one; never
/// the picture without it when drawing fails.
async fn stamp_snapshot(
    jpeg: Vec<u8>,
    watermark: Option<crate::export::watermark::Watermark>,
) -> Result<Vec<u8>, RpcError> {
    let Some(watermark) = watermark else {
        return Ok(jpeg);
    };
    tokio::task::spawn_blocking(move || {
        crate::export::watermark::stamp_jpeg(
            &jpeg,
            &watermark,
            watermark.made_ms,
            crate::snapshot::MAX_JPEG_BYTES,
        )
    })
    .await
    .map_err(|_| RpcError::internal("Snapshot worker stopped"))?
    .map_err(RpcError::internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;
    use nw_core::camera::CameraConfig;

    fn handler() -> (EventsHandler, Arc<RwLock<AppState>>, tempfile_dir::Dir) {
        let dir = tempfile_dir::Dir::new();
        let mut config = AppConfig::default();
        let mut cam = CameraConfig::new("Front", "rtsp://127.0.0.1:9/none");
        cam.id = "cam-1".into();
        config.cameras.push(cam);
        let state = Arc::new(RwLock::new(AppState::new(
            config,
            dir.path().join("config.json"),
            HwAccelKind::Software,
        )));
        (EventsHandler::new(Arc::clone(&state)), state, dir)
    }

    /// `snapshot.capture` of a watermarked camera: the corner carries the
    /// watermark, the rest is the camera's picture; off, the very same JPEG
    /// as without the feature.
    #[tokio::test]
    async fn a_snapshot_is_watermarked_only_when_the_camera_is() {
        use crate::export::watermark::{Position, USER_PARAM};
        use crate::taps::KeyframeSink as _;
        use base64::Engine as _;
        use gstreamer::prelude::*;
        gstreamer::init().unwrap();
        let (handler, state, _dir) = handler();
        // A camera keyframe in the cache, as the recorder keeps them.
        let pipeline = crate::pipeline::builder::build(
            "videotestsrc num-buffers=1 pattern=solid-color foreground-color=0xff4080c0 ! \
             video/x-raw,width=1280,height=720 ! jpegenc ! appsink name=out sync=false",
        )
        .unwrap();
        let sink = pipeline
            .by_name("out")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let sample = sink
            .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
            .unwrap();
        pipeline.set_state(gstreamer::State::Null).unwrap();
        let snapshots = Arc::clone(&state.read().await.snapshots);
        let snap = || async {
            let record = sample.clone();
            snapshots.record(
                "cam-1",
                record.caps().unwrap().to_owned(),
                record.buffer().unwrap().copy(),
            );
            let reply = handler
                .dispatch(
                    "snapshot.capture",
                    &json!({"camera_id": "cam-1", (USER_PARAM): "operator"}),
                )
                .await
                .unwrap();
            base64::engine::general_purpose::STANDARD
                .decode(reply["jpeg_b64"].as_str().unwrap())
                .unwrap()
        };
        let plain = snap().await;
        {
            let mut st = state.write().await;
            st.config.exports.watermark.enabled = true;
            st.config.exports.watermark.position = Position::BottomRight;
        }
        let marked = snap().await;
        assert!(marked.len() <= crate::snapshot::MAX_JPEG_BYTES);
        let (plain_rgb, marked_rgb) = (
            image::load_from_memory(&plain).unwrap().to_rgb8(),
            image::load_from_memory(&marked).unwrap().to_rgb8(),
        );
        assert_eq!(marked_rgb.dimensions(), (640, 360));
        let mean_difference = |x0: u32, y0: u32, x1: u32, y1: u32| {
            let mut total = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let (a, b) = (plain_rgb.get_pixel(x, y).0, marked_rgb.get_pixel(x, y).0);
                    total += a
                        .iter()
                        .zip(b)
                        .map(|(a, b)| u64::from(a.abs_diff(b)))
                        .sum::<u64>();
                }
            }
            total as f64 / f64::from((x1 - x0) * (y1 - y0) * 3)
        };
        // The bottom-right corner (where the box is) against the top-left.
        let corner = mean_difference(400, 330, 630, 350);
        let elsewhere = mean_difference(0, 0, 320, 180);
        assert!(corner > 30.0, "watermark in the corner: {corner}");
        assert!(elsewhere < 3.0, "the rest as it was: {elsewhere}");
        // A camera set to off: exactly the JPEG it was before.
        state.write().await.config.cameras[0].watermark = nw_core::camera::WatermarkMode::Off;
        assert_eq!(snap().await, plain);
    }

    #[tokio::test]
    async fn camera_status_has_no_builtin_preview_and_rejects_removed_sources() {
        let (handler, state, _dir) = handler();
        let first = handler
            .dispatch(
                "motion.configure",
                &json!({"camera_id":"cam-1", "source":"onvif", "sensitivity":8, "low_cpu":true}),
            )
            .await
            .unwrap();
        assert_eq!(first["low_cpu"], true);
        let second = handler
            .dispatch(
                "motion.configure",
                &json!({"camera_id":"cam-1", "cooldown_sec":3}),
            )
            .await
            .unwrap();
        assert_eq!(second["low_cpu"], true);
        assert_eq!(second["sensitivity"], 8);
        for params in [
            json!({"include_preview":true}),
            json!({"camera_id":4}),
            json!({"camera_id":"cam-1", "include_preview":"yes"}),
        ] {
            assert!(handler.dispatch("motion.status", &params).await.is_err());
        }
        for params in [
            json!({"low_cpu":"yes"}),
            json!({"sensitivity":-1}),
            json!({"cooldown_sec":"three"}),
        ] {
            let mut params = params;
            params["camera_id"] = json!("cam-1");
            assert!(handler.dispatch("motion.configure", &params).await.is_err());
        }
        assert!(state.read().await.config.cameras[0].motion.low_cpu);
        let result = handler
            .dispatch("motion.status", &json!({"camera_id":"cam-1"}))
            .await
            .unwrap();
        assert!(result["cameras"]["cam-1"].get("preview").is_none());
        let result = handler
            .dispatch(
                "motion.status",
                &json!({"camera_id":"cam-1", "include_preview":true}),
            )
            .await
            .unwrap();
        assert!(result["cameras"]["cam-1"]["preview"].is_null());
    }

    #[tokio::test]
    async fn snapshots_and_thumbnails_refuse_unknown_targets_before_any_media_access() {
        let (handler, _, _dir) = handler();
        let snapshot = handler
            .dispatch("snapshot.capture", &json!({"camera_id":"missing"}))
            .await
            .unwrap_err();
        let thumbnail = handler
            .dispatch("events.thumbnail", &json!({"id":-1}))
            .await
            .unwrap_err();
        assert_eq!(snapshot.code, -32602);
        assert_eq!(thumbnail.code, -32602);
    }

    /// Private DB contention must not occupy the current-thread async executor.
    #[tokio::test(flavor = "current_thread")]
    async fn history_writer_contention_does_not_block_async_controls() {
        let (handler, state, _dir) = handler();
        let db = Arc::clone(&state.read().await.db);
        let (locked, acquired) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = db.lock().unwrap();
            locked.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        });
        acquired.recv_timeout(Duration::from_secs(2)).unwrap();
        let started = std::time::Instant::now();
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let query = tokio::spawn(async move {
            entered.send(()).unwrap();
            handler.dispatch("events.list", &json!({})).await
        });
        entered_rx.await.unwrap();
        let scheduling_delay = started.elapsed();
        query.await.unwrap().unwrap();
        holder.join().unwrap();
        assert!(
            scheduling_delay < Duration::from_millis(300),
            "event history blocked the async worker for {scheduling_delay:?}"
        );
    }

    /// A private temporary directory, removed when dropped.
    mod tempfile_dir {
        pub struct Dir(std::path::PathBuf);
        impl Dir {
            pub fn new() -> Self {
                let mut name = [0u8; 8];
                let _ = getrandom::getrandom(&mut name);
                let suffix: String = name.iter().map(|b| format!("{b:02x}")).collect();
                let path = std::env::temp_dir().join(format!("nw-events-test-{suffix}"));
                std::fs::create_dir_all(&path).expect("temp dir");
                Self(path)
            }
            pub fn path(&self) -> &std::path::Path {
                &self.0
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[tokio::test]
    async fn acknowledging_motion_updates_open_snapshot_and_end_notice_without_deleting_history() {
        let (handler, state, _dir) = handler();
        let hub = Arc::clone(&state.read().await.events);
        let event = hub.start_at(
            NewEvent::new(Some("cam-1".into()), EventKind::Motion, EventSource::Onvif),
            1000,
        );
        handler
            .dispatch("events.acknowledge", &json!({"ids": [event.id]}))
            .await
            .expect("acknowledge");
        assert!(hub.open_events()[0].acknowledged);
        let ended = hub.end_at(event.id, 2000).expect("end motion");
        assert!(ended.acknowledged);
        let unread = handler
            .dispatch(
                "events.list",
                &json!({"kinds": ["motion"], "unacknowledged": true}),
            )
            .await
            .expect("unacknowledged history");
        assert_eq!(unread["events"], json!([]));
        let history = handler
            .dispatch(
                "events.list",
                &json!({"kinds": ["motion"], "from_ms": 0, "to_ms": 3000}),
            )
            .await
            .expect("playback history");
        assert_eq!(history["events"][0]["id"], event.id);
        assert_eq!(history["events"][0]["end_ms"], 2000);
        assert_eq!(history["events"][0]["acknowledged"], true);
        let notices = hub.wait(None, Some(0), Duration::ZERO).await;
        assert!(
            notices
                .notices
                .last()
                .expect("end notice")
                .event
                .acknowledged
        );
    }

    #[tokio::test]
    async fn history_search_matches_current_camera_names_and_validates_filters() {
        let (handler, state, _dir) = handler();
        let hub = Arc::clone(&state.read().await.events);
        let event = hub.start_at(
            NewEvent::new(Some("cam-1".into()), EventKind::Motion, EventSource::Onvif),
            1000,
        );
        let result = handler
            .dispatch(
                "events.list",
                &json!({"search": "  FRONT  ", "ongoing": true}),
            )
            .await
            .unwrap();
        assert_eq!(result["events"][0]["id"], event.id);
        let result = handler
            .dispatch("events.list", &json!({"search": "front", "ongoing": false}))
            .await
            .unwrap();
        assert_eq!(result["events"], json!([]));
        for params in [
            json!({"search": 42}),
            json!({"search": "x".repeat(201)}),
            json!({"ongoing": "yes"}),
        ] {
            assert!(handler.dispatch("events.list", &params).await.is_err());
        }
    }

    #[tokio::test]
    async fn selected_details_resolve_only_the_events_camera_zones() {
        use crate::events::NewEvent;
        use nw_core::event::{EventKind, EventSource};
        let (handler, state, _dir) = handler();
        let hub = {
            let mut state = state.write().await;
            state.config.cameras[0].motion.zones = serde_json::from_value(json!([
                {"id":"gate","name":"Front gate","points":[[0,0],[1,0],[1,1]]}
            ]))
            .unwrap();
            Arc::clone(&state.events)
        };
        let event = hub.start_at(
            NewEvent::new(
                Some("cam-1".into()),
                EventKind::Motion,
                EventSource::Builtin,
            ),
            1000,
        );
        hub.update(event.id, |event| {
            event.score = Some(0.25);
            event.zones = vec!["gate".into(), "removed".into()];
            event.bbox = Some([0.1, 0.2, 0.3, 0.4]);
        });
        let got = handler
            .dispatch("events.get", &json!({"id":event.id}))
            .await
            .unwrap();
        assert_eq!(got["zone_names"], json!({"gate":"Front gate"}));
        assert_eq!(got["score"], 0.25);
        assert_eq!(got["zones"], json!(["gate", "removed"]));
    }

    #[tokio::test]
    async fn a_bookmark_may_span_time_keep_its_footage_and_be_edited() {
        let (handler, _state, _dir) = handler();
        let mark = handler
            .dispatch(
                "events.bookmark",
                &json!({"camera_id": "cam-1", "time_ms": 1_000, "end_ms": 61_000,
                        "note": "break-in", "kept": true}),
            )
            .await
            .expect("bookmark");
        assert_eq!(
            (mark["start_ms"].as_i64(), mark["end_ms"].as_i64()),
            (Some(1_000), Some(61_000))
        );
        assert_eq!(mark["kept"], true);
        for bad in [
            json!({"time_ms": 1_000, "end_ms": 1_000}),
            json!({"time_ms": 1_000, "end_ms": 1_000 + 86_400_001}),
            json!({"kept": "yes"}),
            json!({"note": 4}),
        ] {
            assert!(
                handler.dispatch("events.bookmark", &bad).await.is_err(),
                "{bad}"
            );
        }
        let id = mark["id"].as_i64().unwrap();
        let edited = handler
            .dispatch(
                "events.update_bookmark",
                &json!({"id": id, "note": "  police report 42 ", "kept": false}),
            )
            .await
            .expect("edit");
        assert_eq!(edited["detail"], "police report 42");
        assert!(edited.get("kept").is_none(), "not kept any more");
        let cleared = handler
            .dispatch("events.update_bookmark", &json!({"id": id, "note": null}))
            .await
            .unwrap();
        assert!(cleared.get("detail").is_none());
        let motion = handler.hub_for_test().await.instant(
            NewEvent::new(None, EventKind::Motion, EventSource::Builtin),
            5,
        );
        assert!(
            handler
                .dispatch(
                    "events.update_bookmark",
                    &json!({"id": motion.id, "kept": true})
                )
                .await
                .is_err(),
            "only bookmarks keep footage"
        );
    }

    #[tokio::test]
    async fn bookmarks_are_listed_acknowledged_and_deleted() {
        let (handler, _state, _dir) = handler();
        let mark = handler
            .dispatch(
                "events.bookmark",
                &json!({"camera_id": "cam-1", "time_ms": 1_000, "note": "  delivery  "}),
            )
            .await
            .expect("bookmark");
        assert_eq!(mark["kind"], "bookmark");
        assert_eq!(mark["detail"], "delivery");
        assert_eq!(mark["end_ms"], 1_000);
        let unknown = handler
            .dispatch("events.bookmark", &json!({"camera_id": "nope"}))
            .await;
        assert!(unknown.is_err());

        let listed = handler
            .dispatch(
                "events.list",
                &json!({"kinds": ["bookmark"], "camera_ids": ["cam-1"]}),
            )
            .await
            .expect("list");
        assert_eq!(listed["events"].as_array().map(Vec::len), Some(1));
        let id = mark["id"].as_i64().unwrap();
        handler
            .dispatch("events.acknowledge", &json!({"ids": [id]}))
            .await
            .expect("acknowledge");
        let got = handler
            .dispatch("events.get", &json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(got["acknowledged"], true);
        handler
            .dispatch("events.delete", &json!({"ids": [id]}))
            .await
            .expect("delete");
        assert!(handler
            .dispatch("events.get", &json!({"id": id}))
            .await
            .is_err());
        assert!(handler
            .dispatch("events.list", &json!({"kinds": ["nope"]}))
            .await
            .is_err());
    }

    fn plugin_status(
        manifest_id: &str,
        name: &str,
        kinds: Value,
    ) -> crate::plugin_host::ServerStatus {
        crate::plugin_host::ServerStatus {
            id: "detect".into(),
            state: "connected",
            manifest: Some(
                serde_json::from_value(json!({
                    "id": manifest_id, "name": name, "vendor": "V", "version": "1", "protocol": 1,
                    "media": {"video": {"stream": "main", "codecs": ["h264"]}},
                    "event_kinds": kinds,
                }))
                .unwrap(),
            ),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn sources_list_the_groups_kinds_and_each_cameras_own_choices() {
        let (handler, state, _dir) = handler();
        {
            let mut st = state.write().await;
            st.config.cameras[0].motion.source = MotionSource::Onvif;
            st.config.plugins = serde_json::from_value(json!({
                "servers": [{"id": "detect", "address": "unix:/tmp/d.sock"},
                            {"id": "count", "address": "unix:/tmp/c.sock"}],
                "bindings": [{"server": "detect", "camera_id": "cam-1"},
                             {"server": "count", "camera_id": "cam-1"}]
            }))
            .unwrap();
            st.plugins.set_status_for_test(
                "detect",
                plugin_status(
                    "neurowatch-detect",
                    "NeuroWatch Detect",
                    json!([{"id": "person", "label": "Person"}]),
                ),
            );
            st.plugins
                .set_status_for_test("count", plugin_status("nw.counter", "Counting", json!([])));
        }
        // Subscribed, the camera not asked yet: every camera kind, assumed.
        handler.onvif_for_test().await.update("cam-1", |status| {
            status.state = onvif_events::SubscriptionState::Subscribed;
        });
        let answer = handler
            .dispatch("events.sources", &json!({}))
            .await
            .unwrap();
        assert_eq!(
            answer["groups"],
            json!([
                {"id": "camera", "label": "On the camera"},
                {"id": "plugins", "label": "From plugins"},
                {"id": "recorder", "label": "Recorder problems"},
                {"id": "cloud", "label": "NeuroWatch Cloud"}
            ])
        );
        let kinds = answer["kinds"].as_array().unwrap();
        let kind = |name: &str| kinds.iter().find(|k| k["kind"] == name).cloned();
        assert_eq!(
            kind("motion"),
            Some(json!({"kind": "motion", "label": "Motion", "group": "camera"}))
        );
        assert_eq!(kind("line_crossing").unwrap()["label"], "Line crossed");
        assert_eq!(kind("camera_offline").unwrap()["group"], "recorder");
        assert_eq!(kind("backup_failed").unwrap()["group"], "cloud");
        assert_eq!(kind("backup_stream_changed").unwrap()["group"], "cloud");
        for hidden in [
            "object",
            "person",
            "vehicle",
            "animal",
            "recorder_offline",
            "backend_started",
            "bookmark",
        ] {
            assert!(kind(hidden).is_none(), "{hidden}");
        }
        assert_eq!(
            answer["cameras"]["cam-1"],
            json!({
                "onvif": ["motion", "intrusion", "line_crossing", "tamper", "digital_input", "camera_event"],
                "onvif_assumed": true,
                // A counting plugin declares no event kind: never offered.
                "plugins": [{"id": "neurowatch-detect", "name": "NeuroWatch Detect"}]
            })
        );
        // The camera answered GetEventProperties: only what it supports.
        handler.onvif_for_test().await.set_declared(
            "cam-1",
            "http://cam/events",
            vec![EventKind::Motion, EventKind::Tamper],
        );
        let answer = handler
            .dispatch("events.sources", &json!({}))
            .await
            .unwrap();
        assert_eq!(
            answer["cameras"]["cam-1"]["onvif"],
            json!(["motion", "tamper"])
        );
        assert_eq!(answer["cameras"]["cam-1"]["onvif_assumed"], false);
        // Without ONVIF events there is no such group.
        state.write().await.config.cameras[0].motion.source = MotionSource::Off;
        let answer = handler
            .dispatch("events.sources", &json!({}))
            .await
            .unwrap();
        assert_eq!(answer["cameras"]["cam-1"]["onvif"], json!([]));
        assert_eq!(answer["cameras"]["cam-1"]["onvif_assumed"], false);
    }

    #[tokio::test]
    async fn listing_by_choices_and_the_plugin_each_event_names() {
        let (handler, _state, _dir) = handler();
        let hub = handler.hub_for_test().await;
        let plugin_event = |plugin: &str, label: &str| {
            NewEvent::new(Some("cam-1".into()), EventKind::Object, EventSource::Plugin)
                .topic(plugin.to_owned())
                .detail(label.to_owned())
        };
        hub.instant(
            NewEvent::new(Some("cam-1".into()), EventKind::Motion, EventSource::Onvif),
            10,
        );
        hub.instant(plugin_event("nw.detect", "Forklift"), 20);
        hub.instant(plugin_event("nw.other", "Dog"), 30);
        let list = |params: Value| {
            let handler = &handler;
            async move {
                let answer = handler.dispatch("events.list", &params).await.unwrap();
                answer["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| {
                        (
                            e["kind"].as_str().unwrap().to_owned(),
                            e["detail"].as_str().map(str::to_owned),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        let all = list(json!({})).await;
        assert_eq!(all.len(), 3);
        assert_eq!(
            list(json!({"choices": ["kind:motion"]})).await,
            [("motion".to_owned(), None)]
        );
        assert_eq!(
            list(json!({"choices": ["plugin:nw.detect"]})).await,
            [("object".to_owned(), Some("Forklift".to_owned()))]
        );
        assert_eq!(list(json!({"choices": ["plugin:*"]})).await.len(), 2);
        assert_eq!(
            list(json!({"choices": ["plugin:*", "kind:motion"]}))
                .await
                .len(),
            3
        );
        // Choices replace `kinds`.
        assert_eq!(
            list(json!({"choices": ["plugin:nw.other"], "kinds": ["motion"]})).await,
            [("object".to_owned(), Some("Dog".to_owned()))]
        );
        // Old callers keep `kinds`; the removed kinds find objects.
        assert_eq!(list(json!({"kinds": ["motion"]})).await.len(), 1);
        assert_eq!(list(json!({"kinds": ["person"]})).await.len(), 2);
        for bad in [
            json!({"choices": ["motion"]}),
            json!({"choices": ["plugin:Bad Id"]}),
            json!({"choices": "kind:motion"}),
        ] {
            assert!(
                handler.dispatch("events.list", &bad).await.is_err(),
                "{bad}"
            );
        }
        // A plugin's event names the plugin; its detail stays the plugin's label.
        let answer = handler
            .dispatch("events.list", &json!({"choices": ["plugin:nw.detect"]}))
            .await
            .unwrap();
        let event = &answer["events"][0];
        assert_eq!(
            event["plugin"],
            json!({"id": "nw.detect", "name": "nw.detect"})
        );
        assert_eq!(event["detail"], "Forklift");
        let id = event["id"].as_i64().unwrap();
        let got = handler
            .dispatch("events.get", &json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(got["plugin"]["id"], "nw.detect");
        // Events that no plugin raised carry no plugin.
        let answer = handler
            .dispatch("events.list", &json!({"choices": ["kind:motion"]}))
            .await
            .unwrap();
        assert!(answer["events"][0].get("plugin").is_none());
    }

    #[tokio::test]
    async fn the_list_filters_by_object_zone_score_and_time_and_sorts_by_score() {
        let (handler, state, _dir) = handler();
        {
            let mut st = state.write().await;
            st.config.cameras[0].motion.zones = serde_json::from_value(json!([
                {"id": "gate", "name": "Front gate", "points": [[0,0],[1,0],[1,1]]},
                {"id": "path", "name": " ", "points": [[0,0],[1,0],[1,1]]},
                {"id": "tree", "name": "Tree", "kind": "exclude", "points": [[0,0],[1,0],[1,1]]}
            ]))
            .unwrap();
        }
        let hub = handler.hub_for_test().await;
        let detected = |label: &str, at: i64, score: Option<f32>, zones: &[&str]| {
            let started = hub.start_at(
                NewEvent::new(Some("cam-1".into()), EventKind::Object, EventSource::Plugin)
                    .topic("nw.detect".to_owned())
                    .detail(label.to_owned()),
                at,
            );
            hub.update(started.id, |event| {
                event.score = score;
                event.zones = zones.iter().map(|z| (*z).to_owned()).collect();
            });
            hub.end_at(started.id, at).unwrap().id
        };
        let car = detected("Car", 1_000, Some(0.8), &["gate"]);
        let person = detected("Person", 2_000, Some(0.95), &["old-zone"]);
        let dog = detected("Dog", 3_000, None, &[]);
        let ids = |answer: Value| -> Vec<i64> {
            answer["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["id"].as_i64().unwrap())
                .collect()
        };
        let list = |params: Value| {
            let handler = &handler;
            async move { ids(handler.dispatch("events.list", &params).await.unwrap()) }
        };
        assert_eq!(list(json!({})).await, [dog, person, car]);
        assert_eq!(list(json!({"objects": [" car "]})).await, [car]);
        assert_eq!(
            list(json!({"zones": ["gate", "old-zone"]})).await,
            [person, car]
        );
        assert_eq!(list(json!({"min_score": 0.9})).await, [person]);
        assert_eq!(list(json!({"sort": "score"})).await, [person, car, dog]);
        assert_eq!(list(json!({"sort": "time"})).await, [dog, person, car]);
        assert_eq!(
            list(
                json!({"sort": "score", "before_score": 0.95, "before_ms": 2_000,
                        "before_id": person})
            )
            .await,
            [car, dog]
        );
        assert_eq!(
            list(
                json!({"sort": "score", "before_score": null, "before_ms": 3_000,
                        "before_id": dog})
            )
            .await,
            Vec::<i64>::new()
        );
        // All three are in the first second of 1970 in UTC; a whole day
        // matches whatever the recorder's zone.
        assert_eq!(
            list(json!({"time_from": "00:00", "time_to": "23:59"})).await,
            [dog, person, car]
        );
        // Old requests are answered as before.
        assert_eq!(
            list(json!({"kinds": ["object"], "limit": 2})).await,
            [dog, person]
        );
        for (params, needle) in [
            (json!({"objects": "Car"}), "'objects' must be a list"),
            (
                json!({"objects": ["x".repeat(65)]}),
                "'objects' takes at most",
            ),
            (json!({"zones": [1]}), "'zones' must be strings"),
            (json!({"zones": vec!["z"; 65]}), "'zones' takes at most"),
            (json!({"min_score": 1.5}), "'min_score' must be from 0 to 1"),
            (
                json!({"min_score": "high"}),
                "'min_score' must be from 0 to 1",
            ),
            (
                json!({"before_score": -1}),
                "'before_score' must be from 0 to 1",
            ),
            (json!({"time_from": "08:00"}), "go together"),
            (
                json!({"time_from": "8", "time_to": "09:00"}),
                "'time_from' must be a time",
            ),
            (
                json!({"time_from": "08:00", "time_to": 9}),
                "'time_to' must be a time",
            ),
            (json!({"sort": "best"}), "'sort' must be"),
        ] {
            let message = rejected(&handler, "events.list", params).await;
            assert!(message.contains(needle), "{message} / {needle}");
        }
        // What the filters can offer: the objects seen, the camera's own
        // zones (never an exclusion) and the zones its events named.
        let sources = handler
            .dispatch("events.sources", &json!({}))
            .await
            .unwrap();
        let camera = &sources["cameras"]["cam-1"];
        assert_eq!(camera["objects"], json!(["Car", "Dog", "Person"]));
        assert_eq!(
            camera["zones"],
            json!([{"id": "gate", "name": "Front gate"}, {"id": "path"}, {"id": "old-zone"}])
        );
        assert_eq!(
            sources["list_filters"],
            json!(["objects", "zones", "min_score", "time_of_day", "sort"])
        );
    }

    #[tokio::test]
    async fn the_plugin_of_an_event_is_named_as_the_plugin_is_known() {
        let (handler, state, _dir) = handler();
        {
            let mut st = state.write().await;
            st.config.plugins = serde_json::from_value(json!({
                "servers": [{"id": "detect", "address": "unix:/tmp/d.sock"}], "bindings": []
            }))
            .unwrap();
            st.plugins.set_status_for_test(
                "detect",
                plugin_status(
                    "nw.detect",
                    "NeuroWatch Detect",
                    json!([{"id": "x", "label": "X"}]),
                ),
            );
        }
        let hub = handler.hub_for_test().await;
        hub.instant(
            NewEvent::new(Some("cam-1".into()), EventKind::Object, EventSource::Plugin)
                .topic("nw.detect".to_owned())
                .detail("Forklift".to_owned()),
            5,
        );
        let answer = handler.dispatch("events.list", &json!({})).await.unwrap();
        assert_eq!(
            answer["events"][0]["plugin"],
            json!({"id": "nw.detect", "name": "NeuroWatch Detect"})
        );
        let open = handler.dispatch("events.open", &json!({})).await.unwrap();
        assert!(open["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e.get("plugin").is_none() || e["plugin"]["id"] == "nw.detect"));
    }

    #[tokio::test]
    async fn a_legacy_record_reads_as_an_object_named_by_its_old_kind() {
        let (handler, state, _dir) = handler();
        {
            let st = state.read().await;
            let conn = st.db.lock().unwrap();
            conn.execute(
                "INSERT INTO events (id, ts, last_ts, camera_id, event_type, source, topic, acknowledged, kept, detection) \
                 VALUES (9, 5, 5, 'cam-1', 'person', 'plugin', 'nw.detect', 0, 0, 0)",
                [],
            )
            .unwrap();
        }
        let answer = handler.dispatch("events.list", &json!({})).await.unwrap();
        let event = &answer["events"][0];
        assert_eq!(event["kind"], "object");
        assert_eq!(event["legacy"], true);
        assert_eq!(event["detail"], "Person");
        assert_eq!(event["plugin"]["id"], "nw.detect");
        // By plugin or by kind object, an old row is found like a new one.
        for params in [
            json!({"choices": ["plugin:nw.detect"]}),
            json!({"kinds": ["object"]}),
        ] {
            let found = handler.dispatch("events.list", &params).await.unwrap();
            assert_eq!(found["events"].as_array().unwrap().len(), 1, "{params}");
        }
    }

    #[tokio::test]
    async fn wait_reports_new_events_after_the_cursor() {
        let (handler, _state, _dir) = handler();
        let cursor = handler
            .dispatch("events.wait", &json!({}))
            .await
            .expect("cursor");
        let hub = handler.hub_for_test().await;
        hub.start(NewEvent::new(
            Some("cam-1".into()),
            EventKind::Motion,
            EventSource::Onvif,
        ));
        let got = handler
            .dispatch(
                "events.wait",
                &json!({"after": cursor["seq"], "boot": cursor["boot"], "timeout_ms": 1000}),
            )
            .await
            .expect("wait");
        assert_eq!(got["notices"][0]["phase"], "start");
        assert_eq!(got["notices"][0]["event"]["kind"], "motion");
        let open = handler.dispatch("events.open", &json!({})).await.unwrap();
        assert_eq!(open["events"].as_array().map(Vec::len), Some(1));
        let status = handler.dispatch("motion.status", &json!({})).await.unwrap();
        assert_eq!(status["cameras"]["cam-1"]["active"][0], "motion");
        assert_eq!(status["cameras"]["cam-1"]["kinds"], json!([]));
    }

    #[tokio::test]
    async fn motion_configure_validates_and_keeps_what_is_left_out() {
        let (handler, state, _dir) = handler();
        let saved = handler
            .dispatch(
                "motion.configure",
                &json!({"camera_id": "cam-1", "source": "onvif", "sensitivity": 7}),
            )
            .await
            .expect("configure");
        assert_eq!(saved["source"], "onvif");
        assert_eq!(saved["sensitivity"], 7);
        let saved = handler
            .dispatch(
                "motion.configure",
                &json!({"camera_id": "cam-1", "zones": [
                    {"id": "z1", "kind": "exclude", "points": [[0,0],[1,0],[1,1]]}
                ]}),
            )
            .await
            .expect("zones");
        assert_eq!(saved["source"], "onvif", "left out, so kept");
        assert_eq!(saved["zones"][0]["kind"], "exclude");
        for bad in [
            json!({"camera_id": "cam-1", "source": "sometimes"}),
            json!({"camera_id": "cam-1", "sensitivity": 11}),
            json!({"camera_id": "cam-1", "zones": [{"id": "z", "points": [[0,0],[1,1]]}]}),
            json!({"camera_id": "nope", "source": "off"}),
        ] {
            assert!(
                handler.dispatch("motion.configure", &bad).await.is_err(),
                "{bad}"
            );
        }
        let st = state.read().await;
        assert_eq!(st.config.cameras[0].motion.source, MotionSource::Onvif);
        let on_disk = std::fs::read_to_string(&st.config_path).expect("saved");
        assert!(on_disk.contains("\"source\": \"onvif\""), "{on_disk}");
        let status = handler.dispatch("motion.status", &json!({})).await.unwrap();
        assert_eq!(status["cameras"]["cam-1"]["source"], "onvif");
        drop(st);
        assert!(handler.onvif_for_test().await.status("cam-1").is_none());
    }

    async fn rejected(handler: &EventsHandler, method: &str, params: Value) -> String {
        let error = handler.dispatch(method, &params).await.unwrap_err();
        assert_eq!(error.code, -32602, "{method} {params}: {}", error.message);
        error.message
    }

    #[tokio::test]
    async fn requests_with_badly_typed_parameters_are_refused_with_a_reason() {
        let (handler, _state, _dir) = handler();
        for (params, needle) in [
            (json!({"search": 5}), "'search' must be text"),
            (json!({"search": "x".repeat(201)}), "'search' must be text"),
            (json!({"ongoing": "yes"}), "'ongoing' must be a boolean"),
            (json!({"kinds": "motion"}), "'kinds' must be a list"),
            (json!({"kinds": [1]}), "'kinds' must be strings"),
            (json!({"camera_ids": 3}), "'camera_ids' must be a list"),
            (json!({"before_ms": 5}), "go together"),
            (json!({"source": 5}), "'source' must be text"),
            (json!({"source": "nobody"}), "Unknown event source"),
            (json!({"topic": 5}), "'topic' must be text"),
            (json!({"topic": "t".repeat(257)}), "'topic' must be text"),
        ] {
            let message = rejected(&handler, "events.list", params).await;
            assert!(message.contains(needle), "{message} / {needle}");
        }
        for (method, params, needle) in [
            ("events.get", json!({}), "Missing 'id'"),
            ("events.get", json!({"id": 123456}), "Event not found"),
            ("events.acknowledge", json!({}), "Missing 'ids'"),
            ("events.delete", json!({"ids": ["a"]}), "must be numbers"),
            ("events.update_bookmark", json!({}), "Missing 'id'"),
            (
                "events.update_bookmark",
                json!({"id": 1, "kept": "yes"}),
                "'kept' must be a boolean",
            ),
            (
                "events.update_bookmark",
                json!({"id": 1, "note": 4}),
                "'note' must be text",
            ),
            (
                "events.update_bookmark",
                json!({"id": 999, "note": "x"}),
                "Bookmark not found",
            ),
            (
                "events.bookmark",
                json!({"camera_id": 4}),
                "must be a string",
            ),
            ("events.bookmark", json!({"note": 4}), "'note' must be text"),
            (
                "events.bookmark",
                json!({"kept": "x"}),
                "'kept' must be a boolean",
            ),
            ("events.bookmark", json!({"time_ms": -1}), "must be a time"),
            (
                "events.bookmark",
                json!({"time_ms": 1000, "end_ms": 500}),
                "ends after it starts",
            ),
            (
                "events.bookmark",
                json!({"time_ms": 1000, "end_ms": 1000 + MAX_BOOKMARK_SPAN_MS + 1}),
                "within a day",
            ),
            ("motion.configure", json!({}), "Missing 'camera_id'"),
            (
                "motion.configure",
                json!({"camera_id": "nope"}),
                "Camera not found",
            ),
            ("camera.onvif.detect", json!({}), "Missing 'id'"),
            (
                "camera.onvif.detect",
                json!({"id": "nope"}),
                "Camera not found",
            ),
            ("snapshot.capture", json!({}), "Missing camera_id"),
        ] {
            let message = rejected(&handler, method, params).await;
            assert!(message.contains(needle), "{method}: {message} / {needle}");
        }
        assert_eq!(
            handler
                .dispatch("events.nope", &json!({}))
                .await
                .unwrap_err()
                .code,
            -32601
        );
    }

    #[tokio::test]
    async fn a_scoped_user_may_only_touch_events_of_their_cameras() {
        use crate::accounts::{Role, Session};
        let (handler, state, _dir) = handler();
        {
            let mut state = state.write().await;
            let mut other = CameraConfig::new("Back", "rtsp://127.0.0.1:9/back");
            other.id = "cam-2".into();
            state.config.cameras.push(other);
        }
        let front = handler
            .dispatch(
                "events.bookmark",
                &json!({"camera_id": "cam-1", "time_ms": 10}),
            )
            .await
            .unwrap()["id"]
            .as_i64()
            .unwrap();
        let back = handler
            .dispatch(
                "events.bookmark",
                &json!({"camera_id": "cam-2", "time_ms": 10}),
            )
            .await
            .unwrap()["id"]
            .as_i64()
            .unwrap();
        let scoped = Session {
            username: "ann".into(),
            role: Role::Operator,
            cameras: vec!["cam-1".into()],
        };
        let everything = Session {
            cameras: vec![],
            ..scoped.clone()
        };
        let check = |session: &Session, method: &str, params: Value| {
            let session = session.clone();
            let method = method.to_owned();
            let handler = &handler;
            async move { handler.authorize_ids(&session, &method, &params).await }
        };
        check(&scoped, "events.get", json!({"id": front}))
            .await
            .unwrap();
        check(&scoped, "events.thumbnail", json!({"id": front}))
            .await
            .unwrap();
        check(&scoped, "events.delete", json!({"ids": [front]}))
            .await
            .unwrap();
        // An id that does not exist is left to the method itself.
        check(&scoped, "events.get", json!({"id": 424242}))
            .await
            .unwrap();
        // Methods without ids pass through.
        check(&scoped, "events.list", json!({})).await.unwrap();
        for (method, params) in [
            ("events.get", json!({"id": back})),
            ("events.update_bookmark", json!({"id": back})),
            ("events.acknowledge", json!({"ids": [front, back]})),
            ("events.delete", json!({"ids": [back]})),
        ] {
            let denied = check(&scoped, method, params).await.unwrap_err();
            assert!(denied.message.contains("may not access"), "{method}");
        }
        assert!(check(&scoped, "events.get", json!({})).await.is_err());
        check(&everything, "events.delete", json!({"ids": [back]}))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_event_without_a_picture_has_no_thumbnail_and_open_events_list() {
        let (handler, _state, _dir) = handler();
        let mark = handler
            .dispatch(
                "events.bookmark",
                &json!({"camera_id": "cam-1", "time_ms": 10}),
            )
            .await
            .unwrap();
        let thumb = handler
            .dispatch("events.thumbnail", &json!({"id": mark["id"]}))
            .await
            .unwrap();
        assert_eq!(thumb, json!({"available": false}));
        // A span bookmark is still going on until its end is set; one with an
        // end is not open.
        let open = handler.dispatch("events.open", &json!({})).await.unwrap();
        assert!(open["events"].is_array());
        let waited = handler
            .dispatch("events.wait", &json!({"timeout_ms": 1}))
            .await
            .unwrap();
        assert!(waited["boot"].is_string() && waited["notices"].is_array());
    }

    #[tokio::test]
    async fn motion_status_reports_each_cameras_source_and_active_kinds() {
        let (handler, _state, _dir) = handler();
        handler
            .dispatch(
                "motion.configure",
                &json!({"camera_id": "cam-1", "source": "onvif"}),
            )
            .await
            .unwrap();
        let all = handler.dispatch("motion.status", &json!({})).await.unwrap();
        assert_eq!(all["cameras"]["cam-1"]["source"], "onvif");
        assert_eq!(all["cameras"]["cam-1"]["kinds"], json!([]));
        assert_eq!(all["cameras"]["cam-1"]["active"], json!([]));
        let none = handler
            .dispatch("motion.status", &json!({"camera_id": "other"}))
            .await
            .unwrap();
        assert_eq!(none["cameras"], json!({}));
    }
}
