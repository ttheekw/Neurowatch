//! The recorder's side of cloud email alerts: which events NeuroWatch Cloud
//! asks to hear about (`event_notice_demand`) and the notices it is sent
//! (`event_notices`). A notice is an event's kind, camera id, start time and
//! id: no picture, detail, topic or box.
//!
//! Both are signed node operations like `thumbnail_demand` / `thumbnail_batch`:
//! a fresh challenge for the operation, then a body carrying the usual proof
//! fields. The routing (`crate::cloud::event_notices`) is separate.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use nw_core::event::{EventKind, EventRecord, EventSource};
use nw_core::json::ValueExt;
use serde::Serialize;
use serde_json::{json, Value};
use time::Duration as TimeDuration;

use super::{
    fmt_time, persist_state, sign_value, without_signature, CloudError, CloudNode, LinkPhase,
    Result, EVENT_NOTICES_OPERATION, EVENT_NOTICE_DEMAND_OPERATION, NODE_AUDIENCE,
};

/// Longest the cloud holds a demand pull open (below its 20 s request timeout).
pub const EVENT_NOTICE_DEMAND_WAIT: Duration = Duration::from_secs(15);
/// Most notices in one request.
pub const MAX_NOTICES_PER_REQUEST: usize = 50;
/// The smallest and largest `min_gap_sec` this recorder honours: the same
/// email is never sent sooner than 15 minutes, whatever a portal says.
pub const MIN_GAP_FLOOR_SEC: u64 = 900;
pub const MIN_GAP_CEILING_SEC: u64 = 7 * 24 * 3600;
/// Longest plugin label in a notice.
pub const MAX_LABEL_CHARS: usize = 64;
const MAX_DEMAND_CAMERAS: usize = 256;
const MAX_DEMAND_PLUGINS: usize = 64;
/// In a demand's plugin lists: any plugin.
pub const ANY_PLUGIN: &str = "*";
const MAX_GENERATION_CHARS: usize = 64;

/// Kinds never reported, whatever the cloud asks: the recorder starting and
/// bookmarks are not alerts.
pub fn is_reportable(kind: EventKind) -> bool {
    !matches!(kind, EventKind::BackendStarted | EventKind::Bookmark)
}

/// What the cloud wants reported (the reply of `event_notice_demand`). An
/// empty demand means report nothing, the default for a recorder without
/// email rules. Camera ids are the ones the inventory reports.
///
/// `cameras` / `all_cameras` / `recorder_kinds` name kinds of events no plugin
/// raised; what a plugin raised is asked for by plugin (`camera_plugins`,
/// `all_camera_plugins`: ids, or `*` for any plugin).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventNoticeDemand {
    pub generation: String,
    pub cameras: HashMap<String, HashSet<EventKind>>,
    pub all_cameras: HashSet<EventKind>,
    pub recorder_kinds: HashSet<EventKind>,
    pub camera_plugins: HashMap<String, HashSet<String>>,
    pub all_camera_plugins: HashSet<String>,
    /// Hold back the same (camera or none, kind) for this long after one is
    /// reported.
    pub min_gap: Duration,
}

impl EventNoticeDemand {
    pub fn is_empty(&self) -> bool {
        self.all_cameras.is_empty()
            && self.recorder_kinds.is_empty()
            && self.all_camera_plugins.is_empty()
            && self.cameras.values().all(HashSet::is_empty)
            && self.camera_plugins.values().all(HashSet::is_empty)
    }

    /// Whether an event of `kind` on `camera` (`None`: of the whole recorder;
    /// the reported id otherwise) is asked for. `plugin` is the plugin that
    /// raised it (`Some`: asked for by plugin, never by kind).
    pub fn wants(&self, camera: Option<&str>, kind: EventKind, plugin: Option<&str>) -> bool {
        if !is_reportable(kind) {
            return false;
        }
        if let Some(plugin) = plugin {
            let named = |ids: &HashSet<String>| ids.contains(ANY_PLUGIN) || ids.contains(plugin);
            return camera.is_some_and(|camera| {
                named(&self.all_camera_plugins)
                    || self.camera_plugins.get(camera).is_some_and(named)
            });
        }
        match camera {
            None => self.recorder_kinds.contains(&kind),
            Some(camera) => {
                self.all_cameras.contains(&kind)
                    || self
                        .cameras
                        .get(camera)
                        .is_some_and(|kinds| kinds.contains(&kind))
            }
        }
    }

    /// Parse and bound a reply. Kinds this build does not know are skipped
    /// (the cloud may name newer ones); anything malformed is an error.
    pub fn parse(value: &Value) -> Result<Self> {
        let invalid =
            |what: &str| CloudError::Network(format!("invalid event notice demand: {what}"));
        let object = value.as_object().ok_or_else(|| invalid("not an object"))?;
        let generation = match object.get("generation") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) if text.chars().count() <= MAX_GENERATION_CHARS => {
                text.clone()
            }
            Some(_) => return Err(invalid("generation")),
        };
        let kinds = |value: &Value| -> Result<HashSet<EventKind>> {
            let list = value.as_array().ok_or_else(|| invalid("kinds"))?;
            if list.len() > 64 {
                return Err(invalid("too many kinds"));
            }
            let mut out = HashSet::new();
            for name in list {
                let name = name.as_str().ok_or_else(|| invalid("kind"))?;
                if let Some(kind) = EventKind::parse(name).filter(|k| is_reportable(*k)) {
                    out.insert(kind);
                }
            }
            Ok(out)
        };
        let mut cameras = HashMap::new();
        match object.get("cameras") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                if map.len() > MAX_DEMAND_CAMERAS {
                    return Err(invalid("too many cameras"));
                }
                for (id, list) in map {
                    if !super::inventory::is_opaque_camera_id(id) {
                        return Err(invalid("camera id"));
                    }
                    cameras.insert(id.clone(), kinds(list)?);
                }
            }
            Some(_) => return Err(invalid("cameras")),
        }
        let plugins = |value: &Value| -> Result<HashSet<String>> {
            let list = value.as_array().ok_or_else(|| invalid("plugins"))?;
            if list.len() > MAX_DEMAND_PLUGINS {
                return Err(invalid("too many plugins"));
            }
            let mut out = HashSet::new();
            for id in list {
                let id = id.as_str().ok_or_else(|| invalid("plugin"))?;
                if id != ANY_PLUGIN && !crate::events::store::valid_plugin_id(id) {
                    return Err(invalid("plugin id"));
                }
                out.insert(id.to_owned());
            }
            Ok(out)
        };
        let mut camera_plugins = HashMap::new();
        match object.get("camera_plugins") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                if map.len() > MAX_DEMAND_CAMERAS {
                    return Err(invalid("too many cameras"));
                }
                for (id, list) in map {
                    if !super::inventory::is_opaque_camera_id(id) {
                        return Err(invalid("camera id"));
                    }
                    camera_plugins.insert(id.clone(), plugins(list)?);
                }
            }
            Some(_) => return Err(invalid("camera_plugins")),
        }
        let all_camera_plugins = object
            .get("all_camera_plugins")
            .map_or(Ok(HashSet::new()), plugins)?;
        let all_cameras = object
            .get("all_cameras")
            .map_or(Ok(HashSet::new()), kinds)?;
        let recorder_kinds = object
            .get("recorder_kinds")
            .map_or(Ok(HashSet::new()), kinds)?;
        let gap = match object.get("min_gap_sec") {
            None | Some(Value::Null) => 0,
            Some(number) => number.as_u64().ok_or_else(|| invalid("min_gap_sec"))?,
        };
        Ok(Self {
            generation,
            cameras,
            all_cameras,
            recorder_kinds,
            camera_plugins,
            all_camera_plugins,
            min_gap: Duration::from_secs(gap.clamp(MIN_GAP_FLOOR_SEC, MIN_GAP_CEILING_SEC)),
        })
    }
}

/// One notice as sent: nothing but these eight fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EventNoticeOut {
    /// The recorder's event id (> 0).
    pub id: i64,
    pub kind: &'static str,
    /// Who raised it: `camera` (its own ONVIF events), `plugin`, or
    /// `recorder` (NeuroWatch's own: camera offline, disk low, backup).
    pub source: &'static str,
    /// The plugin's id (its manifest's), for `source: "plugin"`; else `null`.
    pub plugin: Option<String>,
    /// The plugin's own label for what it raised ("Forklift", at most 64
    /// characters), for `source: "plugin"`; else `null`.
    pub label: Option<String>,
    /// The camera id as the inventory reports it; `null` for the whole recorder.
    pub camera_id: Option<String>,
    pub started_at_ms: i64,
    /// `false` for an event found after a reconnect, not seen as it happened.
    pub live: bool,
}

impl EventNoticeOut {
    /// The notice for `event` on `camera` (its reported id). `None` for an
    /// event a plugin raised that names no valid plugin, or none of a camera:
    /// it could not be asked for.
    pub fn from_event(event: &EventRecord, camera: Option<&str>, live: bool) -> Option<Self> {
        let (source, plugin, label) = match event.source {
            EventSource::Plugin => {
                let plugin = event
                    .topic
                    .as_deref()
                    .filter(|id| crate::events::store::valid_plugin_id(id))?;
                camera?;
                let label: String = event
                    .detail
                    .as_deref()
                    .unwrap_or("")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_LABEL_CHARS)
                    .collect();
                let label = label.trim();
                let label = if !label.is_empty() {
                    Some(label.to_owned())
                } else {
                    (event.kind == EventKind::Motion).then(|| "Motion".to_owned())
                };
                ("plugin", Some(plugin.to_owned()), label)
            }
            EventSource::Onvif | EventSource::Builtin => ("camera", None, None),
            EventSource::System | EventSource::User => ("recorder", None, None),
        };
        Some(Self {
            id: event.id,
            kind: event.kind.as_str(),
            source,
            plugin,
            label,
            camera_id: camera.map(str::to_owned),
            started_at_ms: event.start_ms,
            live,
        })
    }
}

/// The cloud's answer to a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeReceipt {
    pub accepted: usize,
    /// The highest event id the cloud has taken.
    pub through_id: i64,
}

/// `v1/nodes/{node_id}/event-notice-demands?wait=…&known=<generation>`.
pub(crate) fn event_notice_demand_url(
    endpoint: &reqwest::Url,
    node_id: &str,
    wait: Duration,
    known: &str,
) -> Result<reqwest::Url> {
    let mut url = endpoint
        .join(&format!("v1/nodes/{node_id}/event-notice-demands"))
        .map_err(|e| CloudError::Invalid(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair(
            "wait",
            &wait.min(EVENT_NOTICE_DEMAND_WAIT).as_secs().to_string(),
        )
        .append_pair("known", known);
    Ok(url)
}

impl CloudNode {
    /// What the cloud wants reported. The cloud holds the answer for up to
    /// `wait` while `known` is still its current generation.
    pub async fn pull_event_notice_demand(
        &self,
        wait: Duration,
        known: &str,
    ) -> Result<EventNoticeDemand> {
        let outcome = self.request_event_notice_demand(wait, known).await;
        self.note(&outcome);
        outcome
    }

    async fn request_event_notice_demand(
        &self,
        wait: Duration,
        known: &str,
    ) -> Result<EventNoticeDemand> {
        let (endpoint, key, status) = {
            let i = self.lock()?;
            (
                i.active_endpoint()?,
                i.key.clone(),
                i.persisted.status.clone(),
            )
        };
        if status.phase != LinkPhase::Linked {
            return Err(CloudError::State);
        }
        let client = self.control_client(&endpoint).await?;
        let challenge = self
            .node_challenge(
                &client,
                &endpoint,
                &key,
                &status,
                EVENT_NOTICE_DEMAND_OPERATION,
            )
            .await?;
        let node_id = status.node_id.clone().ok_or(CloudError::State)?;
        let issued = self.clock.now();
        let mut proof = json!({
            "protocol_version":1,"tenant_id":status.tenant_id,"node_id":node_id,
            "audience":NODE_AUDIENCE,"auth_epoch":status.auth_epoch,
            "issued_at":fmt_time(issued)?,"expires_at":fmt_time(issued+TimeDuration::seconds(60))?,
            "challenge":challenge,"signature":""
        });
        proof.set(
            "signature",
            Value::String(sign_value(&key, &without_signature(&proof))?),
        );
        let response = self
            .control_post_json(
                &endpoint,
                &client,
                event_notice_demand_url(&endpoint.0, &node_id, wait, known)?,
                &proof,
            )
            .await?;
        self.mark_contact();
        EventNoticeDemand::parse(&response)
    }

    /// Send 1 to 50 notices. The recorder's cursor is not moved here: the
    /// caller stores the receipt's `through_id` with [`Self::set_event_notice_cursor`].
    pub async fn push_event_notices(&self, notices: &[EventNoticeOut]) -> Result<NoticeReceipt> {
        if notices.is_empty() || notices.len() > MAX_NOTICES_PER_REQUEST {
            return Err(CloudError::State);
        }
        let (endpoint, key, status) = {
            let i = self.lock()?;
            (
                i.active_endpoint()?,
                i.key.clone(),
                i.persisted.status.clone(),
            )
        };
        if status.phase != LinkPhase::Linked {
            return Err(CloudError::State);
        }
        let client = self.control_client(&endpoint).await?;
        let challenge = self
            .node_challenge(&client, &endpoint, &key, &status, EVENT_NOTICES_OPERATION)
            .await?;
        let node_id = status.node_id.clone().ok_or(CloudError::State)?;
        let issued = self.clock.now();
        let mut batch = json!({
            "protocol_version":1,"tenant_id":status.tenant_id,"node_id":node_id,
            "audience":NODE_AUDIENCE,"auth_epoch":status.auth_epoch,
            "issued_at":fmt_time(issued)?,"expires_at":fmt_time(issued+TimeDuration::seconds(60))?,
            "challenge":challenge,"notices":notices,"signature":""
        });
        batch.set(
            "signature",
            Value::String(sign_value(&key, &without_signature(&batch))?),
        );
        let outcome = self
            .control_post_json(
                &endpoint,
                &client,
                endpoint.join(&format!("v1/nodes/{node_id}/event-notices"))?,
                &batch,
            )
            .await
            .and_then(|response| {
                let invalid = || CloudError::Network("invalid event notice response".into());
                let accepted = response.at("accepted").as_u64().ok_or_else(invalid)? as usize;
                let through_id = response.at("through_id").as_i64().ok_or_else(invalid)?;
                if accepted > notices.len() || through_id < 0 {
                    return Err(invalid());
                }
                Ok(NoticeReceipt {
                    accepted,
                    through_id,
                })
            });
        self.note(&outcome);
        outcome
    }

    /// The highest event id the cloud has taken, `None` before any.
    pub fn event_notice_cursor(&self) -> Option<i64> {
        self.lock()
            .ok()
            .and_then(|inner| inner.persisted.event_notice_cursor)
    }

    /// Store the cursor (durably, beside the link). Cleared by an unlink.
    pub fn set_event_notice_cursor(&self, cursor: i64) -> Result<()> {
        let mut inner = self.lock()?;
        if inner.persisted.status.phase != LinkPhase::Linked
            || inner.persisted.event_notice_cursor == Some(cursor)
        {
            return Ok(());
        }
        let mut candidate = inner.persisted.clone();
        candidate.event_notice_cursor = Some(cursor);
        persist_state(&inner.dir, &candidate)?;
        inner.persisted = candidate;
        Ok(())
    }

    /// Fires when the portal says the demand changed (and on every connect).
    pub(crate) fn event_notice_signal(&self) -> &tokio::sync::Notify {
        &self.signals.event_notices
    }
}
