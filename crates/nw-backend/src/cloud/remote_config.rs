//! What the web portal may do on this recorder, desktop or headless alike.
//!
//! The portal can manage cameras, recording settings and the recording drive.
//! A desktop recorder's window follows those changes (it reloads when the
//! configuration file changes).
//! Requests arrive over the node's signed cloud channel and run through the
//! same JSON-RPC methods as the desktop UI, but only an allowlisted subset,
//! with these extra rules:
//!
//! * every request arrives sealed to this recorder and signed by a device on
//!   its own list of approved devices, so the cloud relays only ciphertext;
//!   answers are sealed too;
//! * who asked, and with which role, comes from that list (the link layer
//!   checks each method's minimum role before a request gets here, and
//!   [`RemoteConfig::execute_from_portal`] checks it again first), never
//!   from the relay; what a request changes is audited as that portal user
//!   and device;
//! * a recording location is only ever one of this node's drives
//!   (`storage.select`, `storage.add`), never a path from the request
//!   (`storage.use_folder` and `storage.add_folder` are refused);
//!   `storage.remove` takes only a recording drive already in use;
//! * a camera address is a network address (`rtsp`, `rtsps`, `rtmp`, `http`,
//!   `https` with a host), never a local file, capture device or other scheme;
//! * stored camera passwords are never sent back (`has_password` instead), and
//!   an update that leaves the password out keeps it;
//! * cloud, playback, viewer and debug settings are not reachable;
//! * camera searches (`camera.discovery.*`) and finding one camera's streams
//!   (`camera.discovery.detect*`, with its limit on refused passwords) stay
//!   inside private networks, and their answers carry no stream URLs or
//!   interface addresses;
//! * this computer's USB cameras are listed and added (`camera.usb.*`) only
//!   while the recorder's own setting allows it (`web_portal.add_usb_cameras`,
//!   off by default, which no portal request can change), only by an owner
//!   or admin on a browser or phone, and by name and an id made up here: a
//!   request never names a device, and an answer never carries its path;
//! * PTZ (`ptz.*`) takes only each command's own fields and a `web-…` owner
//!   id, so it shares the desktop's leases and can never force another
//!   viewer's control to stop;
//! * `talk.probe` only asks whether a camera has a speaker; the sound itself
//!   arrives over the live view room, never through this relay;
//! * event lists say whether a picture was saved (`has_image`), never its file,
//!   and carry each event's score and at most eight of its zone ids (for the
//!   portal's filters and sorting), never zone names or the box;
//! * event lists carry each listed camera's event clip padding
//!   (`clip_padding`: `{camera: {before_s, after_s}}`, from its recording
//!   settings), so the portal plays and downloads an event's clip with the
//!   same padding as the desktop; never anything else of the camera's
//!   settings;
//! * analytics plugins (`plugins.*`: their addresses are local) are managed
//!   as on the desktop's Plugins tab, only by an owner or admin, as the
//!   device list says (`plugins.get|set|status|cameras|discover|inspect|add|
//!   approve|credentials`), with each method's own fields; what they change
//!   is audited as that portal user and device. Plugin pages
//!   (`plugins.pages`, `plugins.web.*`) and drawing history
//!   (`plugins.history`) are open to viewers: pages see the role from the
//!   device list, never from the request;
//! * parameters only the recorder sets (their names start with `_`: who
//!   asks, a plugin page's viewer, the discovery flag, the watermark user)
//!   are removed from every request before it runs, and set here again
//!   where a method needs them;
//! * NeuroWatch's own plugins (`plugins.official.list|check_update|run|job|
//!   cancel`) are set up only by an owner or admin, as the device list says,
//!   with each method's own fields; what they change is audited as that
//!   portal user and device;
//! * restreaming (`restream.get|update|add_stream|update_stream|
//!   remove_stream`) is set up only by an owner or admin, as the device list
//!   says ([`crate::cloud::restream_config`]): never where it listens, and
//!   nothing is opened to the network without a login. Its passwords are
//!   never sent back;
//! * the recorder's own checks ([`crate::cloud::recorder_checks`]): stream
//!   health, picture health and recording gaps are open to viewers; the
//!   recording proof, "Test My System", the days of footage kept, why an
//!   event alerted, and snoozing a camera's alerts are for an owner or
//!   admin. Their settings are not reachable;
//! * a camera's export watermark choice is changed only by an owner or admin,
//!   as the device list says; the audit log names that portal user and
//!   device. The recorder's own watermark setting (`exports`) is not
//!   reachable;
//! * a limited assistant device (`kind: "mcp"`) runs only
//!   [`RemoteConfig::execute_assistant`]: the methods and fields its policy
//!   allows (`crate::cloud::mcp_policy`), a one-time confirmation from a
//!   trusted browser or phone to remove a camera, make a camera record or
//!   keep less, or remove, turn off or narrow an alert rule, answers with
//!   only allowlisted fields, and an audit entry for every request.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::cloud::approvals::Approvals;
use crate::cloud::link::device_trust::{
    allowed_for_actor, min_role_for_method, strip_recorder_context, DeviceKind, DeviceRole,
    PortalActor,
};
use crate::cloud::mcp_policy::{self, McpGrant, Refusal};
use crate::cloud::permits::{Permit, Permits};
use crate::cloud::pictures::{CameraPictures, PER_REQUEST};
use crate::cloud::{recorder_checks, restream_config};
use crate::ipc::handler::{IpcTransport, RpcHandler};
use nw_core::json::ValueExt;

pub struct RemoteConfig {
    rpc: RpcHandler,
    state: Arc<RwLock<AppState>>,
    /// The cameras the portal serves (`CloudNode::served_cameras`): the
    /// others' events and pictures are not relayed (sealed answers are the
    /// one thing the portal cannot read; its page filters them as well).
    /// `None`: not known, nothing hidden.
    served: crate::cloud::link::ServedCameras,
    /// Goes into the ids USB cameras are listed under ([`usb_id`]), so they
    /// say nothing about the device and end with this run of the recorder.
    usb_salt: uuid::Uuid,
    /// One USB camera is added at a time: two requests for the same device
    /// would otherwise both find it unused.
    usb_adding: tokio::sync::Mutex<()>,
    /// What devices allowed the cloud to start; `None`: media requests are refused.
    permits: Option<Arc<Permits>>,
    /// What owners approved the cloud to use; `None`: refused.
    approvals: Option<Arc<Approvals>>,
    /// Where the pictures of a browser's camera tiles come from.
    pictures: Option<Arc<CameraPictures>>,
    /// The whole live diagnostics snapshot.
    diagnostics: Option<crate::cloud::link::DiagnosticsSource>,
}

/// Why USB cameras are neither listed nor added.
const USB_OFF: &str = "Adding USB cameras from the web is turned off on this recorder. Turn it on in the NeuroWatch app on that computer: Settings → Cloud.";
/// Only the recorder's own listing offers devices.
const USB_GONE: &str = "That USB camera is no longer plugged in. Look for USB cameras again.";

/// The most kinds `events.activity` lists as going on at one camera.
const GOING_ON_PER_CAMERA: usize = 8;
/// Most pictures asked for in one `events.thumbnails` request.
const THUMBNAILS_PER_ANSWER: usize = 16;
/// Picture data (base64) per answer: sealed, an answer may be at most 256 KiB
/// (`cloud::link` `MAX_CONFIG_RESULT_BYTES`), and sealing adds a third.
const THUMBNAIL_BYTES: usize = 180_000;

/// An owner or admin of the recorder on a browser or phone, as the
/// recorder's own device list records them.
fn is_manager(actor: &PortalActor) -> bool {
    actor.kind.is_interactive() && matches!(actor.role, Some(DeviceRole::Admin | DeviceRole::Owner))
}

/// Who a portal request is from in the audit log: the user and device the
/// recorder's own device list names (`portal:<user id>`, `cloud:<device id>`).
/// An assistant device is `mcp:<device id>`, with its label, from the
/// cloud or the local connection.
fn caller_of(actor: &PortalActor) -> crate::audit::Caller {
    match &actor.mcp {
        Some(grant) => {
            crate::audit::Caller::mcp(&actor.device_id, &grant.label, grant.source.as_str())
        }
        None => crate::audit::Caller::portal_device(&actor.user_id, &actor.device_id),
    }
}

/// Who a plugin's pages see asking: the portal user in its organisation, an
/// `admin` for an owner or admin and a `viewer` for anyone else.
fn web_viewer(actor: &PortalActor) -> crate::plugin_host::web::Viewer {
    crate::plugin_host::web::Viewer {
        user: format!("portal:{}:{}", actor.tenant, actor.user_id),
        role: if is_manager(actor) { "admin" } else { "viewer" }.into(),
        cameras: vec![],
        session: None,
    }
}

/// A plugin page request (`plugins.pages`, `plugins.web.*`) as the recorder
/// runs it: only the page fields, and who asked as the recorder's own device
/// list says ([`web_viewer`]), whatever the request claimed.
fn page_request(params: &Map<String, Value>, actor: &PortalActor) -> Map<String, Value> {
    let mut request = pick(
        params,
        &[
            "server",
            "path",
            "method",
            "content_type",
            "body_b64",
            "token",
            "offset",
        ],
    );
    request.insert("_nw_web_viewer".into(), json!(web_viewer(actor)));
    request
}

/// Why a camera's data is not relayed.
const PAST_PLAN: &str = "This camera is past the recorder's plan in NeuroWatch Cloud";
/// A method the portal never relays.
const NOT_FROM_PORTAL: &str = "this request is not allowed from the web portal";
/// A relayed method the device's role (from the recorder's own device list)
/// does not allow.
const ROLE_NOT_ALLOWED: &str = "this device's role on this recorder does not allow this request";

type Outcome = Result<Value, String>;

impl RemoteConfig {
    /// `rpc` must share `state` and must not have the cloud handler attached.
    pub fn new(rpc: RpcHandler, state: Arc<RwLock<AppState>>) -> Self {
        Self {
            rpc,
            state,
            served: crate::cloud::link::ServedCameras::default(),
            usb_salt: uuid::Uuid::new_v4(),
            usb_adding: tokio::sync::Mutex::new(()),
            permits: None,
            approvals: None,
            pictures: None,
            diagnostics: None,
        }
    }

    /// Where devices' permissions to start video and exports are kept.
    pub fn with_permits(mut self, permits: Arc<Permits>) -> Self {
        self.permits = Some(permits);
        self
    }

    /// Where owners' approvals of the backup key and hosted plugins are kept.
    pub fn with_approvals(mut self, approvals: Arc<Approvals>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    pub fn with_pictures(mut self, pictures: Arc<CameraPictures>) -> Self {
        self.pictures = Some(pictures);
        self
    }

    pub fn with_diagnostics(mut self, source: crate::cloud::link::DiagnosticsSource) -> Self {
        self.diagnostics = Some(source);
        self
    }

    pub fn with_served_cameras(mut self, served: crate::cloud::link::ServedCameras) -> Self {
        self.served = served;
        self
    }

    /// Local ids of the cameras the portal does not serve.
    async fn hidden_cameras(&self) -> std::collections::HashSet<String> {
        let Some(served) = self.served.read().ok().and_then(|held| held.clone()) else {
            return std::collections::HashSet::new();
        };
        let state = self.state.read().await;
        let reported = crate::cloud::link::reported_camera_ids(&state.config.cameras);
        state
            .config
            .cameras
            .iter()
            .filter(|camera| {
                reported
                    .get(&camera.id)
                    .is_none_or(|id| !served.contains(id))
            })
            .map(|camera| camera.id.clone())
            .collect()
    }

    /// Refuse a request about a camera past the plan.
    async fn check_shown(&self, camera_id: Option<&str>) -> Result<(), String> {
        match camera_id {
            Some(id) if self.hidden_cameras().await.contains(id) => Err(PAST_PLAN.into()),
            _ => Ok(()),
        }
    }

    /// A request as it came from the web portal, opened and checked by the
    /// link layer: sealed to this recorder, signed by `actor`'s device on the
    /// recorder's own list, and allowed for its role. The role map is
    /// checked here again, first, so nothing runs for a role it does not
    /// allow even if a caller skipped the link layer's check.
    pub async fn execute_from_portal(
        &self,
        method: &str,
        params: &Value,
        actor: &PortalActor,
    ) -> Outcome {
        if !allowed_for_actor(actor, method) {
            return Err(if min_role_for_method(method).is_none() {
                NOT_FROM_PORTAL.to_owned()
            } else {
                ROLE_NOT_ALLOWED.to_owned()
            });
        }
        if actor.kind == DeviceKind::Mcp {
            // An assistant runs only with what admission granted it.
            if actor.mcp.is_none() {
                return Err(ROLE_NOT_ALLOWED.to_owned());
            }
            return self
                .execute_assistant(method, params, actor)
                .await
                .map_err(|refusal| refusal.to_string());
        }
        self.execute(method, params, actor).await
    }

    /// A request of an assistant device, admitted by the link layer (or
    /// `mcp.call`) with its grant in `actor.mcp`. Checked again against
    /// the allowlist and policy; a removal, less recording or retention
    /// ([`mcp_policy::camera_update_needs_confirmation`]) or fewer alerts
    /// ([`mcp_policy::alerts_set_needs_confirmation`]) needs the
    /// confirmation admission verified; a policy
    /// limited to some cameras limits what is read; the answer is only
    /// the allowlisted fields ([`mcp_policy::project`]); every request is
    /// audited, as the assistant.
    pub async fn execute_assistant(
        &self,
        method: &str,
        params: &Value,
        actor: &PortalActor,
    ) -> Result<Value, Refusal> {
        let Some(grant) = actor.mcp.as_ref() else {
            return Err(Refusal::new(
                mcp_policy::NOT_ALLOWED,
                "This request was not admitted for an assistant",
            ));
        };
        let outcome = self.run_assistant(method, params, actor, grant).await;
        let entry = mcp_policy::audit_entry(
            &actor.device_id,
            &grant.label,
            grant.source,
            method,
            outcome.as_ref().err(),
        );
        self.state.read().await.audit.record(entry);
        outcome
    }

    async fn run_assistant(
        &self,
        method: &str,
        params: &Value,
        actor: &PortalActor,
        grant: &McpGrant,
    ) -> Result<Value, Refusal> {
        let policy = &grant.policy;
        if actor.kind != DeviceKind::Mcp || !allowed_for_actor(actor, method) {
            return Err(Refusal::new(
                mcp_policy::NOT_ALLOWED,
                "An assistant may not make this request",
            ));
        }
        if !policy.allows_method(method) {
            return Err(Refusal::new(
                mcp_policy::POLICY_DENIED,
                "This assistant's policy does not allow this request",
            ));
        }
        let params = params
            .as_object()
            .ok_or_else(|| Refusal::new(mcp_policy::MALFORMED, "params must be an object"))?;
        let (mut request, _) = mcp_policy::split_request(params);
        request.remove("_portal_viewer");
        mcp_policy::check_request(method, &request, policy)?;
        let confirmed = grant.confirmed == Some(mcp_policy::request_hash(method, &request));
        let refused =
            |error: String| Refusal::new(mcp_policy::REFUSED, mcp_policy::scrub_text(&error, 256));
        let answer = match method {
            "camera.remove" => {
                if !confirmed {
                    return Err(mcp_policy::confirmation_required(method, &request));
                }
                self.execute(method, &Value::Object(request), actor)
                    .await
                    .map_err(refused)?
            }
            "camera.update" => {
                let current = {
                    let state = self.state.read().await;
                    let id = request
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    state
                        .config
                        .cameras
                        .iter()
                        .find(|camera| camera.id == id)
                        .and_then(|camera| {
                            // Whether every camera records: what the stored
                            // camera alone does not say.
                            let facts = mcp_policy::CameraFacts {
                                records_all_cameras: state.config.recording.local_all_cameras,
                            };
                            Some((serde_json::to_value(camera).ok()?, facts))
                        })
                };
                let Some((current, facts)) = current else {
                    return Err(Refusal::new(mcp_policy::REFUSED, "Camera not found"));
                };
                if !confirmed
                    && mcp_policy::camera_update_needs_confirmation(&current, &request, facts)
                {
                    return Err(mcp_policy::confirmation_required(method, &request));
                }
                self.execute(method, &Value::Object(request), actor)
                    .await
                    .map_err(refused)?
            }
            "alerts.set" => {
                let current = self
                    .execute("alerts.get", &json!({}), actor)
                    .await
                    .map_err(refused)?;
                let current_rules = current
                    .get("rules")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let rules = mcp_policy::alert_rules_for_recorder(&request);
                if !confirmed && mcp_policy::alerts_set_needs_confirmation(&current_rules, &rules) {
                    return Err(mcp_policy::confirmation_required(method, &request));
                }
                // The channels as stored (masked; the recorder keeps their
                // secrets): an assistant changes rules only.
                let channels = current.get("channels").cloned().unwrap_or(json!([]));
                self.execute(
                    method,
                    &json!({"channels": channels, "rules": rules}),
                    actor,
                )
                .await
                .map_err(refused)?
            }
            "events.list" => {
                if let Some(ids) = &policy.camera_ids {
                    request
                        .entry("camera_ids")
                        .or_insert_with(|| json!(ids.iter().collect::<Vec<_>>()));
                }
                self.execute(method, &Value::Object(request), actor)
                    .await
                    .map_err(refused)?
            }
            "events.get" | "events.thumbnail" => {
                if !policy.all_cameras() {
                    let event = self
                        .execute("events.get", &json!({"id": request.get("id")}), actor)
                        .await
                        .map_err(refused)?;
                    if !mcp_policy::event_allowed(&event, policy) {
                        return Err(Refusal::new(
                            mcp_policy::CAMERA_NOT_ALLOWED,
                            "This assistant's policy does not include this camera",
                        ));
                    }
                }
                self.execute(method, &Value::Object(request), actor)
                    .await
                    .map_err(refused)?
            }
            _ => self
                .execute(method, &Value::Object(request), actor)
                .await
                .map_err(refused)?,
        };
        Ok(mcp_policy::project(method, &answer, grant))
    }

    pub async fn execute(&self, method: &str, params: &Value, actor: &PortalActor) -> Outcome {
        let mut params = params
            .as_object()
            .cloned()
            .ok_or_else(|| "params must be an object".to_owned())?;
        // Who asks is `actor`: nothing only the recorder sets is taken from
        // the request, even from a caller that skipped the link layer.
        strip_recorder_context(&mut params);
        let params = &params;
        // A camera past the portal's plan: nothing of it is relayed.
        if method == "camera.snapshot"
            || method == "talk.probe"
            || method == "events.bookmark"
            || recorder_checks::handles(method)
            || method.starts_with("ptz.")
        {
            let named = params
                .get("camera_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str);
            self.check_shown(named).await?;
        }
        let answer = self.execute_shown(method, params, actor).await?;
        self.without_hidden(method, answer).await
    }

    /// `answer` without what belongs to cameras past the plan.
    async fn without_hidden(&self, method: &str, mut answer: Value) -> Outcome {
        if !method.starts_with("events.") {
            return Ok(answer);
        }
        let hidden = self.hidden_cameras().await;
        if hidden.is_empty() {
            return Ok(answer);
        }
        let of_hidden = |event: &Value| {
            event
                .at("camera_id")
                .as_str()
                .is_some_and(|camera| hidden.contains(camera))
        };
        match method {
            "events.list" => {
                if let Some(events) = answer.get_mut("events").and_then(Value::as_array_mut) {
                    events.retain(|event| !of_hidden(event));
                }
                if let Some(padding) = answer
                    .get_mut("clip_padding")
                    .and_then(Value::as_object_mut)
                {
                    padding.retain(|camera, _| !hidden.contains(camera));
                }
            }
            "events.wait" => {
                if let Some(notices) = answer.get_mut("notices").and_then(Value::as_array_mut) {
                    notices.retain(|notice| !of_hidden(notice.at("event")));
                }
            }
            "events.sources" => {
                if let Some(cameras) = answer.get_mut("cameras").and_then(Value::as_object_mut) {
                    cameras.retain(|camera, _| !hidden.contains(camera));
                }
            }
            "events.activity" => {
                if let Some(cameras) = answer.get_mut("cameras").and_then(Value::as_object_mut) {
                    cameras.retain(|camera, _| !hidden.contains(camera));
                }
                if let Some(cameras) = answer
                    .get_mut("plugins")
                    .and_then(|inner| inner.get_mut("cameras"))
                    .and_then(Value::as_object_mut)
                {
                    cameras.retain(|camera, _| !hidden.contains(camera));
                }
            }
            "events.get" | "events.bookmark" | "events.update_bookmark" => {
                let event = if answer.get("event").is_some() {
                    answer.at("event")
                } else {
                    &answer
                };
                if of_hidden(event) {
                    return Err(PAST_PLAN.into());
                }
            }
            _ => {}
        }
        Ok(answer)
    }

    async fn execute_shown(
        &self,
        method: &str,
        params: &Map<String, Value>,
        actor: &PortalActor,
    ) -> Outcome {
        match method {
            "plugins.pages" | "plugins.web.request" | "plugins.web.read" => {
                self.call(method, Value::Object(page_request(params, actor)), actor)
                    .await
            }
            "events.list" => {
                // Take the cursor first: notices arriving during the DB read
                // are replayed rather than lost between snapshot and polling.
                let cursor = self
                    .call("events.wait", json!({"timeout_ms":0}), actor)
                    .await?;
                let mut request = params.clone();
                let limit = request
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(200)
                    .clamp(1, 200);
                request.insert("limit".into(), limit.into());
                let mut answer = self
                    .call("events.list", Value::Object(request), actor)
                    .await?;
                if let Some(events) = answer.get_mut("events").and_then(Value::as_array_mut) {
                    for event in events {
                        trim_event_for_zones(event, params.get("zones"));
                    }
                }
                let padding = {
                    let state = self.state.read().await;
                    clip_padding(&state.config.cameras, &answer, params)
                };
                answer.set("clip_padding", Value::Object(padding));
                answer.set("boot", cursor.at("boot").clone());
                answer.set("seq", cursor.at("seq").clone());
                bound_event_list(&mut answer);
                Ok(answer)
            }
            "events.wait" => {
                let mut answer = self.call("events.wait", json!({"boot":params.get("boot"), "after":params.get("after"), "timeout_ms":0}), actor).await?;
                bound_event_notices(&mut answer, params.get("zones"));
                Ok(answer)
            }
            // What a rule or a filter can name (the camera's own kinds, the
            // plugins bound to each camera, the recorder's and cloud's kinds).
            "events.sources" => {
                let mut answer = self.call("events.sources", json!({}), actor).await?;
                bound_event_sources(&mut answer);
                Ok(answer)
            }
            "events.get" => {
                let mut answer = self
                    .call("events.get", json!({"id":params.get("id")}), actor)
                    .await?;
                trim_event_detail(&mut answer);
                Ok(answer)
            }
            "events.activity" => {
                let mut answer = self.event_activity().await?;
                // Plugin status rides along (2026-11-16): one request a tab
                // instead of two. Managers only, as the recorder's own device
                // list says.
                if params.get("plugins") == Some(&Value::Bool(true)) && is_manager(actor) {
                    if let Ok(plugins) = self.call("plugins.cameras", json!({}), actor).await {
                        answer.set("plugins", plugins);
                    }
                }
                Ok(answer)
            }
            // Several event pictures in one answer (2026-11-16): a page of
            // events asks for its pictures in a few requests, not one each.
            "events.thumbnails" => self.event_thumbnails(params, actor).await,
            "camera.pictures" => self.camera_pictures(params).await,
            "stats.diagnostics" => {
                let source = self.diagnostics.as_ref().ok_or(NOT_FROM_PORTAL)?;
                Ok(source().await)
            }
            "events.thumbnail" => {
                if !self.hidden_cameras().await.is_empty() {
                    let event = self
                        .call("events.get", json!({"id":params.get("id")}), actor)
                        .await?;
                    let event = if event.get("event").is_some() {
                        event.at("event")
                    } else {
                        &event
                    };
                    self.check_shown(event.at("camera_id").as_str()).await?;
                }
                self.call("events.thumbnail", json!({"id":params.get("id")}), actor)
                    .await
            }
            m if m.starts_with("ptz.") => {
                self.call(m, Value::Object(ptz_params(m, params)?), actor)
                    .await
            }
            // This device allows the cloud to start one view, talk or export.
            "media.watch" | "media.talk" | "media.export" => {
                let permits = self.permits.as_ref().ok_or(NOT_FROM_PORTAL)?;
                let permit = Permit::from_request(method, params)?;
                self.check_shown(permit.camera()).await?;
                permits.allow(permit);
                Ok(json!({"allowed": true}))
            }
            // Which key Cloud Backup is encrypted to and which hosted plugins
            // get cameras: the portal's word alone is not enough.
            "approvals.get" | "approvals.set_backup_key" | "approvals.set_plugin" => {
                let approvals = self.approvals.as_ref().ok_or(NOT_FROM_PORTAL)?;
                match method {
                    "approvals.set_backup_key" => {
                        approvals.set_backup_key(params, &caller_of(actor), &actor.device_id)?;
                    }
                    "approvals.set_plugin" => {
                        approvals.set_plugin(params, &caller_of(actor), &actor.device_id)?;
                    }
                    _ => {}
                }
                let names: std::collections::HashMap<String, String> = {
                    let state = self.state.read().await;
                    let (running, held) = (&state.config.cameras, &state.config.cameras_over_limit);
                    let cameras = running.iter().chain(held);
                    cameras.map(|c| (c.id.clone(), c.name.clone())).collect()
                };
                Ok(approvals.get(|id| names.get(id).cloned()))
            }
            // Whether the camera has a speaker the browser can talk to.
            "talk.probe" => {
                self.call(
                    "talk.probe",
                    json!({
                        "camera_id": id_of_camera(params)?,
                        "known": params.get("known").and_then(Value::as_bool) == Some(true),
                    }),
                    actor,
                )
                .await
            }
            "camera.snapshot" => {
                self.call(
                    "snapshot.capture",
                    json!({
                        "camera_id": id_of(params)?,
                        (crate::export::watermark::USER_PARAM): crate::export::watermark::PORTAL_USER,
                    }),
                    actor,
                )
                .await
            }
            "events.acknowledge" => self.acknowledge_activity(params, actor).await,
            // Bookmarks: a camera's moment or span with a note, optionally
            // keeping its footage. The portal may delete bookmarks only.
            "events.bookmark" => {
                let mut request = pick(params, &["time_ms", "end_ms", "note", "kept"]);
                request.insert("camera_id".into(), Value::String(id_of_camera(params)?));
                let mut answer = self
                    .call("events.bookmark", Value::Object(request), actor)
                    .await?;
                trim_event(&mut answer);
                Ok(answer)
            }
            "events.update_bookmark" => {
                let mut answer = self
                    .call(
                        "events.update_bookmark",
                        Value::Object(pick(params, &["id", "note", "kept"])),
                        actor,
                    )
                    .await?;
                trim_event(&mut answer);
                Ok(answer)
            }
            "events.delete_bookmark" => {
                let id = params
                    .get("id")
                    .and_then(Value::as_i64)
                    .ok_or("Missing 'id'")?;
                let event = self.call("events.get", json!({"id": id}), actor).await?;
                if event.at("kind") != "bookmark" {
                    return Err("only bookmarks can be deleted from the web portal".into());
                }
                self.call("events.delete", json!({"ids": [id]}), actor).await
            }
            // Alert notifications (channels hold secrets, which the
            // recorder masks in what it returns).
            "alerts.get" => self.call("alerts.get", json!({}), actor).await,
            "alerts.set" => {
                self.call(
                    "alerts.set",
                    Value::Object(pick(params, &["channels", "rules"])),
                    actor,
                )
                .await
            }
            "alerts.test" => {
                self.call(
                    "alerts.test",
                    Value::Object(pick(params, &["channel_id", "channel"])),
                    actor,
                )
                .await
            }
            "alerts.history" => {
                self.call(
                    "alerts.history",
                    Value::Object(pick(params, &["limit"])),
                    actor,
                )
                .await
            }
            // Analytics plugins (a plugin's address is a local path or
            // port): the same settings and status as the desktop, for
            // owners and admins only.
            "plugins.get" | "plugins.status" | "plugins.cameras" | "plugins.discover" => {
                self.plugin_set_up(method, params, actor).await
            }
            "plugins.inspect" | "plugins.add" | "plugins.set" => {
                self.plugin_set_up(method, params, actor).await
            }
            "plugins.approve" | "plugins.credentials" => {
                self.plugin_set_up(method, params, actor).await
            }
            "plugins.history" => {
                self.call("plugins.history", Value::Object(params.clone()), actor)
                    .await
            }
            // NeuroWatch's own plugins (one-click setup): managers only.
            m if m.starts_with("plugins.official.") => {
                let (request, caller) = official_request(m, params, actor)?;
                self.call_as(m, Value::Object(request), &caller).await
            }
            // The recorder's own checks ([`recorder_checks`]).
            "stats.stream_health" | "playback.get_coverage" | "picture_health.status" => {
                self.recorder_check(method, params, actor).await
            }
            "recording.proof.last_report" | "recording.proof.start" | "recording.proof.status" => {
                self.recorder_check(method, params, actor).await
            }
            "storage.retention_forecast" => self.recorder_check(method, params, actor).await,
            "disk_use.get" | "disk_use.clear" | "disk_use.cancel" => {
                self.recorder_check(method, params, actor).await
            }
            "alerts.explain" | "alerts.snooze" | "alerts.unsnooze" => {
                self.recorder_check(method, params, actor).await
            }
            "restream.get" | "restream.update" => self.restream(method, params, actor).await,
            "restream.add_stream" | "restream.update_stream" | "restream.remove_stream" => {
                self.restream(method, params, actor).await
            }
            "config.get" => self.config_get(actor).await,
            "config.set" => self.config_set(params, actor).await,
            "camera.list" => self.camera_list(actor).await,
            "camera.add" => self.camera_add(params, actor).await,
            "camera.update" => self.camera_update(params, actor).await,
            "camera.remove" => {
                self.call("camera.remove", json!({ "id": id_of(params)? }), actor)
                    .await
            }
            "recording.status_all" => self.call("recording.status_all", json!({}), actor).await,
            "recording.set_config" => {
                if params.contains_key("local_storage_path") {
                    return Err(not_remote("a per-camera recording folder"));
                }
                self.call("recording.set_config", Value::Object(params.clone()), actor)
                    .await
            }
            m if m.starts_with("camera.discovery.") => self.discovery(m, params, actor).await,
            "camera.usb.list" => self.usb_list(actor).await,
            "camera.usb.add" => self.usb_add(params, actor).await,
            "storage.list" => {
                let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
                self.call("storage.list", json!({ "all": all }), actor).await
            }
            // A drive from the node's own scan, never a path.
            "storage.select" => {
                let mount_point = params.get("mount_point").cloned().unwrap_or(Value::Null);
                self.call("storage.select", json!({ "mount_point": mount_point }), actor)
                    .await
            }
            // Another recording drive: one from the node's own scan, never a path.
            "storage.add" => {
                let mount_point = params.get("mount_point").cloned().unwrap_or(Value::Null);
                self.call("storage.add", json!({ "mount_point": mount_point }), actor)
                    .await
            }
            // Stop recording to one of the recording drives in use (it is
            // only ever taken off the list; nothing is deleted).
            "storage.remove" => {
                let path = params.get("path").cloned().unwrap_or(Value::Null);
                self.call("storage.remove", json!({ "path": path }), actor)
                    .await
            }
            _ => Err("this request is not allowed from the web portal".to_owned()),
        }
    }

    async fn call(&self, method: &str, params: Value, actor: &PortalActor) -> Outcome {
        // Named in the audit log as the portal user and device the
        // recorder's own device list names.
        self.call_as(method, params, &caller_of(actor)).await
    }

    /// A plugin set-up method ([`plugin_request`]): owners and admins only,
    /// with the method's own fields, audited as the portal user and device.
    async fn plugin_set_up(
        &self,
        method: &str,
        params: &Map<String, Value>,
        actor: &PortalActor,
    ) -> Outcome {
        let (request, caller) = plugin_request(method, params, actor)?;
        self.call_as(method, Value::Object(request), &caller).await
    }

    /// Restreaming's settings ([`restream_config::request`]), for an owner or
    /// admin only.
    async fn restream(
        &self,
        method: &str,
        params: &Map<String, Value>,
        actor: &PortalActor,
    ) -> Outcome {
        if !is_manager(actor) {
            return Err(RESTREAM_FOR_MANAGERS.to_owned());
        }
        let request = {
            let state = self.state.read().await;
            restream_config::request(method, params, &state.config.restream)?
        };
        self.call(method, Value::Object(request), actor).await
    }

    /// One of the recorder's own checks ([`recorder_checks`]).
    async fn recorder_check(
        &self,
        method: &str,
        params: &Map<String, Value>,
        actor: &PortalActor,
    ) -> Outcome {
        if recorder_checks::MANAGER_METHODS.contains(&method) && !is_manager(actor) {
            return Err(ROLE_NOT_ALLOWED.to_owned());
        }
        let request = recorder_checks::request(method, params)?;
        let answer = self.call(method, Value::Object(request), actor).await?;
        if method == "alerts.explain" {
            self.check_shown(answer.at("camera_id").as_str()).await?;
        }
        let hidden = self.hidden_cameras().await;
        Ok(recorder_checks::answer(method, params, &answer, &hidden))
    }

    /// [`Self::call`], named `caller` in the audit log.
    async fn call_as(&self, method: &str, params: Value, caller: &crate::audit::Caller) -> Outcome {
        let response = self
            .rpc
            .dispatch_as(
                &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
                IpcTransport::Protected,
                caller,
            )
            .await;
        match response.get("error") {
            Some(error) => Err(error
                .at("message")
                .as_str()
                .unwrap_or("request failed")
                .to_owned()),
            None => Ok(response.at("result").clone()),
        }
    }

    async fn camera_list(&self, actor: &PortalActor) -> Outcome {
        let mut cameras = redact_all(self.call("camera.list", json!({}), actor).await?);
        let policies = self
            .call("recording.policy_status", json!({}), actor)
            .await?;
        if let Some(cameras) = cameras.as_array_mut() {
            for camera in cameras {
                let id = camera.at("id").as_str().unwrap_or_default().to_owned();
                if let Some(policy) = policies.get(&id) {
                    camera.set("recording_policy_status", policy.clone());
                }
            }
        }
        Ok(cameras)
    }

    /// `events.activity`: per camera, events to acknowledge, whether
    /// anything goes on, and what (`going_on`, at most
    /// [`GOING_ON_PER_CAMERA`]).
    async fn event_activity(&self) -> Outcome {
        let (db, hub) = {
            let state = self.state.read().await;
            (Arc::clone(&state.db), Arc::clone(&state.events))
        };
        tokio::task::spawn_blocking(move || {
            hub.flush();
            let conn = db.lock().map_err(|_| "event database unavailable".to_owned())?;
            let mut statement = conn.prepare(&format!("SELECT camera_id, SUM(acknowledged = 0), COALESCE(MAX(CASE WHEN acknowledged = 0 THEN id END),0), SUM(end_ts IS NULL) FROM events WHERE event_type IN {} AND camera_id IS NOT NULL GROUP BY camera_id", nw_core::event::EventKind::ACTIVITY_SQL)).map_err(|e| e.to_string())?;
            let rows = statement.query_map([], |row| Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,i64>(3)?))).map_err(|e| e.to_string())?;
            let mut cameras = Map::new();
            for row in rows { let (id,pending,through_id,active) = row.map_err(|e| e.to_string())?; cameras.insert(id,json!({"pending":pending,"through_id":through_id,"active":active>0,"going_on":[]})); }
            // What is going on at each camera (2026-11-23): each kind once,
            // an `object` by the plugin's name for it ("Car"), oldest first,
            // so a tile names it instead of saying "Motion" for everything.
            let mut statement = conn.prepare(&format!("SELECT camera_id, event_type, detail FROM events WHERE end_ts IS NULL AND event_type IN {} AND camera_id IS NOT NULL ORDER BY ts, id", nw_core::event::EventKind::ACTIVITY_SQL)).map_err(|e| e.to_string())?;
            let rows = statement.query_map([], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?))).map_err(|e| e.to_string())?;
            for row in rows {
                let (id, kind, detail) = row.map_err(|e| e.to_string())?;
                let entry = if kind == "object" { json!({"kind":kind,"detail":detail}) } else { json!({"kind":kind}) };
                if let Some(going_on) = cameras.get_mut(&id).and_then(|camera| camera.get_mut("going_on").and_then(Value::as_array_mut)) {
                    if !going_on.contains(&entry) && going_on.len() < GOING_ON_PER_CAMERA { going_on.push(entry); }
                }
            }
            Ok(json!({"cameras":cameras}))
        }).await.map_err(|e| e.to_string())?
    }

    /// `camera_ids` (at most [`PER_REQUEST`]) → their latest small pictures
    /// ([`CameraPictures::answer`]); a camera past the plan has none.
    async fn camera_pictures(&self, params: &Map<String, Value>) -> Outcome {
        let pictures = self.pictures.as_ref().ok_or(NOT_FROM_PORTAL)?;
        let ids: std::collections::BTreeSet<String> = params
            .get("camera_ids")
            .and_then(Value::as_array)
            .ok_or("Missing 'camera_ids'")?
            .iter()
            .map(|id| id.as_str().map(str::to_owned).ok_or("invalid camera id"))
            .collect::<Result<_, _>>()?;
        if ids.is_empty() || ids.len() > PER_REQUEST {
            return Err(format!("ask for 1 to {PER_REQUEST} cameras"));
        }
        let hidden = self.hidden_cameras().await;
        let (past_plan, shown): (Vec<_>, Vec<_>) =
            ids.into_iter().partition(|id| hidden.contains(id));
        let mut answer = pictures.answer(shown, THUMBNAIL_BYTES).await;
        if let Some(missing) = answer.get_mut("missing").and_then(Value::as_array_mut) {
            missing.extend(past_plan.into_iter().map(Value::from));
        }
        Ok(answer)
    }

    /// `ids` (at most [`THUMBNAILS_PER_ANSWER`]) → `images {id: picture}` as
    /// `events.thumbnail` answers, as many as fit [`THUMBNAIL_BYTES`] (the
    /// first always does), and `more`: the ids left for another request.
    async fn event_thumbnails(&self, params: &Map<String, Value>, actor: &PortalActor) -> Outcome {
        let ids: Vec<i64> = params
            .get("ids")
            .and_then(Value::as_array)
            .ok_or("Missing 'ids'")?
            .iter()
            .map(|id| id.as_i64().filter(|id| *id > 0).ok_or("invalid event id"))
            .collect::<Result<_, _>>()?;
        if ids.is_empty() || ids.len() > THUMBNAILS_PER_ANSWER {
            return Err(format!("ask for 1 to {THUMBNAILS_PER_ANSWER} pictures"));
        }
        let hidden = self.hidden_cameras().await;
        let mut images = Map::new();
        let mut more = Vec::new();
        let mut used = 0;
        for id in ids {
            if !more.is_empty() {
                more.push(id);
                continue;
            }
            if !hidden.is_empty() {
                let Ok(event) = self.call("events.get", json!({ "id": id }), actor).await else {
                    continue;
                };
                let event = if event.get("event").is_some() {
                    event.at("event")
                } else {
                    &event
                };
                if event
                    .at("camera_id")
                    .as_str()
                    .is_some_and(|camera| hidden.contains(camera))
                {
                    continue;
                }
            }
            let picture = match self
                .call("events.thumbnail", json!({ "id": id }), actor)
                .await
            {
                Ok(picture) => picture,
                Err(_) => json!({ "available": false }),
            };
            let size = picture.at("jpeg_b64").as_str().map_or(0, str::len);
            if !images.is_empty() && used + size > THUMBNAIL_BYTES {
                more.push(id);
                continue;
            }
            used += size;
            images.insert(id.to_string(), picture);
        }
        Ok(json!({ "images": images, "more": more }))
    }

    async fn acknowledge_activity(
        &self,
        params: &Map<String, Value>,
        actor: &PortalActor,
    ) -> Outcome {
        if let Some(ids) = params.get("ids").and_then(Value::as_array) {
            if ids.is_empty()
                || ids.len() > 200
                || ids.iter().any(|id| id.as_i64().is_none_or(|id| id <= 0))
            {
                return Err("invalid event ids".into());
            }
            return self
                .call(
                    "events.acknowledge",
                    json!({"ids":ids,"acknowledged":true}),
                    actor,
                )
                .await;
        }
        let camera = params
            .get("camera_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .ok_or("camera id required")?
            .to_owned();
        let through = params
            .get("through_id")
            .and_then(Value::as_i64)
            .filter(|id| *id > 0)
            .ok_or("event cutoff required")?;
        let mut changed = 0;
        loop {
            let (db, hub) = {
                let state = self.state.read().await;
                (Arc::clone(&state.db), Arc::clone(&state.events))
            };
            let camera = camera.clone();
            let ids: Vec<i64> = tokio::task::spawn_blocking(move || -> Result<Vec<i64>,String> {
                hub.flush();
                let conn=db.lock().map_err(|_|"event database unavailable".to_owned())?;
                let mut statement=conn.prepare(&format!("SELECT id FROM events WHERE camera_id=?1 AND id<=?2 AND acknowledged=0 AND event_type IN {} LIMIT 500", nw_core::event::EventKind::ACTIVITY_SQL)).map_err(|e|e.to_string())?;
                let rows=statement.query_map(rusqlite::params![camera,through],|row|row.get(0)).map_err(|e|e.to_string())?;
                rows.collect::<rusqlite::Result<Vec<i64>>>().map_err(|e|e.to_string())
            }).await.map_err(|e|e.to_string())??;
            if ids.is_empty() {
                break;
            }
            let answer = self
                .call(
                    "events.acknowledge",
                    json!({"ids":ids,"acknowledged":true}),
                    actor,
                )
                .await?;
            changed += answer.at("changed").as_u64().unwrap_or(0);
        }
        Ok(json!({"changed":changed}))
    }

    /// A camera search on the portal's behalf: only the fields each call
    /// takes, always as a portal request, and no addresses or URLs back.
    async fn discovery(
        &self,
        method: &str,
        params: &Map<String, Value>,
        actor: &PortalActor,
    ) -> Outcome {
        let fields: &[&str] = match method {
            "camera.discovery.interfaces" => &[],
            "camera.discovery.start" => &["scope", "interface", "cidr"],
            "camera.discovery.results" | "camera.discovery.cancel" => &["scan_id"],
            "camera.discovery.lookup" => &["address", "port"],
            "camera.discovery.profiles" => &["candidate_id", "username", "password_b64"],
            "camera.discovery.test" => &["candidate_id", "stream_id"],
            "camera.discovery.add" => &[
                "candidate_id",
                "main_stream_id",
                "sub_stream_id",
                "name",
                "record",
            ],
            "camera.discovery.detect" => &["address", "port", "username", "password_b64"],
            "camera.discovery.detect_status" | "camera.discovery.detect_cancel" => &["detect_id"],
            _ => return Err("this request is not allowed from the web portal".to_owned()),
        };
        let mut request: Map<String, Value> = params
            .iter()
            .filter(|(key, _)| fields.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        request.insert("_portal".into(), Value::Bool(true));
        let mut answer = self.call(method, Value::Object(request), actor).await?;
        match method {
            "camera.discovery.interfaces" => {
                for iface in answer
                    .get_mut("interfaces")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    if let Some(fields) = iface.as_object_mut() {
                        fields.remove("address");
                    }
                }
            }
            "camera.discovery.profiles"
            | "camera.discovery.detect"
            | "camera.discovery.detect_status" => {
                if let Some(fields) = answer.as_object_mut() {
                    fields.remove("onvif_device_url");
                    fields.remove("open_ports");
                }
                for stream in answer
                    .get_mut("streams")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    if let Some(fields) = stream.as_object_mut() {
                        fields.remove("url");
                    }
                }
            }
            "camera.discovery.add" => answer = redact(answer),
            // Devices heard on another subnet stay on the recorder's own
            // desktop, which alone may change their address.
            "camera.discovery.start" | "camera.discovery.results" => {
                if let Some(candidates) = answer.get_mut("candidates").and_then(Value::as_array_mut)
                {
                    candidates
                        .retain(|c| c.get("wrong_subnet").and_then(Value::as_bool) != Some(true));
                }
            }
            _ => {}
        }
        Ok(answer)
    }

    /// The USB cameras plugged into this computer, as the recorder lists
    /// them now, or why they are not for the portal: the recorder's own
    /// setting is off, or who asks is not an owner or admin.
    async fn usb_devices(&self, actor: &PortalActor) -> Result<Vec<Value>, String> {
        if !is_manager(actor) {
            return Err(ROLE_NOT_ALLOWED.to_owned());
        }
        if !self.state.read().await.config.web_portal.add_usb_cameras {
            return Err(USB_OFF.to_owned());
        }
        let mut listed = self.call("camera.local_devices", json!({}), actor).await?;
        Ok(listed
            .get_mut("devices")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default())
    }

    /// The id a USB camera is listed under: the same device keeps it while
    /// the recorder runs, and it says nothing about the device.
    fn usb_id(&self, device: &Value) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.usb_salt.as_bytes());
        hash.update(device.at("url").as_str().unwrap_or_default());
        hash.finalize()
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// `camera.usb.list`: each USB camera's name, its id here, and whether a
    /// camera already uses it. Never its path.
    async fn usb_list(&self, actor: &PortalActor) -> Outcome {
        let devices: Vec<Value> = self
            .usb_devices(actor)
            .await?
            .iter()
            .map(|device| {
                json!({
                    "device_id": self.usb_id(device),
                    "name": device.at("name"),
                    "added": !device.at("camera_id").is_null(),
                })
            })
            .collect();
        Ok(json!({ "devices": devices }))
    }

    /// `camera.usb.add {device_id, name, record}`: one of the USB cameras
    /// listed right now. The address comes from that listing, never from the
    /// request.
    async fn usb_add(&self, params: &Map<String, Value>, actor: &PortalActor) -> Outcome {
        let _one_at_a_time = self.usb_adding.lock().await;
        let wanted = params
            .get("device_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let devices = self.usb_devices(actor).await?;
        let device = devices
            .iter()
            .find(|device| self.usb_id(device) == wanted)
            .ok_or(USB_GONE)?;
        if !device.at("camera_id").is_null() {
            return Err("That USB camera is already on this recorder.".to_owned());
        }
        // The audit log names the portal user and device that asked.
        Ok(redact(
            self.call("camera.add", usb_camera(device, params), actor)
                .await?,
        ))
    }

    async fn config_get(&self, actor: &PortalActor) -> Outcome {
        let config = self.call("config.get", json!({}), actor).await?;
        // Desktop or headless: the portal offers desktop notifications only
        // where there is a desktop to show them on.
        let headless = self.state.read().await.headless();
        let mut settings = json!({
            "site_name": config.at("site_name"),
            "recording": config.at("recording"),
            "events": config.at("events"),
            "headless": headless,
            // What adding a camera offers here; a recorder without it has
            // neither. The USB choice is made on the recorder only.
            "camera_adding": {
                "find_streams": true,
                "usb": config.at("web_portal").at("add_usb_cameras") == &Value::Bool(true),
            },
        });
        // The recorder's time zone setting ("": the system time zone) and the
        // zone its local times follow now, as the core says them. Passed on
        // only when the core has them, so the portal offers the setting only
        // where the recorder takes it.
        for key in ["timezone", "timezone_effective"] {
            if let Some(value) = config.get(key) {
                settings.set(key, value.clone());
            }
        }
        Ok(settings)
    }

    async fn config_set(&self, params: &Map<String, Value>, actor: &PortalActor) -> Outcome {
        for (key, value) in params {
            match key.as_str() {
                "site_name" => {
                    let name = value.as_str().unwrap_or_default().trim();
                    if name.is_empty() || name.chars().count() > 64 {
                        return Err("site name must be 1 to 64 characters".to_owned());
                    }
                }
                "recording" => check_recording_settings(value)?,
                // The core bounds the values; only these are reachable: event
                // history, the camera event port and how event pictures are
                // made. The core changes only the fields sent.
                "events" => {
                    let fields = value
                        .as_object()
                        .ok_or_else(|| "event settings must be an object".to_owned())?;
                    if let Some(other) = fields
                        .keys()
                        .find(|key| !PORTAL_EVENT_SETTINGS.contains(&key.as_str()))
                    {
                        return Err(not_remote(other));
                    }
                }
                "timezone" => check_timezone(value)?,
                other => return Err(not_remote(other)),
            }
        }
        self.call("config.set", Value::Object(params.clone()), actor)
            .await
    }

    async fn camera_add(&self, params: &Map<String, Value>, actor: &PortalActor) -> Outcome {
        if let Some(motion) = params.get("motion") {
            crate::onvif_events::validate_settings(motion)?;
        }
        let mut camera = params.clone();
        // Who asked comes from the recorder's own device list, never from a
        // field of the request, and is never stored with a camera.
        camera.remove("_portal_viewer");
        if !camera.contains_key("id") {
            camera.insert("id".into(), uuid::Uuid::new_v4().to_string().into());
        }
        check_camera_id(camera.get("id").unwrap_or(&Value::Null))?;
        check_network_addresses(&Value::Object(camera.clone()))?;
        if camera.contains_key("tls") {
            return Err(not_remote(CERTIFICATE_TRUST));
        }
        if local_storage_path(&camera).is_some() {
            return Err(not_remote("a per-camera recording folder"));
        }
        if privacy_masks(&camera) != Value::Null {
            return Err(not_remote("Privacy masks"));
        }
        if watermark_choice(&camera) != Value::Null && !is_manager(actor) {
            return Err(WATERMARK_MANAGERS_ONLY.into());
        }
        for (key, default) in [
            ("notes", json!("")),
            ("transport", json!("tcp")),
            ("sub_url", Value::Null),
            ("username", Value::Null),
            ("password_b64", Value::Null),
            ("wall_position", Value::Null),
        ] {
            camera.entry(key).or_insert(default);
        }
        // The audit log names the portal user and device that asked.
        Ok(redact(
            self.call("camera.add", Value::Object(camera), actor)
                .await?,
        ))
    }

    /// Changes only the fields sent; a password left out is kept.
    async fn camera_update(&self, params: &Map<String, Value>, actor: &PortalActor) -> Outcome {
        if let Some(motion) = params.get("motion") {
            crate::onvif_events::validate_settings(motion)?;
        }
        let id = id_of(params)?;
        // Only what the request sets: a camera the desktop gave a local
        // source keeps it when the portal edits something else.
        check_network_addresses(&Value::Object(params.clone()))?;
        if params.contains_key("tls") {
            return Err(not_remote(CERTIFICATE_TRUST));
        }
        let current = {
            let st = self.state.read().await;
            let camera = st
                .config
                .cameras
                .iter()
                .find(|camera| camera.id == id)
                .ok_or_else(|| "Camera not found".to_owned())?;
            serde_json::to_value(camera).map_err(|e| e.to_string())?
        };
        let mut camera = current.as_object().cloned().unwrap_or_default();
        let mut changes = params.clone();
        // Who asked comes from the recorder's own device list, never from a
        // field of the request, and is never stored with a camera.
        changes.remove("_portal_viewer");
        // The portal is never told a USB camera's address (`redact`), so one
        // sent back empty changes nothing.
        if is_usb(&current) {
            for key in ["url", "sub_url", "streams"] {
                if changes.get(key).is_some_and(is_blank) {
                    changes.remove(key);
                }
            }
        }
        let mut changes = Value::Object(changes);
        crate::camera_credentials::preserve_url_credentials(&current, &mut changes);
        let changes = changes
            .as_object()
            .ok_or("camera changes must be an object")?;
        for (key, value) in changes {
            if key == "recording" {
                if let (Some(existing), Some(changes)) = (
                    camera.get_mut(key).and_then(Value::as_object_mut),
                    value.as_object(),
                ) {
                    for (field, new_value) in changes {
                        if field == "local" {
                            if let (Some(local), Some(local_changes)) = (
                                existing.get_mut(field).and_then(Value::as_object_mut),
                                new_value.as_object(),
                            ) {
                                local.extend(local_changes.clone());
                                continue;
                            }
                        }
                        existing.insert(field.clone(), new_value.clone());
                    }
                    continue;
                }
            }
            camera.insert(key.clone(), value.clone());
        }
        if crate::camera_credentials::moves_stored_credentials(
            &current,
            &Value::Object(camera.clone()),
            &Value::Object(changes.clone()),
        ) {
            return Err(
                "To use a new camera address, enter the camera's username and password again"
                    .into(),
            );
        }
        // The recording folder of a camera is local configuration only.
        if local_storage_path(&camera)
            != local_storage_path(current.as_object().unwrap_or(&Map::new()))
        {
            return Err(not_remote("a per-camera recording folder"));
        }
        // So are its privacy masks: set on the recorder's desktop, by an
        // administrator. The portal neither adds nor removes them.
        if privacy_masks(&camera) != privacy_masks(current.as_object().unwrap_or(&Map::new())) {
            return Err(not_remote("Privacy masks"));
        }
        // Whether its exports and snapshots are watermarked: changed only by
        // an owner or admin, as the recorder's own device list says (anyone
        // else could otherwise leave the watermark out of the portal's own
        // exports).
        if watermark_choice(&camera) != watermark_choice(current.as_object().unwrap_or(&Map::new()))
            && !is_manager(actor)
        {
            return Err(WATERMARK_MANAGERS_ONLY.into());
        }
        // The audit log names the portal user and device that asked.
        Ok(redact(
            self.call("camera.update", Value::Object(camera), actor)
                .await?,
        ))
    }
}

/// Most zone ids one listed event carries to the portal (the answer of 200
/// events must stay well inside what one result may hold).
const MAX_LISTED_ZONES: usize = 8;
/// Leave room for the signed reply head, encryption and base64 expansion
/// within the existing 256 KiB relay limit.
const EVENT_REPLY_BYTES: usize = 180_000;

/// The event clip padding (`{before_s, after_s}`, the camera's recording
/// settings) of each camera an `events.list` answer lists an event of, or its
/// request names (`camera_ids`): an event's clip runs from `before_s` before
/// its start to `after_s` after its end. Cameras the recorder does not have
/// are left out (the portal then uses the defaults, 10 s and 15 s).
fn clip_padding(
    cameras: &[nw_core::camera::CameraConfig],
    answer: &Value,
    request: &Map<String, Value>,
) -> Map<String, Value> {
    let listed = answer
        .at("events")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|event| event.at("camera_id").as_str());
    let named = request
        .get("camera_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let mut padding = Map::new();
    for id in listed.chain(named) {
        if padding.contains_key(id) {
            continue;
        }
        if let Some(camera) = cameras.iter().find(|camera| camera.id == id) {
            padding.insert(
                id.to_owned(),
                json!({
                    "before_s": camera.recording.event_pre_sec,
                    "after_s": camera.recording.event_post_sec,
                }),
            );
        }
    }
    padding
}

/// Bulk history stays small; analysis metadata (the box, zone names) is
/// fetched for a selection only.
fn trim_event(event: &mut Value) {
    trim_event_for_zones(event, None);
}

fn trim_event_for_zones(event: &mut Value, wanted: Option<&Value>) {
    if let Some(fields) = event.as_object_mut() {
        // Whether a picture was saved, never its file name.
        let has_image = fields
            .get("thumbnail")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty());
        let score = fields.get("score").and_then(Value::as_f64);
        let mut zones: Vec<&str> = fields
            .get("zones")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|zone| !zone.is_empty() && zone.len() <= 64)
            .collect();
        // A zone-filtered view must see a matching id even when an event
        // has more zones than can travel in a bulk notice.
        if let Some(wanted) = wanted.and_then(Value::as_array) {
            zones.sort_by_key(|zone| !wanted.iter().any(|id| id.as_str() == Some(*zone)));
        }
        zones.truncate(MAX_LISTED_ZONES);
        let zones = json!(zones);
        fields.retain(|key, _| {
            [
                "id",
                "kind",
                "camera_id",
                "start_ms",
                "end_ms",
                "source",
                "detail",
                "topic",
                "acknowledged",
                "kept",
                "detection",
                "plugin",
                "legacy",
            ]
            .contains(&key.as_str())
        });
        if has_image {
            fields.insert("has_image".into(), Value::Bool(true));
        }
        // The score and a few zone ids (2026-12-22), so the portal shows and
        // sorts by the score and keeps new events to its zone filter.
        if let Some(score) = score.filter(|score| (0.0..=1.0).contains(score)) {
            fields.insert("score".into(), score.into());
        }
        if zones.as_array().is_some_and(|zones| !zones.is_empty()) {
            fields.insert("zones".into(), zones);
        }
        for key in ["detail", "topic"] {
            if let Some(Value::String(text)) = fields.get_mut(key) {
                clip_event_text(text, 256);
            }
        }
    }
}

/// A JSON string's content can require more bytes on the wire than in UTF-8.
fn clip_event_text(text: &mut String, max: usize) {
    let mut encoded_bytes = 0;
    *text = text
        .chars()
        .take_while(|ch| {
            encoded_bytes += match ch {
                '\u{0}'..='\u{1f}' => 6,
                '"' | '\\' => 2,
                _ => ch.len_utf8(),
            };
            encoded_bytes <= max
        })
        .collect();
}

/// Older clients use a full page to decide whether more history exists.
/// Keep the rows and their score cursors, reducing optional metadata only
/// when their combined serialized size would exceed the relay budget.
fn bound_event_list(answer: &mut Value) {
    for max_zones in (0..MAX_LISTED_ZONES).rev() {
        if answer.to_string().len() <= EVENT_REPLY_BYTES {
            return;
        }
        if let Some(events) = answer.get_mut("events").and_then(Value::as_array_mut) {
            for event in events {
                if max_zones == 0 {
                    if let Some(fields) = event.as_object_mut() {
                        fields.remove("zones");
                    }
                } else if let Some(zones) = event.get_mut("zones").and_then(Value::as_array_mut) {
                    zones.truncate(max_zones);
                }
            }
        }
    }
    // In a densely populated page the existing text fields may also need
    // a smaller budget. Keep identities and all paging fields intact.
    for max in [128, 64] {
        if answer.to_string().len() <= EVENT_REPLY_BYTES {
            return;
        }
        if let Some(events) = answer.get_mut("events").and_then(Value::as_array_mut) {
            for event in events {
                for key in ["detail", "topic"] {
                    if let Some(Value::String(text)) = event.get_mut(key) {
                        clip_event_text(text, max);
                    }
                }
                if let Some(Value::String(name)) = event
                    .get_mut("plugin")
                    .and_then(|plugin| plugin.get_mut("name"))
                {
                    clip_event_text(name, max);
                }
            }
        }
    }
}

/// Return a prefix of the notices that fits inside the relay budget. The next
/// poll starts just after that prefix, including when fewer than 200 fit.
fn bound_event_notices(answer: &mut Value, wanted: Option<&Value>) {
    if let Some(notices) = answer.get_mut("notices").and_then(Value::as_array_mut) {
        notices.truncate(200);
        let mut bytes = 256;
        let mut count = 0;
        for notice in notices.iter_mut() {
            if let Some(event) = notice.get_mut("event") {
                trim_event_for_zones(event, wanted);
            }
            bytes += notice.to_string().len() + 1;
            if bytes > EVENT_REPLY_BYTES {
                break;
            }
            count += 1;
        }
        notices.truncate(count);
        if let Some(last) = notices.last() {
            let seq = last.at("seq").clone();
            answer.set("seq", seq);
        }
    }
}

/// The new source choices share the same relay budget as event pages. Keep
/// the existing kind/plugin capabilities and reduce only the added lists.
fn bound_event_sources(answer: &mut Value) {
    for max in [32, 16, 8, 4, 2, 1, 0] {
        if answer.to_string().len() <= EVENT_REPLY_BYTES {
            return;
        }
        if let Some(cameras) = answer.get_mut("cameras").and_then(Value::as_object_mut) {
            for camera in cameras.values_mut() {
                for key in ["objects", "zones"] {
                    if let Some(items) = camera.get_mut(key).and_then(Value::as_array_mut) {
                        items.truncate(max);
                    }
                }
            }
        }
    }
}

fn trim_event_detail(event: &mut Value) {
    let score = event
        .at("score")
        .as_f64()
        .filter(|score| (0.0..=1.0).contains(score));
    let zones: Vec<String> = event
        .at("zones")
        .as_array()
        .map(|zones| {
            zones
                .iter()
                .take(32)
                .filter_map(Value::as_str)
                .filter(|zone| !zone.is_empty() && zone.len() <= 64)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let names: serde_json::Map<String, Value> = zones
        .iter()
        .filter_map(|id| {
            event.at("zone_names")[id]
                .as_str()
                .map(|name| (id.clone(), Value::String(name.chars().take(128).collect())))
        })
        .collect();
    let bbox = event
        .at("bbox")
        .as_array()
        .filter(|bbox| {
            bbox.len() == 4
                && bbox.iter().all(|value| {
                    value
                        .as_f64()
                        .is_some_and(|value| (0.0..=1.0).contains(&value))
                })
        })
        .cloned();
    trim_event(event);
    event.set("score", json!(score));
    event.set("zones", json!(zones));
    event.set("zone_names", Value::Object(names));
    event.set("bbox", json!(bbox));
}

/// A PTZ request from the portal: only the fields its method takes, and an
/// owner id of the portal's own (`web-…`), so a browser can never take over
/// or force-stop the desktop's control.
fn ptz_params(method: &str, params: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let fields: &[&str] = match method {
        "ptz.capabilities" => &["refresh"],
        "ptz.presets" | "ptz.stop" | "ptz.home" => &[],
        // The relay is slower than a desktop: a held move may keep a longer
        // lease (the recorder bounds it to 3 s and the camera's own timeout).
        "ptz.move" => &["pan", "tilt", "zoom", "lease_ms"],
        "ptz.relative" => &["pan", "tilt", "zoom"],
        "ptz.goto_preset" | "ptz.delete_preset" => &["token"],
        "ptz.save_preset" => &["name", "token"],
        _ => return Err("this request is not allowed from the web portal".to_owned()),
    };
    let client = params
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("web-") && id.len() <= 64)
        .ok_or_else(|| "PTZ client id must be the web portal's own".to_owned())?;
    let mut request = Map::new();
    request.insert("camera_id".into(), Value::String(id_of_camera(params)?));
    request.insert("client_id".into(), Value::String(client.to_owned()));
    for field in fields {
        if let Some(value) = params.get(*field) {
            request.insert((*field).to_owned(), value.clone());
        }
    }
    Ok(request)
}

/// A plugin set-up request from the portal as the recorder runs it: only
/// the method's own fields, and who asked (for the audit log). Refused for
/// any other method, and unless `actor` is an owner or admin on the
/// recorder's own device list, as for NeuroWatch's own plugins
/// ([`official_request`]): the link layer's role map says the same, and
/// this holds even for a caller that skipped it.
fn plugin_request(
    method: &str,
    params: &Map<String, Value>,
    actor: &PortalActor,
) -> Result<(Map<String, Value>, crate::audit::Caller), String> {
    let fields: &[&str] = match method {
        "plugins.get" | "plugins.status" | "plugins.cameras" | "plugins.discover" => &[],
        "plugins.inspect" | "plugins.add" => &["id", "address"],
        "plugins.set" => &["servers", "bindings"],
        "plugins.approve" => &["server", "public_key"],
        "plugins.credentials" => &["server", "credential"],
        _ => return Err(NOT_FROM_PORTAL.to_owned()),
    };
    if !is_manager(actor) {
        return Err(PLUGINS_FOR_MANAGERS.to_owned());
    }
    Ok((pick(params, fields), caller_of(actor)))
}

/// Why a portal user who is not an owner or admin cannot see or change the
/// recorder's plugin set-up.
const PLUGINS_FOR_MANAGERS: &str =
    "Only an owner or admin of this recorder in NeuroWatch Cloud can manage its plugins";

/// Why a portal user who is not an owner or admin cannot see or change
/// restreaming.
const RESTREAM_FOR_MANAGERS: &str =
    "Only an owner or admin of this recorder in NeuroWatch Cloud can set up restreaming";

/// Why a portal user who is not an owner or admin cannot set up NeuroWatch's
/// own plugins.
const OFFICIAL_FOR_MANAGERS: &str =
    "Only an owner or admin of this recorder in NeuroWatch Cloud can set up NeuroWatch's own plugins";

/// A `plugins.official.*` request from the portal as the recorder runs it:
/// only the method's own fields, and who asked (for the audit log). Refused
/// for any other `plugins.official.*` name, and unless `actor` is an owner or
/// admin on the recorder's own device list.
fn official_request(
    method: &str,
    params: &Map<String, Value>,
    actor: &PortalActor,
) -> Result<(Map<String, Value>, crate::audit::Caller), String> {
    let fields: &[&str] = match method {
        "plugins.official.list" => &[],
        "plugins.official.check_update" => &["plugin"],
        "plugins.official.run" => &["plugin", "action"],
        "plugins.official.job" | "plugins.official.cancel" => &["job"],
        _ => return Err("this request is not allowed from the web portal".to_owned()),
    };
    if !is_manager(actor) {
        return Err(OFFICIAL_FOR_MANAGERS.to_owned());
    }
    Ok((pick(params, fields), caller_of(actor)))
}

/// Only these fields of a portal request (the recorder checks their values).
fn pick(params: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|field| {
            params
                .get(*field)
                .map(|value| ((*field).to_owned(), value.clone()))
        })
        .collect()
}

fn id_of_camera(params: &Map<String, Value>) -> Result<String, String> {
    params
        .get("camera_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_owned)
        .ok_or_else(|| "Missing 'camera_id'".to_owned())
}

/// Every address a portal camera request sets (`url`, `sub_url`, stream and
/// ONVIF addresses: any `url` or `*_url` field) must be a network address. A
/// path made the recorder open that file or capture device and report whether
/// it exists, and a thumbnail decoded it for the portal (vulnerability
/// checklist R3). An empty value (no sub stream) is allowed.
fn check_network_addresses(value: &Value) -> Result<(), String> {
    const SCHEMES: [&str; 5] = ["rtsp", "rtsps", "rtmp", "http", "https"];
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "url" || key.ends_with("_url") {
                    let Some(url) = value.as_str() else {
                        continue;
                    };
                    if url.is_empty() {
                        continue;
                    }
                    let network = url.split_once("://").is_some_and(|(scheme, rest)| {
                        let host = rest
                            .split(['/', '?', '#'])
                            .next()
                            .unwrap_or_default()
                            .rsplit('@')
                            .next()
                            .unwrap_or_default();
                        SCHEMES.contains(&scheme.to_ascii_lowercase().as_str())
                            && !host.is_empty()
                            && !url.chars().any(|c| c.is_control() || c.is_whitespace())
                    });
                    if !network {
                        return Err(
                            "Use a network address for a camera added from the web portal (rtsp://, rtmp:// or http://)".into(),
                        );
                    }
                } else {
                    check_network_addresses(value)?;
                }
            }
            Ok(())
        }
        Value::Array(items) => items.iter().try_for_each(check_network_addresses),
        _ => Ok(()),
    }
}

/// A camera's privacy masks as sent or stored; `Null` for none (an empty
/// list is none).
fn privacy_masks(camera: &Map<String, Value>) -> Value {
    camera
        .get("privacy_masks")
        .filter(|masks| masks.as_array().is_none_or(|list| !list.is_empty()))
        .cloned()
        .unwrap_or(Value::Null)
}
/// A camera's own export watermark choice (`watermark`): Null when it
/// follows the recorder (absent or `inherit`). Set on the recorder's desktop
/// by an administrator, or from the portal by its owners and admins.
fn watermark_choice(camera: &Map<String, Value>) -> Value {
    camera
        .get("watermark")
        .filter(|choice| choice.as_str() != Some("inherit"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Why a portal request changing a camera's watermark choice was refused:
/// the device that sent it is not an owner's or admin's on the recorder's
/// own device list.
const WATERMARK_MANAGERS_ONLY: &str = "Only an owner or admin of this recorder in NeuroWatch Cloud can change a camera's export watermark from the web portal";

/// A camera's `rtsps://` certificate trust (`tls`: its pin, and skipping the
/// check) is set on the recorder's own desktop only: a portal request turning
/// the check off would let anyone on the camera's network path read the video.
const CERTIFICATE_TRUST: &str = "A camera's certificate settings";

/// The `events` settings the portal may change: event history, the camera
/// event port, and the event picture choices (the box drawn, cropped to the
/// object). `config.get` passes the core's `events` through as it is.
const PORTAL_EVENT_SETTINGS: [&str; 4] =
    ["retention_days", "push_port", "draw_box", "crop_to_object"];

fn not_remote(what: &str) -> String {
    format!("{what} cannot be changed from the web portal")
}

fn id_of(params: &Map<String, Value>) -> Result<String, String> {
    params
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "Missing 'id'".to_owned())
}

fn check_camera_id(id: &Value) -> Result<(), String> {
    let valid = id.as_str().is_some_and(|id| {
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    });
    if valid {
        Ok(())
    } else {
        Err("camera id must be 1 to 64 letters, digits, '-' or '_'".to_owned())
    }
}

/// A time zone setting from the portal: an IANA name ("Asia/Tokyo"), or
/// `""`/`null` for the system time zone, checked by the recorder's own rules
/// (`local_time::validate`) so the portal gets the recorder's own message.
/// The core checks it again before anything changes.
fn check_timezone(value: &Value) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::String(name) => crate::local_time::validate(name)
            .map(drop)
            .map_err(|error| error.to_string()),
        _ => Err(
            "the time zone must be a name such as Asia/Tokyo, or empty for the system time zone"
                .to_owned(),
        ),
    }
}

fn check_recording_settings(value: &Value) -> Result<(), String> {
    let settings = value
        .as_object()
        .ok_or_else(|| "recording settings must be an object".to_owned())?;
    for (key, value) in settings {
        let fits = |min: u64, max: u64| value.as_u64().is_some_and(|v| (min..=max).contains(&v));
        match key.as_str() {
            "segment_minutes" if !fits(1, 60) => {
                return Err("segment length must be 1 to 60 minutes".to_owned())
            }
            "pre_buffer_sec" if !fits(0, 60) => {
                return Err("pre-record buffer must be 0 to 60 seconds".to_owned())
            }
            "local_all_cameras" if !value.is_boolean() => {
                return Err("record all cameras must be true or false".to_owned())
            }
            "disk_threshold_percent"
                if !fits(0, u64::from(crate::config::MAX_DISK_THRESHOLD_PERCENT)) =>
            {
                return Err("disk threshold must be 0 (off) to 99 percent".to_owned())
            }
            "segment_minutes"
            | "pre_buffer_sec"
            | "local_all_cameras"
            | "disk_threshold_percent" => {}
            "storage_path" => {
                return Err(not_remote(
                    "the recording location as a path (choose a drive)",
                ))
            }
            other => return Err(not_remote(other)),
        }
    }
    Ok(())
}

fn local_storage_path(camera: &Map<String, Value>) -> Option<&Value> {
    camera
        .get("recording")
        .and_then(|recording| recording.get("local"))
        .and_then(|local| local.get("storage_path"))
        .filter(|path| !path.is_null())
}

/// Never send a stored camera password to the portal.
fn redact(mut camera: Value) -> Value {
    crate::camera_credentials::redact_camera(&mut camera);
    // A USB camera is named as one (`usb`), never by its device path, which
    // on Windows carries the device's serial number.
    if is_usb(&camera) {
        camera.set("usb", Value::Bool(true));
        hide_device_paths(&mut camera);
    }
    camera
}

/// Whether `camera`'s main stream is a USB camera of this computer.
fn is_usb(camera: &Value) -> bool {
    camera
        .at("url")
        .as_str()
        .is_some_and(|url| crate::pipeline::capture::capture_device(url).is_some())
}

/// The camera to add for a listed USB camera: `params` gives its name and
/// whether it records (it does unless told otherwise), nothing else.
fn usb_camera(device: &Value, params: &Map<String, Value>) -> Value {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| device.at("name").as_str())
        .unwrap_or("USB camera");
    let record = params
        .get("record")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "name": name.chars().take(64).collect::<String>(),
        "url": device.at("url"),
        "sub_url": null,
        "username": null,
        "password_b64": null,
        "transport": "tcp",
        "notes": "",
        "wall_position": null,
        "recording": { "local": { "enabled": record } },
    })
}

/// Nothing chosen: null, an empty text or an empty list.
fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

/// Empty every address in `value` (a `url` or `*_url` field) that names a
/// USB camera of this computer.
fn hide_device_paths(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(hide_device_paths),
        Value::Object(fields) => {
            for (key, value) in fields {
                match value {
                    Value::String(url)
                        if (key == "url" || key.ends_with("_url"))
                            && crate::pipeline::capture::capture_device(url).is_some() =>
                    {
                        url.clear();
                    }
                    other => hide_device_paths(other),
                }
            }
        }
        _ => {}
    }
}

fn redact_all(cameras: Value) -> Value {
    match cameras {
        Value::Array(items) => Value::Array(items.into_iter().map(redact).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::link::device_trust::DeviceKind;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;
    use crate::stats::test_support::{StaticCameras, StaticGpu, StaticIpc, StaticSystem};
    use crate::stats::PerformanceAggregator;
    use crate::viewer::capabilities::ViewerCapabilities;
    use crate::viewer::ViewerManager;
    use nw_core::stats::{GpuStatus, IpcMetrics, ProcessMetrics};

    fn remote(name: &str) -> (RemoteConfig, Arc<RwLock<AppState>>, std::path::PathBuf) {
        remote_with(name, |rpc, _| rpc)
    }

    /// [`remote`], its JSON-RPC handler changed by `adjust`.
    fn remote_with(
        name: &str,
        adjust: impl FnOnce(RpcHandler, &Arc<RwLock<AppState>>) -> RpcHandler,
    ) -> (RemoteConfig, Arc<RwLock<AppState>>, std::path::PathBuf) {
        let _ = gstreamer::init();
        let path =
            std::env::temp_dir().join(format!("nw-remote-{name}-{}.json", uuid::Uuid::new_v4()));
        // A private in-memory recording index, never the user's real one.
        let state = Arc::new(RwLock::new(AppState::with_database(
            AppConfig::default(),
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let viewer = Arc::new(ViewerManager::new(
            HwAccelKind::Software,
            ViewerCapabilities::unavailable("no_overlay_sink"),
        ));
        let stats = Arc::new(PerformanceAggregator::new(
            Arc::new(StaticSystem(ProcessMetrics {
                cpu_percent: 0.0,
                rss_bytes: 0,
                memory_percent: 0.0,
                system_cpu_percent: None,
                system_memory_percent: None,
                network: None,
                siblings: vec![],
            })),
            Arc::new(StaticGpu(GpuStatus::unavailable("test"))),
            Arc::new(StaticIpc(IpcMetrics::default())),
            Arc::new(StaticCameras(std::sync::Mutex::new(vec![]))),
        ));
        let rpc = adjust(RpcHandler::new(Arc::clone(&state), viewer, stats), &state);
        (RemoteConfig::new(rpc, Arc::clone(&state)), state, path)
    }

    async fn done(state: &Arc<RwLock<AppState>>, path: &std::path::Path) {
        state.write().await.stop_all();
        let _ = std::fs::remove_file(path);
    }

    const PORTAL_USER_ID: &str = "user-1";
    const PORTAL_DEVICE_ID: &str = "4XKQ1T9V2M8R6Y0B3C5D7F9G1H";
    const PORTAL_TENANT: &str = "6ba7b811-9dad-11d1-80b4-00c04fd430c8";

    /// A device of the portal user on the recorder's own device list.
    fn device(kind: DeviceKind, role: Option<DeviceRole>) -> PortalActor {
        PortalActor {
            device_id: PORTAL_DEVICE_ID.into(),
            user_id: PORTAL_USER_ID.into(),
            tenant: PORTAL_TENANT.into(),
            role,
            kind,
            mcp: None,
        }
    }

    /// The portal user's browser, with `role`.
    fn actor(role: DeviceRole) -> PortalActor {
        device(DeviceKind::Browser, Some(role))
    }

    /// The portal user's browser, as an owner.
    fn owner() -> PortalActor {
        actor(DeviceRole::Owner)
    }

    /// The organisation's recovery key: on the list, with no role.
    fn recovery_key() -> PortalActor {
        device(DeviceKind::Recovery, None)
    }

    /// `params` with a forged `_portal_viewer` naming an owner, as the relay
    /// used to vouch: who asked never comes from params any more.
    fn forged_owner(mut params: Value) -> Value {
        params.set(
            "_portal_viewer",
            json!({"id": PORTAL_USER_ID, "tenant_id": PORTAL_TENANT, "role": "owner"}),
        );
        params
    }

    impl RemoteConfig {
        /// [`RemoteConfig::execute`] for the portal owner's browser.
        async fn as_owner(&self, method: &str, params: &Value) -> Outcome {
            self.execute(method, params, &owner()).await
        }
    }

    #[tokio::test]
    async fn media_permissions_are_kept_for_the_devices_that_may_give_them() {
        let (remote, state, path) = remote("media-permissions");
        let watch = json!({"action": "live", "camera_id": "cam-1", "session_id": "s1"});
        let wanted = Permit::from_request("media.watch", watch.as_object().unwrap()).unwrap();
        assert!(
            remote.as_owner("media.watch", &watch).await.is_err(),
            "nowhere to keep it"
        );
        let permits = Arc::new(Permits::default());
        let remote = remote.with_permits(Arc::clone(&permits));
        assert!(!permits.allows(&wanted));

        let viewer = actor(DeviceRole::Viewer);
        for (method, params) in [
            (
                "media.talk",
                json!({"camera_id": "cam-1", "viewer_id": "v1"}),
            ),
            (
                "media.export",
                json!({"export_id": "e1", "camera_id": "cam-1", "start_ms": 1, "end_ms": 2}),
            ),
        ] {
            let permit = Permit::from_request(method, params.as_object().unwrap()).unwrap();
            assert!(
                remote
                    .execute_from_portal(method, &params, &viewer)
                    .await
                    .is_err(),
                "{method}"
            );
            assert!(!permits.allows(&permit), "{method}");
            remote
                .execute_from_portal(method, &params, &owner())
                .await
                .unwrap();
            assert!(permits.allows(&permit), "{method}");
        }
        let assistant = device(DeviceKind::Mcp, Some(DeviceRole::Owner));
        assert!(remote
            .execute_from_portal("media.watch", &watch, &assistant)
            .await
            .is_err());
        assert!(!permits.allows(&wanted));
        remote
            .execute_from_portal("media.watch", &watch, &viewer)
            .await
            .unwrap();
        assert!(permits.allows(&wanted));
        done(&state, &path).await;
    }

    /// Tile pictures for anyone paired, the whole diagnostics for managers
    /// only, and nothing of a camera the plan does not cover.
    #[tokio::test]
    async fn pictures_and_diagnostics_are_answered_only_to_a_paired_browser_that_may() {
        let (remote, state, path) = remote("pictures");
        let ask = |ids: &[&str]| json!({ "camera_ids": ids });
        let viewer = actor(DeviceRole::Viewer);
        assert!(remote
            .execute_from_portal("camera.pictures", &ask(&["cam-1"]), &viewer)
            .await
            .is_err());
        let served = crate::cloud::link::ServedCameras::default();
        *served.write().unwrap() = Some(std::iter::once("cam-1".to_owned()).collect());
        state.write().await.config.cameras = ["cam-1", "cam-2"]
            .map(|id| {
                serde_json::from_value(
                    json!({"id": id, "name": id, "url": "rtsp://camera.invalid/1",
                    "transport": "tcp", "notes": ""}),
                )
                .unwrap()
            })
            .to_vec();
        let remote = remote
            .with_served_cameras(served)
            .with_pictures(Arc::new(CameraPictures::new(Arc::new(|id| {
                Box::pin(async move { Some(format!("picture of {id}")) })
            }))))
            .with_diagnostics(Arc::new(|| Box::pin(async { json!({"drives": []}) })));
        let answer = remote
            .execute_from_portal("camera.pictures", &ask(&["cam-1", "cam-2"]), &viewer)
            .await
            .unwrap();
        assert_eq!(answer["images"]["cam-1"]["jpeg_b64"], "picture of cam-1");
        assert_eq!(answer["missing"], json!(["cam-2"]), "past the plan");
        let many: Vec<String> = (0..17).map(|n| format!("c{n}")).collect();
        for bad in [
            ask(&[]),
            json!({ "camera_ids": many }),
            json!({"camera_ids": [1]}),
            json!({}),
        ] {
            assert!(remote
                .execute_from_portal("camera.pictures", &bad, &viewer)
                .await
                .is_err());
        }
        assert!(remote
            .execute_from_portal("stats.diagnostics", &json!({}), &viewer)
            .await
            .is_err());
        assert!(remote
            .execute_from_portal("stats.diagnostics", &json!({}), &actor(DeviceRole::Admin))
            .await
            .unwrap()["drives"]
            .is_array());
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    /// Only an owner says which backup key and hosted plugins this recorder
    /// accepts; an admin sees it, a viewer nothing.
    #[tokio::test]
    async fn only_owners_approve_the_backup_key_and_hosted_plugins() {
        let (remote, state, path) = remote("approvals");
        let dir = std::env::temp_dir().join(format!("nw-approve-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let trust = || {
            Some(crate::cloud::approvals::Trust {
                node_id: "node".into(),
                list: Some("list".into()),
            })
        };
        let approvals = Arc::new(Approvals::new(dir.clone(), Box::new(trust), None));
        let key = "0900000000000000000000000000000000000000000000000000000000000000";
        let approve = json!({"public_key": key});
        assert!(remote
            .execute_from_portal("approvals.set_backup_key", &approve, &owner())
            .await
            .is_err());
        let remote = remote.with_approvals(approvals.clone());
        for method in ["approvals.set_backup_key", "approvals.set_plugin"] {
            for role in [DeviceRole::Viewer, DeviceRole::Admin] {
                assert!(remote
                    .execute_from_portal(method, &approve, &actor(role))
                    .await
                    .is_err());
            }
        }
        assert!(remote
            .execute_from_portal("approvals.get", &json!({}), &actor(DeviceRole::Viewer))
            .await
            .is_err());
        assert_eq!(approvals.backup_key(), None);

        let answer = remote
            .execute_from_portal("approvals.set_backup_key", &approve, &owner())
            .await
            .unwrap();
        assert_eq!(answer["backup_key"]["approved"], key);
        assert!(approvals.backup_key().is_some());
        let seen = remote
            .execute_from_portal("approvals.get", &json!({}), &actor(DeviceRole::Admin))
            .await
            .unwrap();
        assert_eq!(seen, answer);
        std::fs::remove_dir_all(&dir).unwrap();
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn settings_are_read_and_cameras_listed_for_an_approved_device() {
        let (remote, state, path) = remote("approved-device");
        let settings = remote
            .execute_from_portal("config.get", &json!({}), &actor(DeviceRole::Admin))
            .await;
        let listed = remote
            .execute_from_portal("camera.list", &json!({}), &owner())
            .await;
        done(&state, &path).await;

        let settings = settings.unwrap();
        assert_eq!(
            settings["headless"], false,
            "a desktop recorder is configurable too"
        );
        assert!(settings["recording"].is_object());
        assert!(listed.is_ok());
    }

    /// Restreaming is set up by an owner or admin, audited as that portal
    /// user, with no password in any answer; nobody else sees it, even past
    /// the role map.
    #[tokio::test]
    async fn managers_set_up_restreaming_and_nobody_else_sees_it() {
        let (remote, state, path) = remote("restream");
        for method in restream_config::METHODS {
            for by in [
                actor(DeviceRole::Viewer),
                recovery_key(),
                device(DeviceKind::Mcp, Some(DeviceRole::Owner)),
            ] {
                let asked = remote.execute(method, &json!({"id": "a"}), &by).await;
                assert_eq!(
                    asked.err().as_deref(),
                    Some(RESTREAM_FOR_MANAGERS),
                    "{method}"
                );
                let asked = remote
                    .execute_from_portal(method, &json!({"id": "a"}), &by)
                    .await;
                assert_eq!(asked.err().as_deref(), Some(ROLE_NOT_ALLOWED), "{method}");
            }
        }
        let by = actor(DeviceRole::Admin);
        let on = json!({"config": {"enabled": true}});
        let open = remote
            .execute_from_portal("restream.update", &on, &by)
            .await;
        let login = json!({"config": {"access":
            {"require_login": true, "username": "tv", "password": "s3cret-pw"}}});
        let closed = remote
            .execute_from_portal("restream.update", &login, &by)
            .await;
        let added = remote
            .execute_from_portal(
                "restream.add_stream",
                &json!({"stream": {"name": "Shop", "kind": "smart", "wall": {"shown": true}}}),
                &by,
            )
            .await;
        let restream = state.read().await.config.restream.clone();
        let logged = format!("{:?}", audit_entries(&state).await);
        done(&state, &path).await;

        assert!(open.unwrap_err().contains("user name and password"));
        assert!(!restream.enabled && restream.access.require_login);
        let added = added.unwrap();
        assert_eq!(added["streams"][0]["name"], "Shop");
        assert_eq!(added["streams"][0]["wall"]["shown"], false);
        let answers = format!("{} {added}", closed.unwrap());
        for secret in ["s3cret-pw", restream.access.password_ha1.as_str()] {
            assert!(!answers.contains(secret) && !logged.contains(secret));
        }
        assert!(logged.contains(&format!("portal:{PORTAL_USER_ID}")));
    }

    /// Viewers read the per-camera checks; the rest, and every change, is an
    /// owner's or admin's, audited as that portal user. Settings stay out of
    /// reach, and so does the camera security check.
    #[tokio::test]
    async fn the_recorders_checks_follow_roles_and_change_only_snoozes() {
        let (remote, state, path) = remote("checks");
        with_cameras(&state, &["cam-1"]).await;
        let camera = json!({"camera_id": "cam-1", "start_ms": 0, "end_ms": 60_000,
            "event_id": 1, "duration_sec": 3600});
        let viewer = actor(DeviceRole::Viewer);
        for method in recorder_checks::VIEWER_METHODS {
            let read = remote.execute_from_portal(method, &camera, &viewer).await;
            assert!(read.is_ok(), "{method}: {read:?}");
        }
        for method in recorder_checks::MANAGER_METHODS {
            for by in [&viewer, &recovery_key()] {
                assert_eq!(
                    remote.execute_from_portal(method, &camera, by).await.err(),
                    Some(ROLE_NOT_ALLOWED.to_owned()),
                    "{method}"
                );
                // Even past the role map.
                assert!(
                    remote.execute(method, &camera, by).await.is_err(),
                    "{method}"
                );
            }
        }
        for method in [
            "recording.proof.config.set",
            "recording.proof.send_digest",
            "picture_health.configure",
            "picture_health.set_reference",
            "camera.security",
        ] {
            assert_eq!(
                remote
                    .execute_from_portal(method, &camera, &owner())
                    .await
                    .err(),
                Some(NOT_FROM_PORTAL.to_owned()),
                "{method}"
            );
        }
        let health = remote.as_owner("stats.stream_health", &json!({})).await;
        let forecast = remote
            .as_owner("storage.retention_forecast", &json!({}))
            .await;
        let report = remote
            .as_owner("recording.proof.last_report", &json!({}))
            .await;
        let snoozed = remote.as_owner("alerts.snooze", &camera).await;
        let logged = format!("{:?}", audit_entries(&state).await);
        let woken = remote.as_owner("alerts.unsnooze", &camera).await;
        done(&state, &path).await;
        assert_eq!(health.unwrap()["cameras"][0]["camera_id"], "cam-1");
        assert_eq!(forecast.unwrap()["available"], false);
        assert_eq!(report.unwrap()["report"], Value::Null);
        assert!(snoozed.unwrap()["snoozes"]["cam-1"]["until_ms"].is_i64());
        assert!(
            logged.contains(&format!("portal:{PORTAL_USER_ID}")),
            "{logged}"
        );
        assert_eq!(woken.unwrap()["snoozes"], json!({}));
    }

    /// The handler checks the role map itself, first: a role the map does
    /// not allow is refused here even if the link layer's check was
    /// skipped, and nothing runs.
    #[tokio::test]
    async fn the_portal_handler_itself_refuses_a_role_the_map_does_not_allow() {
        let (remote, state, path) = remote("role-map");
        let logged_before = audit_entries(&state).await.len();
        let segment_minutes = state.read().await.config.recording.segment_minutes;
        let mut refused = Vec::new();
        for (method, params, by) in [
            ("config.get", json!({}), actor(DeviceRole::Viewer)),
            (
                "config.set",
                json!({"recording": {"segment_minutes": segment_minutes + 1}}),
                actor(DeviceRole::Viewer),
            ),
            (
                "camera.add",
                json!({"name": "Gate", "url": "rtsp://cam.invalid/1"}),
                actor(DeviceRole::Viewer),
            ),
            (
                "camera.add",
                forged_owner(json!({"name": "Gate", "url": "rtsp://cam.invalid/1"})),
                actor(DeviceRole::Viewer),
            ),
            ("events.list", json!({}), recovery_key()),
            ("camera.list", json!({}), recovery_key()),
            (
                "events.list",
                json!({}),
                device(DeviceKind::Mcp, Some(DeviceRole::Owner)),
            ),
        ] {
            refused.push((
                method,
                remote.execute_from_portal(method, &params, &by).await,
            ));
        }
        // A method the map does not name is refused for anyone.
        let unmapped = remote
            .execute_from_portal("storage.use_folder", &json!({"path": "/srv"}), &owner())
            .await;
        // The same requests by a role the map allows do run.
        let allowed = remote
            .execute_from_portal("events.list", &json!({}), &actor(DeviceRole::Viewer))
            .await;
        let config = state.read().await.config.clone();
        let logged_after = audit_entries(&state).await.len();
        done(&state, &path).await;

        for (method, outcome) in refused {
            assert_eq!(
                outcome.as_ref().err().map(String::as_str),
                Some(ROLE_NOT_ALLOWED),
                "{method}: {outcome:?}"
            );
        }
        assert_eq!(unmapped.err().as_deref(), Some(NOT_FROM_PORTAL));
        assert!(allowed.is_ok(), "{allowed:?}");
        assert!(config.cameras.is_empty(), "no camera added");
        assert_eq!(config.recording.segment_minutes, segment_minutes);
        assert_eq!(logged_after, logged_before, "nothing logged as changed");
    }

    #[tokio::test]
    async fn two_step_methods_are_not_allowed_from_the_portal() {
        let (remote, state, path) = remote("two-step");
        let mut answers = Vec::new();
        for method in [
            "auth.login",
            "auth.login_code",
            "auth.two_step_begin",
            "auth.two_step_confirm",
            "auth.two_step_recovery_codes",
            "auth.two_step_disable",
            "accounts.get",
            "accounts.reset_two_step",
        ] {
            let params = json!({"username": "ann"});
            let outcome = remote.execute_from_portal(method, &params, &owner()).await;
            answers.push((method, outcome));
        }
        done(&state, &path).await;
        for (method, outcome) in answers {
            let error = outcome.err().unwrap_or_default();
            assert!(
                error.contains("not allowed from the web portal"),
                "{method}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn directory_sign_in_methods_are_not_allowed_from_the_portal() {
        let (remote, state, path) = remote("directory");
        let mut answers = Vec::new();
        for (method, params) in [
            ("auth.status", json!({})),
            (
                "auth.login",
                json!({"username": "ann", "password": "pw", "auth_source": "directory"}),
            ),
            ("accounts.get", json!({})),
            (
                "accounts.set_directory",
                json!({"directory": {"enabled": true, "url": "ldaps://dc.example.com"}}),
            ),
            ("accounts.test_directory", json!({"username": "ann"})),
            ("accounts.remove_user", json!({"username": "directory:ann"})),
        ] {
            let outcome = remote.execute_from_portal(method, &params, &owner()).await;
            answers.push((method, outcome));
        }
        let unchanged = state.read().await.config.accounts.directory.is_default();
        done(&state, &path).await;
        assert!(unchanged, "the directory settings were not touched");
        for (method, outcome) in answers {
            let error = outcome.err().unwrap_or_default();
            assert!(
                error.contains("not allowed from the web portal"),
                "{method}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn single_sign_on_methods_are_not_allowed_from_the_portal() {
        let (remote, state, path) = remote("oidc");
        let mut answers = Vec::new();
        for (method, params) in [
            ("auth.oidc_begin", json!({})),
            ("auth.oidc_poll", json!({"flow_id": "x"})),
            ("auth.oidc_cancel", json!({"flow_id": "x"})),
            ("accounts.oidc.get", json!({})),
            (
                "accounts.oidc.set",
                json!({"oidc": {"enabled": true, "issuer": "https://idp.example.com",
                    "client_secret": "portal-secret"}}),
            ),
            (
                "accounts.oidc.test",
                json!({"oidc": {"issuer": "https://idp.example.com"}}),
            ),
            ("accounts.remove_user", json!({"username": "oidc:ann"})),
        ] {
            let outcome = remote.execute_from_portal(method, &params, &owner()).await;
            answers.push((method, outcome));
        }
        let unchanged = state.read().await.config.accounts.oidc.is_default();
        done(&state, &path).await;
        assert!(unchanged, "the single sign-on settings were not touched");
        for (method, outcome) in answers {
            let error = outcome.err().unwrap_or_default();
            assert!(
                error.contains("not allowed from the web portal"),
                "{method}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn saml_methods_are_not_allowed_from_the_portal() {
        let (remote, state, path) = remote("saml");
        let mut answers = Vec::new();
        for (method, params) in [
            ("auth.saml_begin", json!({})),
            ("auth.saml_poll", json!({"flow_id": "x"})),
            ("auth.saml_cancel", json!({"flow_id": "x"})),
            ("accounts.saml.get", json!({})),
            (
                "accounts.saml.set",
                json!({"saml": {"enabled": true, "idp_entity_id": "https://idp.example.com",
                    "sso_url": "https://idp.example.com/sso"}}),
            ),
            (
                "accounts.saml.test",
                json!({"saml": {"metadata_url": "https://idp.example.com/metadata"}}),
            ),
            (
                "accounts.saml.import_metadata",
                json!({"url": "https://idp.example.com/metadata"}),
            ),
            ("accounts.saml.sp_metadata", json!({})),
            ("accounts.remove_user", json!({"username": "saml:ann"})),
            (
                "config.set",
                json!({"accounts": {"saml": {"enabled": true}}}),
            ),
        ] {
            let outcome = remote.execute_from_portal(method, &params, &owner()).await;
            answers.push((method, outcome));
        }
        let unchanged = state.read().await.config.accounts.saml.is_default();
        done(&state, &path).await;
        assert!(unchanged, "the SAML settings were not touched");
        for (method, outcome) in answers {
            let error = outcome.err().unwrap_or_default();
            let refused = if method == "config.set" {
                "accounts cannot be changed from the web portal"
            } else {
                "not allowed from the web portal"
            };
            assert!(error.contains(refused), "{method}: {error:?}");
        }
    }

    #[tokio::test]
    async fn pictures_come_several_at_a_time_and_plugin_status_only_for_managers() {
        use crate::events::NewEvent;
        use nw_core::event::{EventKind, EventSource};
        let (remote, state, path) = remote("portal-batch");
        let hub = Arc::clone(&state.read().await.events);
        let ids: Vec<i64> = (0..3)
            .map(|n| {
                hub.start_at(
                    NewEvent::new(Some("a".into()), EventKind::Motion, EventSource::Onvif),
                    1000 + n,
                )
                .id
            })
            .collect();
        let answer = remote
            .as_owner("events.thumbnails", &json!({ "ids": ids }))
            .await
            .unwrap();
        for id in &ids {
            assert_eq!(answer["images"][id.to_string()]["available"], false);
        }
        assert_eq!(answer["more"], json!([]));
        assert!(remote
            .as_owner("events.thumbnails", &json!({ "ids": [] }))
            .await
            .is_err());
        let too_many: Vec<i64> = (1..=17).collect();
        assert!(remote
            .as_owner("events.thumbnails", &json!({ "ids": too_many }))
            .await
            .is_err());
        // Plugin status with the activity marks: only when the recorder's own
        // device list says a manager asks, whatever the params say.
        let asked = json!({"plugins": true});
        let forged = json!({"plugins": true, "_portal_viewer": {"role": "owner"}});
        let mut with = Vec::new();
        for role in [DeviceRole::Admin, DeviceRole::Owner] {
            with.push(
                remote
                    .execute("events.activity", &asked, &actor(role))
                    .await
                    .unwrap(),
            );
        }
        with.push(
            remote
                .execute(
                    "events.activity",
                    &asked,
                    &device(DeviceKind::Phone, Some(DeviceRole::Admin)),
                )
                .await
                .unwrap(),
        );
        let by_viewer = remote
            .execute("events.activity", &forged, &actor(DeviceRole::Viewer))
            .await
            .unwrap();
        let by_recovery = remote
            .execute("events.activity", &asked, &recovery_key())
            .await
            .unwrap();
        let by_mcp = remote
            .execute(
                "events.activity",
                &asked,
                &device(DeviceKind::Mcp, Some(DeviceRole::Admin)),
            )
            .await
            .unwrap();
        let unasked = remote
            .execute("events.activity", &json!({}), &owner())
            .await
            .unwrap();
        for answer in &with {
            assert!(answer["plugins"].is_object(), "{answer}");
        }
        assert!(
            by_viewer.get("plugins").is_none(),
            "a role in params is not a role"
        );
        assert!(
            by_recovery.get("plugins").is_none(),
            "no role, no plugin status"
        );
        assert!(by_mcp.get("plugins").is_none(), "only a browser or phone");
        assert!(unasked.get("plugins").is_none());
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn activity_says_what_is_going_on_by_name_each_once() {
        // Detect's events are objects named by the plugin ("Car"): the
        // portal's tile names them instead of saying "Motion" for all.
        use crate::events::NewEvent;
        use nw_core::event::{EventKind, EventSource};
        let (remote, state, path) = remote("portal-going-on");
        let hub = Arc::clone(&state.read().await.events);
        let object = |name: &str, at: i64| {
            let mut event = NewEvent::new(Some("a".into()), EventKind::Object, EventSource::Plugin);
            event.detail = Some(name.into());
            hub.start_at(event, at)
        };
        object("Car", 1000);
        hub.start_at(
            NewEvent::new(Some("a".into()), EventKind::Motion, EventSource::Plugin),
            2000,
        );
        object("Car", 3000);
        let person = object("Person", 4000);
        hub.end(person.id);
        let activity = remote
            .as_owner("events.activity", &json!({}))
            .await
            .unwrap();
        assert_eq!(
            activity["cameras"]["a"]["going_on"],
            json!([
                {"kind": "object", "detail": "Car"},
                {"kind": "motion"},
            ]),
            "{activity}"
        );
        assert_eq!(activity["cameras"]["a"]["active"], true);
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn cameras_past_the_portals_plan_are_not_relayed() {
        use crate::events::NewEvent;
        use nw_core::camera::{CameraConfig, WallPosition};
        use nw_core::event::{EventKind, EventSource};
        let (remote, state, path) = remote("portal-plan");
        let served = crate::cloud::link::ServedCameras::default();
        let remote = remote.with_served_cameras(Arc::clone(&served));
        {
            let mut state = state.write().await;
            for (id, col) in [("late", 1), ("first", 0)] {
                let mut camera = CameraConfig::new(id, format!("rtsp://cam.invalid/{id}"));
                camera.id = id.into();
                camera.wall_position = Some(WallPosition {
                    page: 0,
                    row: 0,
                    col,
                    row_span: 1,
                    col_span: 1,
                });
                state.config.cameras.push(camera);
            }
        }
        let hub = Arc::clone(&state.read().await.events);
        let shown = hub.start_at(
            NewEvent::new(Some("first".into()), EventKind::Motion, EventSource::Onvif),
            1000,
        );
        let hidden = hub.start_at(
            NewEvent::new(Some("late".into()), EventKind::Motion, EventSource::Onvif),
            2000,
        );
        let ids = |answer: &Value| -> Vec<i64> {
            answer["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["id"].as_i64().unwrap())
                .collect()
        };
        // No limit known (an older portal): everything, as before.
        let all = remote.as_owner("events.list", &json!({})).await.unwrap();
        assert_eq!(ids(&all).len(), 2);
        // The portal serves one camera, "first", under the id it was reported as.
        let first = crate::cloud::link::reported_camera_ids(&state.read().await.config.cameras)
            ["first"]
            .clone();
        *served.write().unwrap() = Some([first].into_iter().collect());
        let listed = remote.as_owner("events.list", &json!({})).await.unwrap();
        assert_eq!(ids(&listed), [shown.id]);
        // Nor is the clip padding of a camera past the plan, even one asked for.
        let named = remote
            .as_owner("events.list", &json!({"camera_ids": ["late", "first"]}))
            .await
            .unwrap();
        assert!(named["clip_padding"].get("late").is_none(), "{named}");
        assert!(named["clip_padding"].get("first").is_some(), "{named}");
        let activity = remote
            .as_owner("events.activity", &json!({}))
            .await
            .unwrap();
        assert!(activity["cameras"].get("late").is_none());
        assert!(activity["cameras"].get("first").is_some());
        assert!(remote
            .as_owner("events.get", &json!({"id": hidden.id}))
            .await
            .is_err());
        assert!(remote
            .as_owner("events.thumbnail", &json!({"id": hidden.id}))
            .await
            .is_err_and(|e| e.contains("past the recorder's plan")));
        assert!(remote
            .as_owner("camera.snapshot", &json!({"id": "late"}))
            .await
            .is_err_and(|e| e.contains("past the recorder's plan")));
        assert!(remote
            .as_owner("events.get", &json!({"id": shown.id}))
            .await
            .is_ok());
        // The choices a rule can name: the cameras past the plan are not listed.
        let sources = remote.as_owner("events.sources", &json!({})).await.unwrap();
        assert!(sources["cameras"].get("late").is_none());
        assert!(sources["cameras"].get("first").is_some());
        done(&state, &path).await;
    }

    /// Each camera an event list shows, or its request names, comes with its
    /// event clip padding; a camera with defaults says so; one the recorder
    /// does not have is left out.
    #[tokio::test]
    async fn event_lists_carry_each_cameras_clip_padding() {
        use crate::events::NewEvent;
        use nw_core::camera::CameraConfig;
        use nw_core::event::{EventKind, EventSource};
        let (remote, state, path) = remote("portal-padding");
        {
            let mut state = state.write().await;
            for (id, padding) in [
                ("gate", Some((3, 40))),
                ("yard", None),
                ("quiet", Some((0, 0))),
            ] {
                let mut camera = CameraConfig::new(id, format!("rtsp://cam.invalid/{id}"));
                camera.id = id.into();
                if let Some((before, after)) = padding {
                    camera.recording.event_pre_sec = before;
                    camera.recording.event_post_sec = after;
                }
                state.config.cameras.push(camera);
            }
        }
        let hub = Arc::clone(&state.read().await.events);
        for camera in ["gate", "yard", "gone"] {
            hub.instant(
                NewEvent::new(Some(camera.into()), EventKind::Motion, EventSource::Onvif),
                5,
            );
        }
        let listed = remote
            .execute_from_portal("events.list", &json!({}), &actor(DeviceRole::Viewer))
            .await
            .unwrap();
        assert_eq!(listed["events"].as_array().unwrap().len(), 3);
        assert_eq!(
            listed["clip_padding"],
            json!({
                "gate": {"before_s": 3, "after_s": 40},
                "yard": {"before_s": 10, "after_s": 15},
            })
        );
        // A camera asked for by name, with no events in the answer.
        let named = remote
            .execute_from_portal(
                "events.list",
                &json!({"camera_ids": ["quiet"], "limit": 1}),
                &actor(DeviceRole::Viewer),
            )
            .await
            .unwrap();
        assert_eq!(named["events"], json!([]));
        assert_eq!(
            named["clip_padding"],
            json!({"quiet": {"before_s": 0, "after_s": 0}})
        );
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn event_choices_are_relayed_and_a_plugins_events_keep_their_plugin() {
        use crate::events::NewEvent;
        use nw_core::event::{EventKind, EventSource};
        let (remote, state, path) = remote("portal-sources");
        let sources = remote
            .execute_from_portal("events.sources", &json!({}), &actor(DeviceRole::Viewer))
            .await
            .unwrap();
        assert_eq!(sources["groups"][0]["id"], "camera");
        assert!(sources["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k["kind"] == "camera_offline"));
        // events.list takes `choices`, and an event a plugin raised keeps `plugin`.
        let hub = Arc::clone(&state.read().await.events);
        hub.instant(
            NewEvent::new(Some("a".into()), EventKind::Object, EventSource::Plugin)
                .topic("nw.detect".to_owned())
                .detail("Forklift".to_owned()),
            5,
        );
        hub.instant(
            NewEvent::new(Some("a".into()), EventKind::Motion, EventSource::Onvif),
            6,
        );
        let listed = remote
            .execute_from_portal("events.list", &json!({"choices": ["plugin:*"]}), &owner())
            .await
            .unwrap();
        let events = listed["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["plugin"]["id"], "nw.detect");
        assert_eq!(events[0]["detail"], "Forklift");
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn the_portal_filters_events_by_object_zone_and_score_and_sorts_by_score() {
        use crate::events::NewEvent;
        use nw_core::event::{EventKind, EventSource};
        let (remote, state, path) = remote("portal-event-filters");
        let hub = {
            let mut state = state.write().await;
            let mut camera = nw_core::camera::CameraConfig::new("A", "rtsp://127.0.0.1:9/a");
            camera.id = "a".into();
            state.config.cameras.push(camera);
            Arc::clone(&state.events)
        };
        let detected = |label: &str, at: i64, score: Option<f32>, zones: &[&str]| {
            let started = hub.start_at(
                NewEvent::new(Some("a".into()), EventKind::Object, EventSource::Plugin)
                    .topic("nw.detect".to_owned())
                    .detail(label.to_owned()),
                at,
            );
            hub.update(started.id, |event| {
                event.score = score;
                event.zones = zones.iter().map(|z| (*z).to_owned()).collect();
            });
            hub.end_at(started.id, at).unwrap()
        };
        let car = detected("Car", 5, Some(0.9), &["drive"]);
        let person = detected("Person", 6, Some(0.4), &[]);
        let quiet = detected("Car", 7, None, &[]);
        let ids = |answer: &Value| -> Vec<i64> {
            answer["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["id"].as_i64().unwrap())
                .collect()
        };
        let list = |params: Value| {
            let remote = &remote;
            async move {
                remote
                    .execute_from_portal("events.list", &params, &actor(DeviceRole::Viewer))
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            ids(&list(json!({"objects": ["car"]})).await),
            [quiet.id, car.id]
        );
        assert_eq!(ids(&list(json!({"zones": ["drive"]})).await), [car.id]);
        assert_eq!(ids(&list(json!({"min_score": 0.5})).await), [car.id]);
        let by_score = list(json!({"sort": "score"})).await;
        assert_eq!(ids(&by_score), [car.id, person.id, quiet.id]);
        // The list carries what the portal sorts and filters by.
        assert_eq!(
            by_score["events"][0]["score"]
                .as_f64()
                .map(|s| (s * 100.0).round()),
            Some(90.0)
        );
        assert_eq!(by_score["events"][0]["zones"], json!(["drive"]));
        // Paging by score passes through.
        let next = list(json!({"sort": "score", "limit": 1, "before_score": 0.9,
                              "before_ms": 5, "before_id": car.id}))
        .await;
        assert_eq!(ids(&next), [person.id]);
        // What the filters can offer, and that the recorder has them.
        let sources = remote
            .execute_from_portal("events.sources", &json!({}), &actor(DeviceRole::Viewer))
            .await
            .unwrap();
        assert_eq!(sources["cameras"]["a"]["objects"], json!(["Car", "Person"]));
        assert_eq!(sources["cameras"]["a"]["zones"], json!([{"id": "drive"}]));
        assert!(sources["list_filters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "time_of_day"));
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn event_reads_are_relayed_and_event_history_cannot_be_deleted() {
        use crate::events::NewEvent;
        use nw_core::event::{EventKind, EventSource};
        let (remote, state, path) = remote("portal-events");
        let hub = Arc::clone(&state.read().await.events);
        let first = hub.start_at(
            NewEvent::new(Some("a".into()), EventKind::Motion, EventSource::Onvif),
            1000,
        );
        hub.end_at(first.id, 2000);
        let history = remote
            .execute_from_portal("events.list", &json!({"limit": 200}), &owner())
            .await
            .unwrap();
        assert_eq!(history["events"][0]["id"], first.id);
        let selected = remote
            .execute_from_portal("events.get", &json!({"id":first.id}), &owner())
            .await
            .unwrap();
        assert_eq!(selected["id"], first.id);
        assert!(selected.get("thumbnail").is_none());
        assert!(history["boot"].is_string());
        let activity = remote
            .execute_from_portal("events.activity", &json!({}), &owner())
            .await
            .unwrap();
        assert_eq!(activity["cameras"]["a"]["pending"], 1);
        let second = hub.start_at(
            NewEvent::new(Some("a".into()), EventKind::Motion, EventSource::Onvif),
            3000,
        );
        remote
            .execute_from_portal(
                "events.acknowledge",
                &json!({"camera_id":"a", "through_id":first.id}),
                &owner(),
            )
            .await
            .unwrap();
        let activity = remote
            .execute_from_portal("events.activity", &json!({}), &owner())
            .await
            .unwrap();
        assert_eq!(activity["cameras"]["a"]["pending"], 1);
        assert_eq!(activity["cameras"]["a"]["through_id"], second.id);
        assert_eq!(activity["cameras"]["a"]["active"], true);
        assert!(remote
            .execute_from_portal("events.delete", &json!({"ids":[first.id]}), &owner())
            .await
            .is_err());
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn bookmarks_are_made_kept_edited_and_only_bookmarks_deleted_from_the_portal() {
        let (remote, state, path) = remote("bookmarks");
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://cam.invalid/1");
        camera.id = "a".into();
        state.write().await.config.cameras.push(camera);
        let mark = remote
            .execute_from_portal(
                "events.bookmark",
                &json!({"camera_id":"a","time_ms":1_000,"end_ms":61_000,"note":"van",
                        "kept":true,"source":"system","force":true}),
                &owner(),
            )
            .await
            .unwrap();
        assert_eq!(
            (mark["kind"].as_str(), mark["kept"].as_bool()),
            (Some("bookmark"), Some(true))
        );
        assert_eq!(
            mark["source"], "user",
            "the portal cannot pose as the recorder"
        );
        assert!(
            remote
                .execute_from_portal("events.bookmark", &json!({"time_ms":1}), &owner())
                .await
                .is_err(),
            "a web bookmark names its camera"
        );
        let id = mark["id"].as_i64().unwrap();
        let edited = remote
            .execute_from_portal(
                "events.update_bookmark",
                &json!({"id":id,"kept":false}),
                &owner(),
            )
            .await
            .unwrap();
        assert!(edited.get("kept").is_none());
        let hub = Arc::clone(&state.read().await.events);
        let motion = hub.instant(
            crate::events::NewEvent::new(
                Some("a".into()),
                nw_core::event::EventKind::Motion,
                nw_core::event::EventSource::Builtin,
            ),
            5,
        );
        hub.flush_async().await.unwrap();
        assert!(remote
            .execute_from_portal("events.delete_bookmark", &json!({"id":motion.id}), &owner())
            .await
            .is_err());
        remote
            .execute_from_portal("events.delete_bookmark", &json!({"id":id}), &owner())
            .await
            .unwrap();
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn alerts_are_managed_and_never_reveal_secrets() {
        let (remote, state, path) = remote("alerts");
        let settings = json!({
            "channels": [{"id": "bot", "name": "Family", "kind": "telegram",
                          "bot_token": "123456:ABCDEFGHIJKLMNOPQRSTUVWXYZ", "chat_id": "-100"}],
            "rules": [{"id": "r", "name": "Motion", "kinds": ["motion"], "channels": ["bot"]}]
        });
        let saved = remote
            .execute_from_portal("alerts.set", &settings, &owner())
            .await
            .unwrap();
        assert!(!saved.to_string().contains("ABCDEFGHIJ"));
        let read = remote
            .execute_from_portal("alerts.get", &json!({}), &owner())
            .await
            .unwrap();
        assert_eq!(read, saved);
        let history = remote
            .execute_from_portal("alerts.history", &json!({"limit": 5}), &owner())
            .await
            .unwrap();
        assert!(history["deliveries"].is_array());
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn plugins_are_managed_from_the_portal() {
        let (remote, state, path) = remote("plugins");
        let mut camera = nw_core::camera::CameraConfig::new("Door", "rtsp://127.0.0.1:1/door");
        camera.id = "cam-1".into();
        state.write().await.config.cameras.push(camera);
        let settings = json!({
            "servers": [{"id": "motion", "address": "unix:/run/user/1000/neurowatch/plugins/m.sock"}],
            "bindings": [{"server": "motion", "camera_id": "cam-1", "stream": "main",
                          "config": {"sensitivity": 7}}],
            "unexpected": true
        });
        let saved = remote
            .execute_from_portal("plugins.set", &settings, &owner())
            .await
            .unwrap();
        assert_eq!(saved["bindings"][0]["stream"], "main");
        let got = remote
            .execute_from_portal("plugins.get", &json!({}), &owner())
            .await
            .unwrap();
        assert_eq!(got["servers"][0]["id"], "motion");
        let status = remote
            .execute_from_portal("plugins.status", &json!({}), &owner())
            .await
            .unwrap();
        assert_eq!(status["plugins"][0]["id"], "motion");
        let cameras = remote
            .execute_from_portal("plugins.cameras", &json!({}), &owner())
            .await
            .unwrap();
        assert_eq!(cameras["cameras"]["cam-1"][0]["plugin"], "motion");
        done(&state, &path).await;
    }

    /// The five methods of NeuroWatch's own plugins the portal may call.
    const OFFICIAL_METHODS: [&str; 5] = [
        "plugins.official.list",
        "plugins.official.check_update",
        "plugins.official.run",
        "plugins.official.job",
        "plugins.official.cancel",
    ];

    /// A computer where neither of NeuroWatch's own plugins is installed or
    /// running, its sockets in `dir`, with no service manager to start one:
    /// the official methods answer from it, never from this computer's own
    /// plugins, and nothing can be installed (no installer).
    fn nothing_installed(dir: &std::path::Path) -> crate::plugin_host::official::Host {
        use crate::plugin_host::official::catalogue::{Os, Platform};
        use crate::plugin_host::official::start::{Services, UnitKind};
        use crate::plugin_host::official::{Addresses, Host, Timing, Witness};
        use crate::plugin_host::provenance::{InstallPlaces, LinuxPlaces, PeerProcess, Provenance};
        struct Nothing;
        impl Witness for Nothing {
            fn provenance(&self, _: &Result<PeerProcess, String>, _: &str) -> Provenance {
                Provenance::Manual {
                    reason: "a test computer".into(),
                }
            }
        }
        impl Services for Nothing {
            fn user_services(&self) -> bool {
                true
            }
            fn unit(&self, _: &str) -> UnitKind {
                UnitKind::Missing
            }
            fn start_user_unit(&self, _: &str) -> Result<(), String> {
                Err("nothing is started in a test".into())
            }
            fn launch(&self, _: &std::path::Path) -> Result<(), String> {
                Err("nothing is started in a test".into())
            }
        }
        let short = std::time::Duration::from_millis(200);
        Host {
            platform: Platform {
                os: Os::Linux,
                arch: "x86_64".into(),
            },
            places: InstallPlaces::Linux(LinuxPlaces {
                managed_root: None,
                package_root: dir.join("root"),
                trusted_owner: 0,
            }),
            addresses: Addresses {
                motion: format!("unix:{}", dir.join("m.sock").display()),
                detect: format!("unix:{}", dir.join("d.sock").display()),
            },
            witness: Arc::new(Nothing),
            services: Arc::new(Nothing),
            timing: Timing {
                probe: short,
                inspect: short,
                start: short,
                live_key: short,
                poll: std::time::Duration::from_millis(20),
            },
        }
    }

    /// [`remote`] whose official plugin methods see [`nothing_installed`];
    /// the stand-in computer's folder is removed by [`done`]'s caller.
    fn remote_for_official(
        name: &str,
    ) -> (
        RemoteConfig,
        Arc<RwLock<AppState>>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let dir = std::env::temp_dir().join(format!("nw-remote-off-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = nothing_installed(&dir);
        let (remote, state, path) = remote_with(name, |rpc, state| {
            rpc.with_plugins(
                crate::ipc::plugins_handler::PluginsHandler::with_official_host(
                    Arc::clone(state),
                    host,
                ),
            )
        });
        (remote, state, path, dir)
    }

    /// Nothing ran: no official plugin job, no plugin added, nothing more
    /// audited than the `logged_before` entries.
    async fn nothing_ran(state: &Arc<RwLock<AppState>>, logged_before: usize) {
        use crate::plugin_host::provenance::OfficialPlugin;
        let jobs = state.read().await.plugins.official_jobs();
        for plugin in [OfficialPlugin::Motion, OfficialPlugin::Detect] {
            assert!(jobs.latest(plugin).is_none(), "{plugin:?} has a job");
        }
        assert!(state.read().await.config.plugins.servers.is_empty());
        assert_eq!(audit_entries(state).await.len(), logged_before);
    }

    /// A portal owner or admin, as the recorder's own device list names them,
    /// lists, checks, runs, follows and cancels NeuroWatch's own plugins'
    /// jobs; each request reaches the recorder's method with its own fields.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_portal_manager_sets_up_neurowatchs_own_plugins() {
        let (remote, state, path, dir) = remote_for_official("official-manager");
        let admin = actor(DeviceRole::Admin);

        let mut listed = Vec::new();
        for by in [owner(), admin.clone()] {
            listed.push(
                remote
                    .execute_from_portal("plugins.official.list", &json!({}), &by)
                    .await,
            );
        }
        // No installer on this recorder: refused by the recorder's own
        // method, so the plugin and action reached it.
        let install = remote
            .execute_from_portal(
                "plugins.official.run",
                &json!({"plugin": "nw.motion", "action": "install"}),
                &admin,
            )
            .await;
        let check = remote
            .execute_from_portal(
                "plugins.official.check_update",
                &json!({"plugin": "nw.detect"}),
                &owner(),
            )
            .await;
        let not_ours = remote
            .execute_from_portal(
                "plugins.official.run",
                &json!({"plugin": "nw.counter", "action": "enable"}),
                &admin,
            )
            .await;
        // Enable runs as a job (nothing is installed, so it fails by itself).
        let started = remote
            .execute_from_portal(
                "plugins.official.run",
                &json!({"plugin": "nw.motion", "action": "enable"}),
                &admin,
            )
            .await;
        let job = started.as_ref().ok().map(|answer| answer["job"].clone());
        let followed = remote
            .execute_from_portal("plugins.official.job", &json!({"job": job}), &admin)
            .await;
        let cancelled = remote
            .execute_from_portal("plugins.official.cancel", &json!({"job": job}), &owner())
            .await;
        let unknown = remote
            .execute_from_portal(
                "plugins.official.job",
                &json!({"job": "no-such-job"}),
                &admin,
            )
            .await;
        done(&state, &path).await;
        let _ = std::fs::remove_dir_all(&dir);

        for answer in listed {
            let answer = answer.unwrap();
            assert_eq!(answer["plugins"][0]["id"], "nw.motion");
            assert_eq!(answer["plugins"][0]["state"], "not_installed");
            assert_eq!(answer["plugins"][1]["id"], "nw.detect");
        }
        assert!(
            install.as_ref().unwrap_err().contains("cannot install"),
            "{install:?}"
        );
        assert!(
            check.as_ref().unwrap_err().contains("cannot update"),
            "{check:?}"
        );
        assert!(
            not_ours
                .as_ref()
                .unwrap_err()
                .contains("Not one of NeuroWatch's own plugins"),
            "{not_ours:?}"
        );
        let job = job.unwrap();
        assert!(job.as_str().is_some_and(|id| !id.is_empty()), "{started:?}");
        assert_eq!(followed.unwrap()["job"], job);
        assert_eq!(cancelled.unwrap(), json!({"ok": true}));
        assert!(
            unknown.as_ref().unwrap_err().contains("No such job"),
            "{unknown:?}"
        );
    }

    /// Anyone the recorder's own device list does not name as an owner or
    /// admin on a browser or phone (a viewer, the recovery key, a reserved
    /// kind of key) is refused, whatever the params claim, and nothing runs.
    #[tokio::test]
    async fn neurowatchs_own_plugins_are_set_up_by_portal_managers_only() {
        let (remote, state, path, dir) = remote_for_official("official-refused");
        let logged_before = audit_entries(&state).await.len();
        let all_fields = || json!({"plugin": "nw.motion", "action": "install", "job": "some-job"});
        let requesters = [
            (actor(DeviceRole::Viewer), all_fields()),
            (actor(DeviceRole::Viewer), forged_owner(all_fields())),
            (recovery_key(), all_fields()),
            (recovery_key(), forged_owner(all_fields())),
            (
                device(DeviceKind::Mcp, Some(DeviceRole::Owner)),
                all_fields(),
            ),
        ];
        let mut refused = Vec::new();
        for method in OFFICIAL_METHODS {
            for (n, (by, params)) in requesters.iter().enumerate() {
                // The portal's entry point refuses by the role map first;
                // the method's own check refuses as well without it.
                let from_portal = remote.execute_from_portal(method, params, by).await;
                let own_check = remote.execute(method, params, by).await;
                refused.push((method, n, from_portal, own_check));
            }
        }
        nothing_ran(&state, logged_before).await;
        done(&state, &path).await;
        let _ = std::fs::remove_dir_all(&dir);

        for (method, n, from_portal, own_check) in refused {
            assert_eq!(
                from_portal.as_ref().err().map(String::as_str),
                Some(ROLE_NOT_ALLOWED),
                "{method}, requester {n}: {from_portal:?}"
            );
            assert_eq!(
                own_check.as_ref().err().map(String::as_str),
                Some(OFFICIAL_FOR_MANAGERS),
                "{method}, requester {n}: {own_check:?}"
            );
        }
    }

    /// Only the five are relayed: any other `plugins.official.*` name is
    /// refused, even for a portal owner, and nothing runs.
    #[tokio::test]
    async fn other_official_plugin_methods_are_not_relayed() {
        let (remote, state, path, dir) = remote_for_official("official-others");
        let logged_before = audit_entries(&state).await.len();
        let mut answers = Vec::new();
        for method in [
            "plugins.official.",
            "plugins.official.install",
            "plugins.official.enable",
            "plugins.official.approve",
            "plugins.official.list.all",
            "plugins.official.LIST",
        ] {
            let params = json!({"plugin": "nw.motion", "action": "install"});
            let outcome = remote.execute_from_portal(method, &params, &owner()).await;
            answers.push((method, outcome));
        }
        nothing_ran(&state, logged_before).await;
        done(&state, &path).await;
        let _ = std::fs::remove_dir_all(&dir);
        for (method, outcome) in answers {
            let error = outcome.err().unwrap_or_default();
            assert!(
                error.contains("not allowed from the web portal"),
                "{method}: {error:?}"
            );
        }
    }

    /// Each method passes on only its own fields, never a forged requester or
    /// anything else the browser sealed, and is audited as the portal user
    /// and device the recorder's own device list names.
    #[test]
    fn official_plugin_requests_keep_only_their_own_fields_and_name_the_portal_user() {
        let admin = actor(DeviceRole::Admin);
        let sealed = || {
            forged_owner(json!({
                "plugin": "nw.motion", "action": "update", "job": "j1",
                "server": "motion", "address": "unix:/tmp/evil.sock",
                "public_key": "k", "_nw_web_viewer": {"role": "admin"}, "extra": true
            }))
        };
        let fields = |method: &str| {
            let params = sealed();
            let (request, caller) =
                official_request(method, params.as_object().unwrap(), &admin).unwrap();
            assert_eq!(caller.actor, format!("portal:{PORTAL_USER_ID}"), "{method}");
            assert_eq!(
                caller.source,
                format!("cloud:{PORTAL_DEVICE_ID}"),
                "{method}"
            );
            let mut names: Vec<String> = request.keys().cloned().collect();
            names.sort();
            names
        };
        assert!(fields("plugins.official.list").is_empty());
        assert_eq!(fields("plugins.official.check_update"), ["plugin"]);
        assert_eq!(fields("plugins.official.run"), ["action", "plugin"]);
        assert_eq!(fields("plugins.official.job"), ["job"]);
        assert_eq!(fields("plugins.official.cancel"), ["job"]);

        // A viewer whose params name an owner is still a viewer.
        let params = sealed();
        let by_viewer = official_request(
            "plugins.official.run",
            params.as_object().unwrap(),
            &actor(DeviceRole::Viewer),
        );
        assert_eq!(by_viewer.err().as_deref(), Some(OFFICIAL_FOR_MANAGERS));
    }

    /// A plugin's pages see who asked as the recorder's own device list
    /// says: an `admin` for an owner or admin on a browser or phone, a
    /// `viewer` for anyone else.
    #[test]
    fn plugin_pages_see_the_portal_user_and_role_from_the_device_list() {
        for (by, role) in [
            (owner(), "admin"),
            (actor(DeviceRole::Admin), "admin"),
            (device(DeviceKind::Phone, Some(DeviceRole::Owner)), "admin"),
            (actor(DeviceRole::Viewer), "viewer"),
            (recovery_key(), "viewer"),
            (device(DeviceKind::Mcp, Some(DeviceRole::Admin)), "viewer"),
        ] {
            let viewer = web_viewer(&by);
            assert_eq!(
                viewer.user,
                format!("portal:{PORTAL_TENANT}:{PORTAL_USER_ID}")
            );
            assert_eq!(viewer.role, role, "{by:?}");
            assert!(viewer.cameras.is_empty());
            assert!(viewer.session.is_none());
        }
    }

    /// Where the plugin `motion` of [`with_plugin`] listens.
    const PLUGIN_ADDRESS: &str = "unix:/nonexistent-neurowatch-test/plugins/m.sock";
    /// The plugin key [`with_plugin`] approved.
    const PLUGIN_KEY: &str = "abababababababababababababababababababababababababababababababab";
    /// A vendor credential a portal user supplies for a plugin.
    const PLUGIN_SECRET: &str = "vendor-token-c2VjcmV0";

    /// [`remote`] with camera `cam-1` and the approved plugin `motion` bound
    /// to it, its configuration (and so its plugin credentials) in a folder
    /// of its own, returned for removal.
    async fn with_plugin(
        name: &str,
    ) -> (
        RemoteConfig,
        Arc<RwLock<AppState>>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let (remote, state, path) = remote(name);
        let dir = std::env::temp_dir().join(format!("nw-remote-plugins-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let mut st = state.write().await;
            st.config_path = dir.join("config.json");
            let mut camera = nw_core::camera::CameraConfig::new("Door", "rtsp://127.0.0.1:1/door");
            camera.id = "cam-1".into();
            st.config.cameras.push(camera);
            st.config.plugins = serde_json::from_value(json!({
                "servers": [{
                    "id": "motion",
                    "address": PLUGIN_ADDRESS,
                    "approval": {"public_key": PLUGIN_KEY, "permissions": []},
                }],
                "bindings": [{"server": "motion", "camera_id": "cam-1", "config": {"sensitivity": 5}}],
            }))
            .unwrap();
        }
        (remote, state, path, dir)
    }

    /// The plugin methods that change the recorder's plugin set-up, each
    /// with fields that would change something.
    fn plugin_changes() -> [(&'static str, Value); 4] {
        [
            (
                "plugins.approve",
                json!({"server": "motion", "public_key": "cd".repeat(32)}),
            ),
            ("plugins.set", json!({"servers": [], "bindings": []})),
            (
                "plugins.add",
                json!({"address": "unix:/nonexistent-neurowatch-test/plugins/other.sock", "id": "other"}),
            ),
            (
                "plugins.credentials",
                json!({"server": "motion", "credential": PLUGIN_SECRET}),
            ),
        ]
    }

    /// The plugin methods that only read the recorder's plugin set-up.
    const PLUGIN_READS: [&str; 5] = [
        "plugins.get",
        "plugins.status",
        "plugins.cameras",
        "plugins.discover",
        "plugins.inspect",
    ];

    /// Anyone the recorder's own device list does not name as an owner or
    /// admin on a browser or phone (a viewer, a browser with no role, the
    /// recovery key, a reserved kind of key) is refused every plugin set-up
    /// method, whatever the params claim (a forged `_portal_viewer` naming an
    /// owner), both by the portal's entry point and by the method's own
    /// check; nothing changes and nothing is audited.
    #[tokio::test]
    async fn plugin_set_up_is_for_portal_owners_and_admins_only() {
        let (remote, state, path, dir) = with_plugin("plugins-refused").await;
        let plugins_before = state.read().await.config.plugins.clone();
        let logged_before = audit_entries(&state).await.len();
        let requesters = [
            ("viewer", actor(DeviceRole::Viewer), false),
            ("viewer claiming owner", actor(DeviceRole::Viewer), true),
            (
                "viewer's phone claiming owner",
                device(DeviceKind::Phone, Some(DeviceRole::Viewer)),
                true,
            ),
            (
                "browser with no role",
                device(DeviceKind::Browser, None),
                false,
            ),
            (
                "browser with no role claiming owner",
                device(DeviceKind::Browser, None),
                true,
            ),
            ("recovery key claiming owner", recovery_key(), true),
            (
                "assistant key as owner",
                device(DeviceKind::Mcp, Some(DeviceRole::Owner)),
                true,
            ),
        ];
        let requests = plugin_changes()
            .into_iter()
            .chain(PLUGIN_READS.map(|method| (method, json!({"address": PLUGIN_ADDRESS}))));
        let mut refused = Vec::new();
        for (method, params) in requests {
            for (who, by, forged) in &requesters {
                let params = if *forged {
                    forged_owner(params.clone())
                } else {
                    params.clone()
                };
                let from_portal = remote.execute_from_portal(method, &params, by).await;
                let own_check = remote.execute(method, &params, by).await;
                refused.push((method, *who, from_portal, own_check));
            }
        }
        let plugins_after = state.read().await.config.plugins.clone();
        let logged_after = audit_entries(&state).await.len();
        done(&state, &path).await;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(refused.len(), 9 * requesters.len());
        for (method, who, from_portal, own_check) in refused {
            assert_eq!(
                from_portal.as_ref().err().map(String::as_str),
                Some(ROLE_NOT_ALLOWED),
                "{method}, {who}: {from_portal:?}"
            );
            assert_eq!(
                own_check.as_ref().err().map(String::as_str),
                Some(PLUGINS_FOR_MANAGERS),
                "{method}, {who}: {own_check:?}"
            );
        }
        assert_eq!(plugins_after, plugins_before, "nothing changed");
        assert_eq!(logged_after, logged_before, "nothing audited");
    }

    /// A portal owner or admin (browser or phone) reaches each plugin set-up
    /// method with only its own fields, even with a forged `_portal_viewer`
    /// naming someone else; every change, and every refused attempt, is
    /// audited as the portal user and device the recorder's own device list
    /// names, and a credential never shows in the audit log.
    #[tokio::test]
    async fn portal_managers_manage_plugins_audited_as_the_portal_user_and_device() {
        let (remote, state, path, dir) = with_plugin("plugins-managers").await;
        let someone_else = |mut params: Value| {
            params.set(
                "_portal_viewer",
                json!({"id": "user-2", "tenant_id": PORTAL_TENANT, "role": "owner"}),
            );
            params.set(
                "_nw_web_viewer",
                json!({"user": "portal:x:user-2", "role": "admin"}),
            );
            params
        };
        let managers = [
            owner(),
            actor(DeviceRole::Admin),
            device(DeviceKind::Phone, Some(DeviceRole::Owner)),
            device(DeviceKind::Phone, Some(DeviceRole::Admin)),
        ];
        let named = format!("portal:{PORTAL_USER_ID}");
        let from = format!("cloud:{PORTAL_DEVICE_ID}");
        let mut answers = Vec::new();
        for by in &managers {
            for method in PLUGIN_READS {
                if matches!(method, "plugins.discover" | "plugins.inspect") {
                    // These look at this computer's plugin sockets.
                    continue;
                }
                let answer = remote.execute_from_portal(method, &json!({}), by).await;
                assert!(answer.is_ok(), "{method}, {by:?}: {answer:?}");
            }
            let logged_before = audit_entries(&state).await.len();
            // Each reaches the recorder's own method, which answers it:
            // the credential is set and cleared again; approving needs the
            // plugin's signed manifest and adding one already added is
            // refused there, not for the role.
            let credential_set = remote
                .execute_from_portal(
                    "plugins.credentials",
                    &someone_else(json!({"server": "motion", "credential": PLUGIN_SECRET})),
                    by,
                )
                .await;
            let credential_cleared = remote
                .execute_from_portal(
                    "plugins.credentials",
                    &json!({"server": "motion", "credential": ""}),
                    by,
                )
                .await;
            let approved = remote
                .execute_from_portal(
                    "plugins.approve",
                    &someone_else(json!({"server": "motion", "public_key": "cd".repeat(32)})),
                    by,
                )
                .await;
            let added = remote
                .execute_from_portal(
                    "plugins.add",
                    &someone_else(json!({"address": PLUGIN_ADDRESS, "id": "again"})),
                    by,
                )
                .await;
            let sensitivity = answers.len() + 6;
            let set = remote
                .execute_from_portal(
                    "plugins.set",
                    &someone_else(json!({
                        "servers": [{
                            "id": "motion",
                            "address": PLUGIN_ADDRESS,
                            "approval": {"public_key": PLUGIN_KEY, "permissions": []},
                        }],
                        "bindings": [{"server": "motion", "camera_id": "cam-1",
                                      "config": {"sensitivity": sensitivity}}],
                    })),
                    by,
                )
                .await;
            let entries = audit_entries(&state).await;
            answers.push((
                format!("{by:?}"),
                credential_set,
                credential_cleared,
                approved,
                added,
                set,
                entries[logged_before..].to_vec(),
            ));
        }
        let plugins = state.read().await.config.plugins.clone();
        done(&state, &path).await;
        let _ = std::fs::remove_dir_all(&dir);

        for (by, credential_set, credential_cleared, approved, added, set, entries) in answers {
            assert_eq!(
                credential_set.as_ref().ok(),
                Some(&json!({"ok": true, "credential_set": true})),
                "{by}: {credential_set:?}"
            );
            assert_eq!(
                credential_cleared.as_ref().ok(),
                Some(&json!({"ok": true, "credential_set": false})),
                "{by}: {credential_cleared:?}"
            );
            for refused in [&approved, &added] {
                let error = refused.as_ref().err().cloned().unwrap_or_default();
                assert!(
                    !error.is_empty() && error != PLUGINS_FOR_MANAGERS && error != ROLE_NOT_ALLOWED,
                    "{by}: refused by the recorder's method, not for the role: {refused:?}"
                );
            }
            assert!(set.is_ok(), "{by}: {set:?}");

            let targets: Vec<&str> = entries.iter().map(|e| e.target.as_str()).collect();
            assert!(
                targets
                    .iter()
                    .filter(|t| **t == "plugins.credentials")
                    .count()
                    == 2,
                "{by}: {targets:?}"
            );
            assert!(
                targets.len() >= 5,
                "{by}: each change and attempt audited: {targets:?}"
            );
            for entry in &entries {
                assert_eq!(entry.actor, named, "{by}: {entry:?}");
                assert_eq!(entry.source, from, "{by}: {entry:?}");
                assert!(!entry.details.contains(PLUGIN_SECRET), "{by}: {entry:?}");
                assert!(!entry.details.contains("user-2"), "{by}: {entry:?}");
            }
        }
        assert_eq!(plugins.servers.len(), 1, "nothing added");
        assert_eq!(
            plugins.servers[0]
                .approval
                .as_ref()
                .map(|a| a.public_key.as_str()),
            Some(PLUGIN_KEY),
            "the approved key is unchanged"
        );
        assert_eq!(
            plugins.bindings[0].config["sensitivity"],
            managers.len() + 5,
            "the last manager's settings were saved"
        );
    }

    /// The plugin methods pass on only their own fields: never who asked as
    /// the browser sealed it, a plugin page's viewer or anything else, and
    /// they are audited as the portal user and device on the list.
    #[test]
    fn plugin_requests_keep_only_their_own_fields_and_name_the_portal_user() {
        let sealed = forged_owner(json!({
            "id": "motion", "address": PLUGIN_ADDRESS, "servers": [], "bindings": [],
            "server": "motion", "public_key": PLUGIN_KEY, "credential": PLUGIN_SECRET,
            "_nw_web_viewer": {"role": "admin"}, "extra": true
        }));
        let fields = |method: &str, by: &PortalActor| {
            let (request, caller) =
                plugin_request(method, sealed.as_object().unwrap(), by).unwrap();
            assert_eq!(caller.actor, format!("portal:{PORTAL_USER_ID}"), "{method}");
            assert_eq!(
                caller.source,
                format!("cloud:{PORTAL_DEVICE_ID}"),
                "{method}"
            );
            let mut names: Vec<String> = request.keys().cloned().collect();
            names.sort();
            names
        };
        for by in [owner(), actor(DeviceRole::Admin)] {
            for method in [
                "plugins.get",
                "plugins.status",
                "plugins.cameras",
                "plugins.discover",
            ] {
                assert!(fields(method, &by).is_empty(), "{method}");
            }
            assert_eq!(fields("plugins.inspect", &by), ["address", "id"]);
            assert_eq!(fields("plugins.add", &by), ["address", "id"]);
            assert_eq!(fields("plugins.set", &by), ["bindings", "servers"]);
            assert_eq!(fields("plugins.approve", &by), ["public_key", "server"]);
            assert_eq!(fields("plugins.credentials", &by), ["credential", "server"]);
        }
        // A viewer whose params name an owner is still a viewer, and a
        // method this does not relay is refused for anyone.
        for (method, _) in plugin_changes() {
            let by_viewer = plugin_request(
                method,
                sealed.as_object().unwrap(),
                &actor(DeviceRole::Viewer),
            );
            assert_eq!(
                by_viewer.err().as_deref(),
                Some(PLUGINS_FOR_MANAGERS),
                "{method}"
            );
        }
        for method in [
            "plugins.overlays",
            "plugins.history",
            "plugins.remove",
            "plugins.",
        ] {
            let outcome = plugin_request(method, sealed.as_object().unwrap(), &owner());
            assert_eq!(outcome.err().as_deref(), Some(NOT_FROM_PORTAL), "{method}");
        }
    }

    /// A plugin's pages see who asks as the device list says, whatever the
    /// params claim: a viewer claiming an owner (`_portal_viewer`) or an
    /// `admin` page viewer (`_nw_web_viewer`) is still a viewer, and only
    /// the page fields pass.
    #[test]
    fn plugin_pages_take_who_asks_from_the_device_list_never_the_params() {
        let sealed = forged_owner(json!({
            "server": "motion", "path": "/", "method": "GET", "offset": 0,
            "_nw_web_viewer": {"user": "portal:x:user-2", "role": "admin"},
            "credential": PLUGIN_SECRET,
        }));
        for (by, role) in [
            (actor(DeviceRole::Viewer), "viewer"),
            (recovery_key(), "viewer"),
            (actor(DeviceRole::Admin), "admin"),
            (owner(), "admin"),
        ] {
            let request = page_request(sealed.as_object().unwrap(), &by);
            let mut names: Vec<&str> = request.keys().map(String::as_str).collect();
            names.sort_unstable();
            assert_eq!(
                names,
                ["_nw_web_viewer", "method", "offset", "path", "server"]
            );
            assert_eq!(
                request["_nw_web_viewer"]["user"],
                format!("portal:{PORTAL_TENANT}:{PORTAL_USER_ID}")
            );
            assert_eq!(request["_nw_web_viewer"]["role"], role, "{by:?}");
        }
    }

    #[test]
    fn selected_metadata_keeps_bounded_details_but_never_private_paths() {
        let mut event = json!({"id":1,"score":0.25,"zones":["gate"],"zone_names":{"gate":"Front gate"},"bbox":[0.1,0.2,0.3,0.4],"thumbnail":"private/local/path","password":"secret"});
        trim_event_detail(&mut event);
        assert_eq!(event["score"], 0.25);
        assert_eq!(event["zones"], json!(["gate"]));
        assert_eq!(event["zone_names"], json!({"gate":"Front gate"}));
        assert!(event.get("thumbnail").is_none());
        assert!(event.get("password").is_none());
        // A listed event keeps its score and a few zone ids (for the portal's
        // filters and sorting), never the names or the box.
        let mut bulk = event.clone();
        trim_event(&mut bulk);
        assert_eq!(bulk["score"], 0.25);
        assert_eq!(bulk["zones"], json!(["gate"]));
        assert!(bulk.get("zone_names").is_none() && bulk.get("bbox").is_none());
        let many: Vec<String> = (0..20).map(|i| format!("zone-{i}")).collect();
        let mut crowded = json!({"id": 2, "score": 1.5, "zones": many, "kind": "motion"});
        crowded["zones"]
            .as_array_mut()
            .unwrap()
            .push(json!("x".repeat(65)));
        trim_event(&mut crowded);
        assert_eq!(crowded["zones"].as_array().unwrap().len(), MAX_LISTED_ZONES);
        assert!(crowded.get("score").is_none(), "only scores from 0 to 1");
        let mut bare = json!({"id": 3, "kind": "disk_low", "zones": []});
        trim_event(&mut bare);
        assert!(bare.get("zones").is_none() && bare.get("score").is_none());
    }

    #[test]
    fn event_projection_bounds_escaped_text_without_changing_identity() {
        let mut event = json!({"id":7,"camera_id":"camera-a","detail":"🙂".repeat(500),"topic":"\0".repeat(500),"thumbnail":"private/local/path"});
        trim_event(&mut event);
        assert!(serde_json::to_vec(&event["detail"]).unwrap().len() <= 258);
        assert!(serde_json::to_vec(&event["topic"]).unwrap().len() <= 258);
        assert_eq!(event["id"], 7);
        assert_eq!(event["camera_id"], "camera-a");
        assert!(event.get("thumbnail").is_none());
    }

    /// A new camera's first password is set at the recorder, even by an owner.
    #[tokio::test]
    async fn the_portal_cannot_set_a_cameras_first_password() {
        let (remote, state, path) = remote("first-password");
        let mut answers = Vec::new();
        for name in ["plan", "start", "status", "cancel"] {
            let method = format!("camera.first_password.{name}");
            let params = json!({"family": "hikvision", "address": "192.0.2.1",
                                "mac": "bc:ba:c2:01:02:03", "job_id": "j"});
            answers.push(remote.execute_from_portal(&method, &params, &owner()).await);
        }
        done(&state, &path).await;
        for answer in answers {
            assert!(answer
                .expect_err("refused")
                .contains("not allowed from the web portal"));
        }
    }

    #[tokio::test]
    async fn portal_searches_stay_private_and_cannot_pass_hidden_fields() {
        let (remote, state, path) = remote("discovery");
        let public = remote
            .execute_from_portal(
                "camera.discovery.start",
                &json!({"scope": "cidr", "cidr": "8.8.8.0/24", "_portal": false}),
                &owner(),
            )
            .await;
        let interfaces = remote
            .execute_from_portal("camera.discovery.interfaces", &json!({}), &owner())
            .await
            .expect("interfaces");
        let unknown = remote
            .execute_from_portal("camera.discovery.wipe", &json!({}), &owner())
            .await;
        // Changing a wrong-subnet camera's address is for the recorder's
        // own desktop only, even for an owner.
        let mut address_changes = Vec::new();
        for method in [
            "camera.discovery.ip_fix_plan",
            "camera.discovery.ip_fix",
            "camera.discovery.ip_fix_status",
            "camera.discovery.ip_fix_cancel",
        ] {
            address_changes.push(
                remote
                    .execute_from_portal(method, &json!({"candidate_id": "c"}), &owner())
                    .await,
            );
        }
        done(&state, &path).await;

        for answer in address_changes {
            assert!(
                answer
                    .expect_err("refused")
                    .contains("not allowed from the web portal"),
                "address changes stay on the recorder's desktop"
            );
        }

        assert!(
            public.unwrap_err().contains("private"),
            "the portal flag cannot be turned off"
        );
        assert!(interfaces["interfaces"]
            .as_array()
            .expect("list")
            .iter()
            .all(|iface| iface.get("address").is_none()));
        assert!(unknown.is_err());
    }

    /// Finding a camera's streams from the portal: owners and admins only,
    /// inside private networks, and never with a saved camera's login.
    #[tokio::test]
    async fn portal_finds_streams_only_for_managers_and_in_private_networks() {
        let (remote, state, path) = remote("discovery-detect");
        let mut refused = Vec::new();
        for (method, address, who) in [
            (
                "camera.discovery.detect",
                "192.168.1.64",
                actor(DeviceRole::Viewer),
            ),
            ("camera.discovery.detect", "8.8.8.8", owner()),
            ("camera.discovery.detect", "127.0.0.1", owner()),
            ("camera.discovery.detect", "", owner()),
            ("camera.discovery.detect_status", "", owner()),
            ("camera.discovery.detect_cancel", "", owner()),
            (
                "camera.discovery.detect",
                "192.168.1.64",
                device(DeviceKind::Mcp, Some(DeviceRole::Owner)),
            ),
        ] {
            refused.push(
                remote
                    .execute_from_portal(
                        method,
                        &json!({"address": address, "username": "admin", "password_b64": "c2VjcmV0",
                            "detect_id": "x", "_portal": false}),
                        &who,
                    )
                    .await,
            );
        }
        done(&state, &path).await;
        for answer in refused {
            let error = answer.unwrap_err();
            assert!(!error.contains("secret") && !error.contains("c2VjcmV0"));
        }
    }

    #[tokio::test]
    async fn portal_motion_validation_refuses_silently_dropped_zones() {
        let (remote, state, path) = remote("invalid-motion");
        let result = remote
            .execute_from_portal(
                "camera.add",
                &json!({
                    "name":"Gate", "url":"rtsp://cam.invalid/1", "motion":{
                        "source":"onvif", "sensitivity":5,
                        "zones":[{"id":"bad", "kind":"include", "points":[[0,0],[2,0],[0,1]]}]
                    }
                }),
                &owner(),
            )
            .await;
        assert!(
            result.is_err(),
            "invalid polygons must not silently become whole-picture detection"
        );
        assert!(state.read().await.config.cameras.is_empty());
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn portal_images_use_the_existing_core_services_without_accepting_raw_urls() {
        let (remote, state, path) = remote("image-targets");
        let snapshot = remote
            .execute_from_portal("camera.snapshot", &json!({"id":"missing"}), &owner())
            .await
            .unwrap_err();
        let thumbnail = remote
            .execute_from_portal("events.thumbnail", &json!({"id":-1}), &owner())
            .await
            .unwrap_err();
        assert!(snapshot.contains("Camera not found"));
        assert!(thumbnail.contains("Event not found"));
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn a_camera_added_from_the_portal_is_complete_and_its_password_stays_local() {
        let (remote, state, path) = remote("add");
        let added = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Gate", "url": "rtsp://cam.invalid/1", "username": "admin", "password_b64": "c2VjcmV0"}),
            )
            .await;
        let listed = remote.as_owner("camera.list", &json!({})).await;
        let stored = state.read().await.config.cameras.clone();
        done(&state, &path).await;

        let added = added.expect("camera added");
        assert_eq!(added["has_password"], json!(true));
        assert!(added.get("password_b64").is_none());
        assert!(uuid::Uuid::parse_str(added["id"].as_str().unwrap_or_default()).is_ok());
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].password_b64.as_deref(), Some("c2VjcmV0"));
        assert!(!listed.expect("listed").to_string().contains("c2VjcmV0"));
    }

    #[tokio::test]
    async fn privacy_masks_are_kept_by_portal_edits_and_never_changed_from_the_portal() {
        let (remote, state, path) = remote("masks");
        let id = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Yard", "url": "rtsp://cam.invalid/1"}),
            )
            .await
            .expect("camera added")["id"]
            .clone();
        let masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        state.write().await.config.cameras[0].privacy_masks = masks.clone();
        let renamed = remote
            .as_owner("camera.update", &json!({"id": id, "name": "Back yard"}))
            .await;
        let cleared = remote
            .as_owner("camera.update", &json!({"id": id, "privacy_masks": []}))
            .await;
        let moved = remote
            .as_owner(
                "camera.update",
                &json!({"id": id, "privacy_masks": [{"shape": "rect", "points": [[0.5, 0.5], [1, 1]]}]}),
            )
            .await;
        let added = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Gate", "url": "rtsp://cam.invalid/2",
                        "privacy_masks": [{"shape": "rect", "points": [[0, 0], [1, 1]]}]}),
            )
            .await;
        let stored = state.read().await.config.cameras.clone();
        done(&state, &path).await;

        assert_eq!(renamed.expect("renamed")["name"], "Back yard");
        assert_eq!(stored[0].privacy_masks, masks, "a portal edit keeps them");
        for refused in [cleared, moved, added] {
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|e| e.contains("Privacy masks cannot be changed")),
                "{refused:?}"
            );
        }
        assert_eq!(stored.len(), 1);
    }

    /// The audit log so far, oldest first.
    async fn audit_entries(state: &Arc<RwLock<AppState>>) -> Vec<crate::audit::AuditRecord> {
        let (audit, db) = {
            let st = state.read().await;
            (Arc::clone(&st.audit), Arc::clone(&st.db))
        };
        audit.flush().await;
        let mut entries = crate::audit::store::list(
            &db.lock().unwrap(),
            &crate::audit::store::Filter {
                limit: 200,
                ..Default::default()
            },
        )
        .unwrap();
        entries.reverse();
        entries
    }

    /// A recorder with one portal camera whose watermark choice is `mode`.
    async fn with_camera(
        name: &str,
        mode: nw_core::camera::WatermarkMode,
    ) -> (
        RemoteConfig,
        Arc<RwLock<AppState>>,
        std::path::PathBuf,
        Value,
    ) {
        let (remote, state, path) = remote(name);
        let id = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Yard", "url": "rtsp://cam.invalid/1"}),
            )
            .await
            .expect("camera added")["id"]
            .clone();
        state.write().await.config.cameras[0].watermark = mode;
        (remote, state, path, id)
    }

    /// A portal owner or admin, as the recorder's own device list names them,
    /// changes a camera's watermark choice; the audit log names that portal
    /// user and device.
    #[tokio::test]
    async fn a_portal_owner_or_admin_changes_a_cameras_export_watermark() {
        use nw_core::camera::WatermarkMode;
        let (remote, state, path, id) = with_camera("watermark-admin", WatermarkMode::On).await;
        let logged_before = audit_entries(&state).await.len();
        let admin = actor(DeviceRole::Admin);

        let by_admin = remote
            .execute(
                "camera.update",
                &json!({"id": id, "watermark": "off"}),
                &admin,
            )
            .await;
        let after_admin = state.read().await.config.cameras[0].watermark;
        let by_owner = remote
            .execute(
                "camera.update",
                &json!({"id": id, "watermark": "inherit"}),
                &owner(),
            )
            .await;
        let after_owner = state.read().await.config.cameras[0].watermark;
        let added = remote
            .execute(
                "camera.add",
                &json!({"name": "Gate", "url": "rtsp://cam.invalid/2", "watermark": "on"}),
                &admin,
            )
            .await;
        let stored = state.read().await.config.cameras.clone();
        let entries = audit_entries(&state).await;
        done(&state, &path).await;

        assert!(by_admin.is_ok(), "{by_admin:?}");
        assert_eq!(after_admin, WatermarkMode::Off);
        assert!(by_owner.is_ok(), "{by_owner:?}");
        assert_eq!(after_owner, WatermarkMode::Inherit);
        assert!(added.is_ok(), "{added:?}");
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[1].watermark, WatermarkMode::On);

        let named = format!("portal:{PORTAL_USER_ID}");
        let by_user: Vec<(String, Value)> = entries
            .iter()
            .skip(logged_before)
            .filter(|e| e.actor == named)
            .map(|e| {
                assert_eq!(e.source, format!("cloud:{PORTAL_DEVICE_ID}"));
                assert_eq!(e.result, "ok");
                (
                    e.action.clone(),
                    serde_json::from_str::<Value>(&e.details).unwrap(),
                )
            })
            .collect();
        assert_eq!(by_user.len(), 3, "{by_user:?}");
        assert_eq!(by_user[0].0, "camera_changed");
        assert_eq!(
            by_user[0].1["changed"]["watermark"],
            json!({"old": "on", "new": "off"})
        );
        assert_eq!(by_user[1].0, "camera_changed");
        assert_eq!(
            by_user[1].1["changed"]["watermark"],
            json!({"old": "off", "new": null})
        );
        assert_eq!(by_user[2].0, "camera_added");
        assert_eq!(by_user[2].1["fields"]["watermark"], "on");
    }

    /// Anyone else (a viewer, the recovery key, a reserved kind of key, any
    /// of them with params that name an owner) could otherwise switch the
    /// watermark off for a camera and export it without one. The camera is
    /// left as it was and nothing is logged as changed.
    #[tokio::test]
    async fn only_a_portal_owner_or_admin_changes_a_cameras_export_watermark() {
        use nw_core::camera::WatermarkMode;
        let (remote, state, path, id) = with_camera("watermark-refused", WatermarkMode::On).await;
        let logged_before = audit_entries(&state).await.len();

        let mut refused = Vec::new();
        let requesters = [
            (actor(DeviceRole::Viewer), false),
            (actor(DeviceRole::Viewer), true),
            (recovery_key(), false),
            (recovery_key(), true),
            (device(DeviceKind::Mcp, Some(DeviceRole::Owner)), false),
            (device(DeviceKind::Mcp, Some(DeviceRole::Owner)), true),
        ];
        for (by, forged) in &requesters {
            for (method, params) in [
                ("camera.update", json!({"id": id, "watermark": "off"})),
                ("camera.update", json!({"id": id, "watermark": "inherit"})),
                (
                    "camera.update",
                    json!({"id": id, "name": "Back yard", "watermark": "off"}),
                ),
                (
                    "camera.add",
                    json!({"name": "Gate", "url": "rtsp://cam.invalid/2", "watermark": "off"}),
                ),
            ] {
                let params = if *forged {
                    forged_owner(params)
                } else {
                    params
                };
                refused.push(remote.execute(method, &params, by).await);
            }
        }
        let stored = state.read().await.config.cameras.clone();
        let logged_after = audit_entries(&state).await.len();
        done(&state, &path).await;

        assert_eq!(refused.len(), 24);
        for refusal in &refused {
            assert_eq!(
                refusal.as_ref().unwrap_err(),
                WATERMARK_MANAGERS_ONLY,
                "{refusal:?}"
            );
        }
        assert_eq!(stored.len(), 1, "no camera added");
        assert_eq!(stored[0].watermark, WatermarkMode::On);
        assert_eq!(stored[0].name, "Yard", "a refused edit changes nothing");
        assert_eq!(logged_after, logged_before, "nothing logged as changed");
    }

    /// Editing a camera's other settings from the portal keeps its watermark
    /// choice, whoever asks (a portal that does not know the watermark
    /// leaves it out, or sends it back as it read it).
    #[tokio::test]
    async fn a_portal_edit_of_other_settings_keeps_the_cameras_export_watermark() {
        use nw_core::camera::WatermarkMode;
        for mode in [WatermarkMode::On, WatermarkMode::Off] {
            let (remote, state, path, id) = with_camera("watermark-kept", mode).await;
            let listed = remote.as_owner("camera.list", &json!({})).await.unwrap();
            let as_listed = listed
                .as_array()
                .or_else(|| listed.get("cameras").and_then(Value::as_array))
                .and_then(|cameras| cameras.first())
                .and_then(|camera| camera.get("watermark"))
                .cloned()
                .unwrap_or(Value::Null);
            let requesters = [
                (owner(), false),
                (actor(DeviceRole::Viewer), false),
                (actor(DeviceRole::Viewer), true),
                (recovery_key(), true),
                (actor(DeviceRole::Admin), false),
            ];
            let mut edits = Vec::new();
            for (n, (by, forged)) in requesters.iter().enumerate() {
                let with = |params: Value| {
                    if *forged {
                        forged_owner(params)
                    } else {
                        params
                    }
                };
                edits.push(
                    remote
                        .execute(
                            "camera.update",
                            &with(json!({"id": id, "name": format!("Yard {n}")})),
                            by,
                        )
                        .await,
                );
                edits.push(
                    remote
                        .execute(
                            "camera.update",
                            &with(json!({"id": id, "notes": format!("gate {n}"), "watermark": as_listed})),
                            by,
                        )
                        .await,
                );
            }
            let stored = state.read().await.config.cameras.clone();
            let entries = audit_entries(&state).await;
            done(&state, &path).await;

            for edit in &edits {
                assert!(edit.is_ok(), "{edit:?}");
            }
            assert_eq!(stored[0].name, "Yard 4");
            assert_eq!(stored[0].watermark, mode, "kept as it was");
            assert!(
                !serde_json::to_string(&stored)
                    .unwrap()
                    .contains("_portal_viewer"),
                "who asked is never stored with a camera"
            );
            assert!(
                entries.iter().all(|e| !e.details.contains("\"watermark\"")),
                "{entries:?}"
            );
        }
    }

    /// The recorder's own watermark setting stays on its desktop.
    #[tokio::test]
    async fn the_portal_cannot_change_the_recorders_watermark_setting() {
        let (remote, state, path) = remote("watermark-recorder");
        let by_admin = remote
            .as_owner(
                "config.set",
                &json!({"exports": {"watermark": {"enabled": true}}}),
            )
            .await;
        let enabled = state.read().await.config.exports.watermark.enabled;
        done(&state, &path).await;

        assert_eq!(
            by_admin.unwrap_err(),
            "exports cannot be changed from the web portal"
        );
        assert!(!enabled);
    }

    #[tokio::test]
    async fn the_portal_cannot_change_a_cameras_certificate_trust() {
        let (remote, state, path) = remote("tls");
        let refused_add = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Gate", "url": "rtsps://cam.invalid/1", "tls": {"skip_check": true}}),
            )
            .await;
        let id = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Gate", "url": "rtsps://cam.invalid/1"}),
            )
            .await
            .expect("camera added")["id"]
            .clone();
        let refused_update = remote
            .as_owner(
                "camera.update",
                &json!({"id": id, "tls": {"skip_check": true}}),
            )
            .await;
        let renamed = remote
            .as_owner("camera.update", &json!({"id": id, "name": "Front gate"}))
            .await;
        let mut methods = Vec::new();
        for method in [
            "camera.certificate.status",
            "camera.certificate.reset",
            "camera.certificate.accept",
            // The security check names weak passwords: local admins only.
            "camera.security.report",
            "camera.security.report_all",
            "camera.security.refresh",
        ] {
            methods.push(
                remote
                    .as_owner(method, &json!({"id": id, "sha256": "00".repeat(32)}))
                    .await,
            );
        }
        let stored = state.read().await.config.cameras.clone();
        done(&state, &path).await;

        for refused in [refused_add, refused_update] {
            assert!(refused.unwrap_err().contains("certificate"));
        }
        assert!(renamed.is_ok());
        assert_eq!(stored.len(), 1);
        assert!(!stored[0].tls.skip_check);
        for refused in methods {
            assert!(refused
                .unwrap_err()
                .contains("not allowed from the web portal"));
        }
    }

    #[tokio::test]
    async fn portal_camera_changes_are_audited_as_the_portal_user_and_device() {
        let (remote, state, path) = remote("audited");
        let added = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Gate", "url": "rtsp://cam.invalid/1", "username": "admin", "password_b64": "c2VjcmV0"}),
            )
            .await
            .expect("camera added");
        let id = added["id"].as_str().unwrap().to_owned();
        remote
            .as_owner("camera.remove", &json!({"id": id}))
            .await
            .expect("camera removed");
        let refused = remote.as_owner("audit.list", &json!({})).await;
        let (audit, db) = {
            let st = state.read().await;
            (Arc::clone(&st.audit), Arc::clone(&st.db))
        };
        audit.flush().await;
        let mut entries = crate::audit::store::list(
            &db.lock().unwrap(),
            &crate::audit::store::Filter {
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
        entries.reverse();
        done(&state, &path).await;

        assert_eq!(
            refused.unwrap_err(),
            "this request is not allowed from the web portal"
        );
        let seen: Vec<_> = entries
            .iter()
            .map(|e| {
                (
                    e.actor.as_str(),
                    e.source.as_str(),
                    e.action.as_str(),
                    e.target.as_str(),
                )
            })
            .collect();
        let named = format!("portal:{PORTAL_USER_ID}");
        let from = format!("cloud:{PORTAL_DEVICE_ID}");
        assert_eq!(
            seen,
            [
                (named.as_str(), from.as_str(), "camera_added", "Gate"),
                (named.as_str(), from.as_str(), "camera_removed", "Gate"),
            ]
        );
        let all: String = entries.iter().map(|e| e.details.clone()).collect();
        assert!(!all.contains("c2VjcmV0") && !all.contains("admin"), "{all}");
    }

    #[tokio::test]
    async fn an_update_without_a_password_keeps_it_and_cannot_move_recordings() {
        let (remote, state, path) = remote("update");
        let id = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Gate", "url": "rtsp://cam.invalid/1", "password_b64": "c2VjcmV0"}),
            )
            .await
            .expect("camera added")["id"]
            .clone();
        let renamed = remote
            .as_owner("camera.update", &json!({"id": id, "name": "Front gate"}))
            .await;
        let repath = remote
            .as_owner(
                "camera.update",
                &json!({"id": id, "recording": {"local": {"enabled": true, "storage_path": "/etc", "quota_gb": null}}}),
            )
            .await;
        let stored = state.read().await.config.cameras[0].clone();
        done(&state, &path).await;

        assert_eq!(renamed.expect("renamed")["name"], "Front gate");
        assert_eq!(stored.name, "Front gate");
        assert_eq!(stored.password_b64.as_deref(), Some("c2VjcmV0"));
        assert!(repath.is_err());
        assert_eq!(stored.recording.local.storage_path, None);
    }

    #[tokio::test]
    async fn security_a_new_address_never_takes_the_stored_password_with_it() {
        // Pointing a camera (or its ONVIF service) at another host without
        // entering the credentials again must not send the stored ones there.
        let (remote, state, path) = remote("moved-credentials");
        let id = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Gate", "url": "rtsp://cam.invalid/1", "username": "admin",
                        "password_b64": "c2VjcmV0", "onvif": {"device_url": "http://cam.invalid/onvif/device_service"}}),
            )
            .await
            .expect("camera added")["id"]
            .clone();
        let moved_main = remote
            .as_owner(
                "camera.update",
                &json!({"id": id, "url": "rtsp://attacker.invalid/1"}),
            )
            .await;
        let moved_sub = remote
            .as_owner(
                "camera.update",
                &json!({"id": id, "sub_url": "rtsp://attacker.invalid/2"}),
            )
            .await;
        let moved_onvif = remote
            .as_owner(
                "camera.update",
                &json!({"id": id, "onvif": {"device_url": "http://attacker.invalid/onvif"}}),
            )
            .await;
        let same_host = remote
            .as_owner(
                "camera.update",
                &json!({"id": id, "url": "rtsp://CAM.invalid/2"}),
            )
            .await;
        // Naming a credential key without a new password is not entering
        // it again, nor is a page sending the listed camera back with a
        // changed address.
        let mut named = Vec::new();
        for extra in [
            json!({"username": "admin"}),
            json!({"password_b64": ""}),
            json!({"password": ""}),
            json!({"password": "anything"}),
            json!({"username": null}),
            json!({"password_b64": null}),
        ] {
            let mut request = json!({"id": id, "url": "rtsp://attacker.invalid/1"});
            request
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            named.push(remote.as_owner("camera.update", &request).await);
        }
        let mut listed = remote.as_owner("camera.list", &json!({})).await.unwrap()[0].clone();
        listed["url"] = json!("rtsp://attacker.invalid/1");
        named.push(remote.as_owner("camera.update", &listed).await);
        let retyped = remote
            .as_owner("camera.update",
                &json!({"id": id, "url": "rtsp://new-cam.invalid/1", "username": "admin", "password_b64": "bmV3"}))
            .await;
        let stored = state.read().await.config.cameras[0].clone();
        done(&state, &path).await;

        for refused in [moved_main, moved_sub, moved_onvif]
            .into_iter()
            .chain(named)
        {
            let error = refused.expect_err("a new host without credentials is refused");
            assert!(
                error.contains("enter the camera's username and password again"),
                "{error}"
            );
        }
        assert!(same_host.is_ok(), "{same_host:?}");
        assert!(retyped.is_ok(), "{retyped:?}");
        assert_eq!(stored.url, "rtsp://new-cam.invalid/1");
        assert_eq!(stored.password_b64.as_deref(), Some("bmV3"));
    }

    #[tokio::test]
    async fn security_portal_camera_addresses_are_network_addresses() {
        // Vulnerability checklist R3: a path, a capture device or another
        // scheme made the recorder open it (a file-exists oracle, and its
        // pictures in the portal).
        let (remote, state, path) = remote("network-addresses");
        let mut refused = Vec::new();
        for address in [
            "/etc/hostname",
            "/dev/video0",
            "mfvideo:\\\\?\\usb#vid_046d&pid_0825&mi_00#6&1a2b3c4d&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\\global",
            "MFVIDEO:\\\\?\\usb#vid_046d&pid_0825\\global",
            "file:///etc/hostname",
            "\\\\host\\share\\clip.mp4",
            "C:\\clips\\a.mp4",
            "rtsp://",
            "rtsp:///path",
            "smb://host/share",
            "rtsp://host/a b",
        ] {
            refused.push(
                remote
                    .as_owner("camera.add", &json!({"name": "Odd", "url": address}))
                    .await,
            );
            refused.push(
                remote
                    .as_owner(
                        "camera.add",
                        &json!({"name": "Odd", "url": "rtsp://cam.invalid/1", "streams": [{"id": "x", "url": address}]}),
                    )
                    .await,
            );
        }
        let id = remote
            .as_owner(
                "camera.add",
                &json!({"name": "Gate", "url": "RTSP://cam.invalid/1", "sub_url": "",
                        "onvif": {"device_url": "http://cam.invalid/onvif/device_service"}}),
            )
            .await
            .expect("a network camera is added")["id"]
            .clone();
        for change in [
            json!({"id": id, "sub_url": "/dev/video0"}),
            json!({"id": id, "sub_url": "mfvideo:\\\\?\\usb#vid_046d&pid_0825\\global"}),
            json!({"id": id, "onvif": {"device_url": "file:///etc/hostname"}}),
        ] {
            refused.push(remote.as_owner("camera.update", &change).await);
        }
        let renamed = remote
            .as_owner("camera.update", &json!({"id": id, "name": "Front gate"}))
            .await;
        let cameras = state.read().await.config.cameras.len();
        done(&state, &path).await;

        for outcome in refused {
            let error = outcome.expect_err("a local or odd address is refused");
            assert!(error.contains("network address"), "{error}");
        }
        assert!(renamed.is_ok(), "{renamed:?}");
        assert_eq!(cameras, 1, "only the network camera was added");
    }

    /// The desktop's own listing, with its device paths, is never the
    /// portal's; and until the recorder's setting allows it, the portal's
    /// listing and adding are refused, whoever asks and whatever it sends.
    #[tokio::test]
    async fn security_portal_cannot_list_or_add_usb_cameras_until_the_recorder_allows_it() {
        let (remote, state, path) = usb_remote("usb-off");
        let listing = remote.as_owner("camera.local_devices", &json!({})).await;
        let listed = remote.as_owner("camera.usb.list", &json!({})).await;
        let added = remote
            .as_owner(
                "camera.usb.add",
                &json!({"device_id": "x", "url": "/dev/video98", "add_usb_cameras": true}),
            )
            .await;
        // The setting is the recorder's: no portal request changes it.
        let switched = remote
            .as_owner(
                "config.set",
                &json!({"web_portal": {"add_usb_cameras": true}}),
            )
            .await;
        let offered = remote.as_owner("config.get", &json!({})).await.unwrap();
        let (allowed, cameras) = {
            let st = state.read().await;
            (
                st.config.web_portal.add_usb_cameras,
                st.config.cameras.len(),
            )
        };
        done(&state, &path).await;
        assert!(listing.unwrap_err().contains("not allowed"));
        assert_eq!(listed.unwrap_err(), USB_OFF);
        assert_eq!(added.unwrap_err(), USB_OFF);
        assert!(switched
            .unwrap_err()
            .contains("cannot be changed from the web portal"));
        assert_eq!(
            offered["camera_adding"],
            json!({"find_streams": true, "usb": false})
        );
        assert!(!allowed);
        assert_eq!(cameras, 0);
    }

    /// A recorder with two USB cameras plugged in (no real device).
    fn usb_remote(name: &str) -> (RemoteConfig, Arc<RwLock<AppState>>, std::path::PathBuf) {
        use crate::pipeline::local_cameras::LocalCamera;
        remote_with(name, |rpc, _| {
            rpc.with_local_cameras(vec![
                LocalCamera {
                    name: "Desk Webcam".into(),
                    url: "/dev/video98".into(),
                    api: "v4l2",
                },
                LocalCamera {
                    name: "Bench".into(),
                    url: "/dev/video99".into(),
                    api: "v4l2",
                },
            ])
        })
    }

    /// Allowed on the recorder: an owner or admin sees names and ids, adds
    /// one listed device once, and no answer holds a device path. A viewer,
    /// an assistant and the recovery key get nothing.
    #[tokio::test]
    async fn an_owner_adds_a_listed_usb_camera_once_and_never_sees_its_path() {
        let (remote, state, path) = usb_remote("usb-on");
        state.write().await.config.web_portal.add_usb_cameras = true;
        let mut refused = Vec::new();
        for who in [
            actor(DeviceRole::Viewer),
            device(DeviceKind::Mcp, Some(DeviceRole::Owner)),
            recovery_key(),
        ] {
            for method in ["camera.usb.list", "camera.usb.add"] {
                refused.push(remote.execute_from_portal(method, &json!({}), &who).await);
            }
        }
        let offered = remote.as_owner("config.get", &json!({})).await.unwrap();
        let listed = remote
            .execute_from_portal("camera.usb.list", &json!({}), &actor(DeviceRole::Admin))
            .await
            .expect("listed");
        let id = listed["devices"][0]["device_id"].clone();
        let mut odd = Vec::new();
        for request in [
            json!({}),
            json!({"device_id": "/dev/video98"}),
            json!({"device_id": "Desk Webcam"}),
            json!({"device_id": "0".repeat(32), "url": "/dev/video98"}),
        ] {
            odd.push(remote.as_owner("camera.usb.add", &request).await);
        }
        let request = json!({"device_id": id, "name": " Reception ", "record": false,
            "url": "/etc/passwd", "local_storage_path": "/tmp"});
        // Both at once: one camera, not two on one device.
        let (one, two) = tokio::join!(
            remote.as_owner("camera.usb.add", &request),
            remote.as_owner("camera.usb.add", &request)
        );
        let after = remote
            .as_owner("camera.usb.list", &json!({}))
            .await
            .unwrap();
        let shown = remote.as_owner("camera.list", &json!({})).await.unwrap();
        // Renamed from the portal, its address sent back as it was shown.
        let renamed = remote
            .as_owner(
                "camera.update",
                &json!({"id": shown[0]["id"], "name": "Front desk", "url": "", "sub_url": null}),
            )
            .await;
        let saved = state.read().await.config.cameras.clone();
        done(&state, &path).await;

        for answer in refused {
            assert!(answer.is_err(), "{answer:?}");
        }
        assert_eq!(offered["camera_adding"]["usb"], true);
        for answer in odd {
            assert_eq!(answer.unwrap_err(), USB_GONE);
        }
        let mut added = [one, two];
        added.sort_by_key(Result::is_err);
        let [added, again] = added;
        let added = added.expect("added");
        assert_eq!(
            again.unwrap_err(),
            "That USB camera is already on this recorder."
        );
        assert_eq!(added["name"], "Reception");
        assert_eq!(added["usb"], true);
        assert_eq!(after["devices"][0]["added"], true);
        assert_eq!(after["devices"][0]["device_id"], id, "the same id again");
        assert_eq!(after["devices"][1]["added"], false);
        assert!(renamed.is_ok(), "{renamed:?}");
        for answer in [&listed, &added, &after, &shown, &renamed.unwrap()] {
            assert!(!answer.to_string().contains("/dev/"), "{answer}");
        }
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "Front desk");
        assert_eq!(saved[0].url, "/dev/video98", "still the same device");
        assert!(!saved[0].recording.local.enabled);
    }

    #[test]
    fn a_usb_camera_added_from_the_portal_records_unless_told_otherwise() {
        let device = json!({"name": "Desk Webcam", "url": "/dev/video98", "camera_id": null});
        let made = |params: Value| usb_camera(&device, params.as_object().unwrap());
        let plain = made(json!({}));
        assert_eq!(plain["name"], "Desk Webcam");
        assert_eq!(plain["recording"]["local"]["enabled"], true);
        let long = made(json!({"name": "x".repeat(90), "record": false}));
        assert_eq!(long["name"].as_str().unwrap().len(), 64);
        assert_eq!(long["recording"]["local"]["enabled"], false);
    }

    /// A USB camera's address goes out empty wherever it is kept, on Windows
    /// too; network cameras and a name that looks like a path stay.
    #[test]
    fn device_paths_are_hidden_and_network_addresses_are_not() {
        let windows = crate::pipeline::capture::tests::mf_address();
        let shown = redact(
            json!({"name": "/dev/video1 desk", "url": windows, "sub_url": null,
            "streams": [{"id": "1", "url": windows}]}),
        );
        assert_eq!(shown["url"], "");
        assert_eq!(shown["streams"][0]["url"], "");
        assert_eq!(shown["name"], "/dev/video1 desk");
        assert_eq!(shown["usb"], true);
        let network = redact(json!({"name": "Gate", "url": "rtsp://cam.invalid/main"}));
        assert_eq!(network["url"], "rtsp://cam.invalid/main");
        assert!(network.get("usb").is_none());
    }

    #[tokio::test]
    async fn security_portal_redacts_embedded_credentials_and_keeps_them_on_round_trip_updates() {
        use nw_core::camera::{CameraConfig, CameraStream};
        let (remote, state, path) = remote("embedded-passwords");
        let mut camera = CameraConfig::new("Gate", "rtsp://main-user:main-secret@cam.invalid/main");
        camera.id = "embedded".into();
        camera.sub_url = Some("rtsp://sub-user:sub-secret@cam.invalid/sub".into());
        camera.streams.push(CameraStream {
            id: "1".into(),
            name: "Main".into(),
            url: "rtsp://stream-user:stream-secret@cam.invalid/stream".into(),
            width: None,
            height: None,
        });
        state.write().await.config.cameras.push(camera.clone());
        let shown = remote.as_owner("camera.list", &json!({})).await.unwrap()[0].clone();
        assert_eq!(shown["has_password"], true);
        assert_eq!(shown["url"], "rtsp://cam.invalid/main");
        assert_eq!(shown["sub_url"], "rtsp://cam.invalid/sub");
        assert_eq!(shown["streams"][0]["url"], "rtsp://cam.invalid/stream");
        assert!(!shown.to_string().contains("secret"));
        let mut update = shown;
        update["name"] = json!("Renamed gate");
        let updated = remote.as_owner("camera.update", &update).await.unwrap();
        assert!(!updated.to_string().contains("secret"));
        assert_eq!(updated["has_password"], true);
        let stored = state.read().await.config.cameras[0].clone();
        assert_eq!(stored.url, camera.url);
        assert_eq!(stored.sub_url, camera.sub_url);
        assert_eq!(stored.streams, camera.streams);
        assert_eq!(stored.name, "Renamed gate");
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn security_portal_hides_credential_parameters_and_keeps_them_on_round_trip_updates() {
        use nw_core::camera::{CameraConfig, CameraStream};
        let (remote, state, path) = remote("query-secrets");
        let mut camera = CameraConfig::new(
            "Gate",
            "rtsp://cam.invalid/main?channel=1;token=main-secret&token=second-secret",
        );
        camera.id = "query".into();
        camera.sub_url = Some("rtsp://cam.invalid/sub?subtype=1&PWD=sub-secret".into());
        camera.streams.push(CameraStream {
            id: "1".into(),
            name: "Main".into(),
            url: "rtsp://cam.invalid/stream?stream=main&access_token=stream-secret".into(),
            width: None,
            height: None,
        });
        state.write().await.config.cameras.push(camera.clone());
        let shown = remote.as_owner("camera.list", &json!({})).await.unwrap()[0].clone();
        assert!(!shown.to_string().contains("secret"), "{shown}");
        assert_eq!(shown["has_password"], true);
        assert_eq!(
            shown["url"],
            "rtsp://cam.invalid/main?channel=1;token=REDACTED&token=REDACTED"
        );
        assert_eq!(
            shown["sub_url"],
            "rtsp://cam.invalid/sub?subtype=1&PWD=REDACTED"
        );
        assert_eq!(
            shown["streams"][0]["url"],
            "rtsp://cam.invalid/stream?stream=main&access_token=REDACTED"
        );

        let mut update = shown.clone();
        update["name"] = json!("Renamed gate");
        let updated = remote.as_owner("camera.update", &update).await.unwrap();
        assert!(!updated.to_string().contains("secret"), "{updated}");
        assert_eq!(updated["has_password"], true);
        let stored = state.read().await.config.cameras[0].clone();
        assert_eq!(stored.name, "Renamed gate");
        assert_eq!(stored.url, camera.url);
        assert_eq!(stored.sub_url, camera.sub_url);
        assert_eq!(stored.streams, camera.streams);

        // A new camera copied from the reply has no saved values of its own.
        let copied = json!({"name":"Copy", "url":shown["url"]});
        assert_eq!(
            remote.as_owner("camera.add", &copied).await,
            Err(crate::camera_credentials::HIDDEN_VALUE_NOT_SAVED.to_owned())
        );
        assert_eq!(state.read().await.config.cameras.len(), 1);

        // Another path of the same camera keeps the hidden value; another
        // host never gets it.
        update["url"] = json!("rtsp://cam.invalid/live?token=REDACTED;channel=2&token=REDACTED");
        assert!(remote.as_owner("camera.update", &update).await.is_ok());
        assert_eq!(
            state.read().await.config.cameras[0].url,
            "rtsp://cam.invalid/live?token=main-secret;channel=2&token=second-secret"
        );
        update["url"] = json!("rtsp://elsewhere.invalid/live?token=REDACTED");
        assert_eq!(
            remote.as_owner("camera.update", &update).await,
            Err(crate::camera_credentials::HIDDEN_VALUE_NOT_SAVED.to_owned())
        );
        assert_eq!(
            state.read().await.config.cameras[0].url,
            "rtsp://cam.invalid/live?token=main-secret;channel=2&token=second-secret"
        );
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn partial_recording_policy_updates_preserve_local_destination_and_validate_windows() {
        let (remote, state, path) = remote("policy-preservation");
        let added = remote
            .as_owner(
                "camera.add",
                &json!({"name":"Gate", "url":"rtsp://cam.invalid/1"}),
            )
            .await
            .unwrap();
        let id = added["id"].clone();
        state.write().await.config.cameras[0]
            .recording
            .local
            .storage_path = Some("/local-only".into());
        let changed = remote
            .execute_from_portal(
                "camera.update",
                &json!({"id":id,"recording":{"mode":"events","event_pre_sec":12}}),
                &owner(),
            )
            .await;
        assert!(changed.is_ok(), "{changed:?}");
        let stored = state.read().await.config.cameras[0].recording.clone();
        assert_eq!(stored.local.storage_path.as_deref(), Some("/local-only"));
        assert_eq!(stored.event_pre_sec, 12);
        let listed = remote.as_owner("camera.list", &json!({})).await.unwrap();
        assert_eq!(
            listed[0]["recording_policy_status"]["active_mode"],
            "events"
        );
        assert_eq!(
            listed[0]["recording_policy_status"]["cleanup_active"],
            false
        );
        let invalid = remote.execute_from_portal("camera.update",&json!({"id":id,"recording":{"weekly_rules":[{"days":[0],"start":"24:00","end":"08:00","mode":"off"}]}}),&owner()).await;
        assert!(invalid.is_err());
        assert_eq!(state.read().await.config.cameras[0].recording, stored);
        done(&state, &path).await;
    }

    #[tokio::test]
    async fn settings_change_within_bounds_but_never_by_path_or_outside_the_allowlist() {
        let (remote, state, path) = remote("settings");
        let changed = remote
            .as_owner("config.set", &json!({"recording": {"segment_minutes": 5}}))
            .await;
        let by_path = remote
            .as_owner(
                "config.set",
                &json!({"recording": {"storage_path": "/etc"}}),
            )
            .await;
        let debug = remote
            .as_owner("config.set", &json!({"debug": {"gst_log": "trace"}}))
            .await;
        let unlink = remote.as_owner("cloud.unlink", &json!({})).await;
        let playback = remote.as_owner("playback.open", &json!({})).await;
        let folder = std::env::temp_dir();
        let by_folder = remote
            .as_owner(
                "storage.use_folder",
                &json!({"path": folder.to_string_lossy()}),
            )
            .await;
        let config = state.read().await.config.clone();
        done(&state, &path).await;

        assert!(changed.is_ok());
        assert_eq!(config.recording.segment_minutes, 5);
        assert!(by_path.is_err() && debug.is_err() && unlink.is_err() && playback.is_err());
        assert!(by_folder
            .unwrap_err()
            .contains("not allowed from the web portal"));
        assert_ne!(config.recording.storage_path, "/etc");
        assert_eq!(config.debug.gst_log, "warn");
    }

    /// More recording drives (`recording::pool`): the portal adds one from
    /// the recorder's own scan and takes one in use off the list; it never
    /// sends a folder.
    #[tokio::test]
    async fn recording_drives_are_never_added_by_path_from_the_portal() {
        let (remote, state, path) = remote("drives");
        let folder = std::env::temp_dir();
        let folder = folder.to_string_lossy();
        let by_setting = remote
            .as_owner(
                "config.set",
                &json!({"recording": {"extra_storage_paths": [folder]}}),
            )
            .await;
        let by_folder = remote
            .as_owner("storage.add_folder", &json!({"path": folder}))
            .await;
        // A path beside the drive is dropped; one that is no drive is refused.
        let by_mount = remote
            .as_owner(
                "storage.add",
                &json!({"mount_point": "/no/such/drive", "path": folder}),
            )
            .await;
        let unknown = remote
            .as_owner("storage.remove", &json!({"path": folder}))
            .await;
        let config = state.read().await.config.clone();
        done(&state, &path).await;
        assert!(by_setting
            .unwrap_err()
            .contains("cannot be changed from the web portal"));
        assert!(by_folder
            .unwrap_err()
            .contains("not allowed from the web portal"));
        assert!(by_mount.unwrap_err().contains("not available"));
        assert!(unknown.unwrap_err().contains("is not a recording drive"));
        assert!(config.recording.extra_storage_paths.is_empty());
    }

    /// The failover folder (`recording::failover`) is a path on the recorder:
    /// the portal sees it in the settings and cannot change it.
    #[tokio::test]
    async fn the_failover_folder_is_shown_to_the_portal_and_never_set_by_it() {
        let (remote, state, path) = remote("failover");
        state.write().await.config.recording.failover_path = Some("/srv/spare".into());
        let shown = remote.as_owner("config.get", &json!({})).await;
        let set = remote
            .as_owner(
                "config.set",
                &json!({"recording": {"failover_path": "/etc"}}),
            )
            .await;
        let off = remote
            .as_owner("config.set", &json!({"recording": {"failover_path": ""}}))
            .await;
        let config = state.read().await.config.clone();
        done(&state, &path).await;
        assert_eq!(
            shown.unwrap()["recording"]["failover_path"],
            json!("/srv/spare")
        );
        assert!(set
            .unwrap_err()
            .contains("cannot be changed from the web portal"));
        assert!(off.is_err());
        assert_eq!(
            config.recording.failover_path.as_deref(),
            Some("/srv/spare")
        );
    }

    #[tokio::test]
    async fn the_portal_cannot_hand_over_a_cloud_key() {
        let (remote, state, path) = remote("portal-key-handover");
        let mut refused = Vec::new();
        for step in ["query", "prove", "key"] {
            refused.push(
                remote
                    .execute_from_portal(
                        "cloud.key_handover",
                        &json!({"step": step, "id": "0123456789abcdef0123456789abcdef"}),
                        &owner(),
                    )
                    .await,
            );
        }
        done(&state, &path).await;
        assert!(refused.iter().all(Result::is_err), "{refused:?}");
    }

    #[tokio::test]
    async fn ptz_reaches_a_desktop_recorder_with_only_its_own_fields() {
        let (remote, state, path) = remote("portal-ptz");
        // Unknown PTZ methods and hidden fields never reach the camera code.
        let unknown = remote
            .execute_from_portal("ptz.reboot", &json!({"camera_id":"a"}), &owner())
            .await;
        // A desktop recorder takes PTZ (camera operation, not configuration);
        // the camera does not exist here, so the core answers, not the relay.
        let missing = remote
            .execute_from_portal(
                "ptz.move",
                &json!({"camera_id":"nope","pan":0.5,"client_id":"web-tab1","url":"rtsp://x"}),
                &owner(),
            )
            .await;
        let bad_owner = remote
            .execute_from_portal(
                "ptz.move",
                &json!({"camera_id":"nope","pan":0.5,"client_id":"local"}),
                &owner(),
            )
            .await;
        done(&state, &path).await;

        assert!(unknown.unwrap_err().contains("not allowed"));
        assert_eq!(missing.unwrap_err(), "Camera not found");
        assert!(bad_owner.unwrap_err().contains("client"));
    }

    #[tokio::test]
    async fn talk_probe_reaches_a_desktop_recorder_and_nothing_else_of_talk_does() {
        let (remote, state, path) = remote("portal-talk");
        // The camera does not exist here, so the core answers, not the relay.
        let missing = remote
            .execute_from_portal(
                "talk.probe",
                &json!({"camera_id":"nope","url":"rtsp://x"}),
                &owner(),
            )
            .await;
        // Sound goes through the live view room; the relay cannot start it.
        let start = remote
            .execute_from_portal(
                "talk.start",
                &json!({"camera_id":"nope","client_id":"web-1","source":"tone"}),
                &owner(),
            )
            .await;
        done(&state, &path).await;

        assert_eq!(missing.unwrap_err(), "Camera not found");
        assert!(start.unwrap_err().contains("not allowed"));
    }

    #[test]
    fn ptz_requests_keep_only_movement_and_preset_fields() {
        let request = ptz_params(
            "ptz.save_preset",
            json!({"camera_id":"a","name":"Gate","token":"p1","client_id":"web-1",
                   "pan":0.2,"password_b64":"x","force":true})
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            Value::Object(request),
            json!({"camera_id":"a","name":"Gate","token":"p1","client_id":"web-1"})
        );
        let stop = ptz_params(
            "ptz.stop",
            json!({"camera_id":"a","force":true,"client_id":"web-1"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert!(
            stop.get("force").is_none(),
            "the portal cannot break another viewer's control"
        );
        let held = ptz_params(
            "ptz.move",
            json!({"camera_id":"a","client_id":"web-1","pan":0.5,"lease_ms":2500})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(held["lease_ms"], 2500);
        let step = ptz_params(
            "ptz.relative",
            json!({"camera_id":"a","client_id":"web-1","pan":0.1,"lease_ms":2500})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert!(step.get("lease_ms").is_none());
    }

    #[test]
    fn dense_history_keeps_full_pages_and_score_cursors_within_the_relay_limit() {
        let zones: Vec<String> = (0..12)
            .map(|i| format!("{i}{}", "\u{1}".repeat(60)))
            .collect();
        let events: Vec<Value> = (0..200).map(|id| {
            let mut event = json!({"id": id, "camera_id": "c".repeat(36), "kind": "object", "source": "plugin",
                "start_ms": id, "end_ms": null, "score": 0.7, "acknowledged": false,
                "plugin": {"id": "p".repeat(64), "name": "界".repeat(64)},
                "topic": "p".repeat(64), "detail": "\u{1}".repeat(100), "zones": zones});
            trim_event(&mut event);
            event
        }).collect();
        assert!(json!(events).to_string().len() > EVENT_REPLY_BYTES);
        let mut answer = json!({"events": events, "boot": "b", "seq": 42});
        bound_event_list(&mut answer);
        assert!(answer.to_string().len() <= EVENT_REPLY_BYTES);
        assert_eq!(answer["events"].as_array().unwrap().len(), 200);
        assert_eq!(answer["events"][199]["id"], 199);
        assert_eq!(answer["events"][199]["score"], 0.7);
        // A ninth (or later) zone must still make it into a matching notice.
        let wanted = json!([zones[11]]);
        let mut notice = json!({"id": 1, "zones": zones, "score": 0.0});
        trim_event_for_zones(&mut notice, Some(&wanted));
        assert_eq!(notice["zones"][0], wanted[0]);
        assert_eq!(notice["zones"].as_array().unwrap().len(), 8);
        assert_eq!(notice["score"], 0.0);
        for score in [
            json!(null),
            json!(f64::NAN),
            json!(f64::INFINITY),
            json!(-0.1),
            json!(1.1),
        ] {
            let mut row = json!({"score": score, "zones": null});
            trim_event(&mut row);
            assert!(row.get("score").is_none() && row.get("zones").is_none());
        }
    }

    #[test]
    fn dense_live_notices_keep_the_matching_zone_and_resume_at_the_last_sent_cursor() {
        let zones: Vec<String> = (0..12)
            .map(|i| format!("{i}{}", "\u{1}".repeat(60)))
            .collect();
        let notices: Vec<Value> = (1..=200)
            .map(|seq| {
                json!({"seq": seq, "phase": "update",
            "event": {"id": seq, "kind": "motion", "zones": zones, "score": 0.8}})
            })
            .collect();
        let wanted = json!([zones[11]]);
        let mut answer = json!({"boot": "b", "seq": 200, "reset": false, "notices": notices});
        bound_event_notices(&mut answer, Some(&wanted));
        assert!(answer.to_string().len() <= EVENT_REPLY_BYTES);
        let notices = answer["notices"].as_array().unwrap();
        assert!(!notices.is_empty() && notices.len() < 200);
        assert_eq!(answer["seq"], notices.last().unwrap()["seq"]);
        assert!(notices
            .iter()
            .all(|notice| notice["event"]["zones"][0] == wanted[0]));
    }

    #[test]
    fn large_source_catalogues_keep_existing_capabilities_within_the_relay_limit() {
        let mut cameras = Map::new();
        for id in 0..16 {
            cameras.insert(
                id.to_string(),
                json!({
                    "onvif": ["motion"], "plugins": [{"id": "motion", "name": "Motion"}],
                    "objects": vec!["\u{1}".repeat(64); 64],
                    "zones": vec![json!({"id": "z", "name": "界".repeat(128)}); 64]
                }),
            );
        }
        let mut answer = json!({"cameras": cameras, "list_filters": ["zones", "objects"]});
        assert!(answer.to_string().len() > EVENT_REPLY_BYTES);
        bound_event_sources(&mut answer);
        assert!(answer.to_string().len() <= EVENT_REPLY_BYTES);
        assert_eq!(answer["cameras"].as_object().unwrap().len(), 16);
        assert_eq!(answer["cameras"]["0"]["plugins"][0]["id"], "motion");
        assert_eq!(answer["list_filters"], json!(["zones", "objects"]));
    }

    #[test]
    fn event_lists_say_whether_a_picture_exists_but_never_where() {
        let mut event = json!({"id":4,"kind":"motion","start_ms":1,"thumbnail":"4.jpg"});
        trim_event(&mut event);
        assert_eq!(event["has_image"], true);
        assert!(event.get("thumbnail").is_none());
        let mut plain = json!({"id":5,"kind":"disk_low","start_ms":1});
        trim_event(&mut plain);
        assert!(plain.get("has_image").is_none());
    }

    #[tokio::test]
    async fn event_settings_are_readable_and_bounded_from_the_portal() {
        let (remote, state, path) = remote("event-settings");
        let read = remote.as_owner("config.get", &json!({})).await.unwrap();
        let changed = remote
            .as_owner(
                "config.set",
                &json!({"events": {"retention_days": 14, "push_port": 0}}),
            )
            .await;
        let hidden = remote
            .as_owner(
                "config.set",
                &json!({"events": {"listen_address": "0.0.0.0"}}),
            )
            .await;
        let low_port = remote
            .as_owner("config.set", &json!({"events": {"push_port": 22}}))
            .await;
        let events = state.read().await.config.events.clone();
        done(&state, &path).await;

        assert_eq!(read["events"]["retention_days"], 30);
        assert_eq!(read["events"]["push_port"], 7681);
        assert!(changed.is_ok(), "{changed:?}");
        assert!(hidden.is_err() && low_port.is_err());
        assert_eq!((events.retention_days, events.push_port), (14, 0));
    }

    /// The settings the portal reads, as the portal owner's browser.
    async fn portal_settings(remote: &RemoteConfig) -> Value {
        remote
            .execute_from_portal("config.get", &json!({}), &owner())
            .await
            .expect("config.get from the portal")
    }

    /// A time zone change from the portal owner's browser.
    async fn portal_timezone(remote: &RemoteConfig, timezone: Value) -> Outcome {
        remote
            .execute_from_portal("config.set", &json!({ "timezone": timezone }), &owner())
            .await
    }

    /// A change to `events` from the portal owner's browser.
    async fn portal_events(remote: &RemoteConfig, events: Value, by: &PortalActor) -> Outcome {
        remote
            .execute_from_portal("config.set", &json!({ "events": events }), by)
            .await
    }

    /// The event picture choices are read and saved from the portal like
    /// event history and the port: each save changes only what it sends, a
    /// viewer cannot change them, and no other event field is reachable.
    #[tokio::test]
    async fn the_portal_reads_and_saves_the_event_picture_choices_on_their_own() {
        let (remote, state, path) = remote("event-pictures");
        let events = || async { state.read().await.config.events.clone() };
        let before = portal_settings(&remote).await;
        let pictures = portal_events(
            &remote,
            json!({"draw_box": true, "crop_to_object": true}),
            &owner(),
        )
        .await;
        let after_pictures = events().await;
        let read_back = portal_settings(&remote).await;
        // What the event settings form sends: retention and the port alone.
        let retention = portal_events(
            &remote,
            json!({"retention_days": 90, "push_port": 0}),
            &owner(),
        )
        .await;
        let after_retention = events().await;
        let crop_off = portal_events(&remote, json!({"crop_to_object": false}), &owner()).await;
        let after_crop = events().await;
        let viewer = portal_events(
            &remote,
            json!({"draw_box": false}),
            &actor(DeviceRole::Viewer),
        )
        .await;
        let unknown = portal_events(
            &remote,
            json!({"draw_box": false, "picture_quality": 90}),
            &owner(),
        )
        .await;
        let malformed = portal_events(&remote, json!({"draw_box": "yes"}), &owner()).await;
        let after_refusals = events().await;
        done(&state, &path).await;

        assert_eq!(before["events"]["draw_box"], false, "{before}");
        assert_eq!(before["events"]["crop_to_object"], false, "{before}");
        assert!(pictures.is_ok(), "{pictures:?}");
        assert!(after_pictures.draw_box && after_pictures.crop_to_object);
        assert_eq!(
            (after_pictures.retention_days, after_pictures.push_port),
            (30, 7681),
            "event history and the port stay"
        );
        assert_eq!(read_back["events"]["draw_box"], true, "{read_back}");
        assert_eq!(read_back["events"]["crop_to_object"], true, "{read_back}");
        assert!(retention.is_ok(), "{retention:?}");
        assert_eq!(
            (after_retention.retention_days, after_retention.push_port),
            (90, 0)
        );
        assert!(
            after_retention.draw_box && after_retention.crop_to_object,
            "saving retention and the port keeps the picture choices"
        );
        assert!(crop_off.is_ok(), "{crop_off:?}");
        assert!(after_crop.draw_box && !after_crop.crop_to_object);
        assert_eq!(after_crop.retention_days, 90);
        assert!(viewer.is_err(), "{viewer:?}");
        let unknown = unknown.unwrap_err();
        assert!(
            unknown.contains("picture_quality cannot be changed from the web portal"),
            "{unknown}"
        );
        let malformed = malformed.unwrap_err();
        assert!(malformed.contains("true or false"), "{malformed}");
        assert!(
            after_refusals.draw_box && !after_refusals.crop_to_object,
            "nothing changed by a refused request"
        );
        assert_eq!(
            (after_refusals.retention_days, after_refusals.push_port),
            (90, 0)
        );
    }

    #[tokio::test]
    async fn the_portal_reads_the_recorders_time_zone_as_the_core_reports_it() {
        let _zone = crate::local_time::testing::change().await;
        let (remote, state, path) = remote("timezone-read");
        let unset = portal_settings(&remote).await;
        let set = portal_timezone(&remote, json!("Asia/Tokyo")).await;
        let chosen = portal_settings(&remote).await;
        let core = remote
            .call("config.get", json!({}), &owner())
            .await
            .expect("core config.get");
        done(&state, &path).await;

        assert_eq!(unset["timezone"], "", "not set: {unset}");
        let system = unset["timezone_effective"]
            .as_object()
            .expect("timezone_effective is an object");
        let mut keys: Vec<_> = system.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["abbreviation", "name", "source", "utc_offset_minutes"],
            "{unset}"
        );
        assert!(system["name"].is_string() || system["name"].is_null());
        assert!(["system", "tz", "utc"].contains(&system["source"].as_str().unwrap_or_default()));
        assert!(system["utc_offset_minutes"].is_i64());
        assert!(system["abbreviation"].is_string());

        assert!(set.is_ok(), "{set:?}");
        assert_eq!(chosen["timezone"], "Asia/Tokyo");
        assert_eq!(
            chosen["timezone_effective"],
            json!({
                "name": "Asia/Tokyo",
                "source": "setting",
                "utc_offset_minutes": 540,
                "abbreviation": "JST",
            })
        );
        // Exactly what the core says, beside the settings the portal had.
        assert_eq!(chosen["timezone"], core["timezone"]);
        assert_eq!(chosen["timezone_effective"], core["timezone_effective"]);
        for key in ["site_name", "recording", "events", "headless"] {
            assert!(chosen.get(key).is_some(), "{key}: {chosen}");
        }
    }

    #[tokio::test]
    async fn the_portal_sets_and_clears_the_recorders_time_zone() {
        let _zone = crate::local_time::testing::change().await;
        let (remote, state, path) = remote("timezone-set");
        let logged_before = audit_entries(&state).await.len();
        let mut seen = Vec::new();
        for (sent, kept) in [
            (json!("Asia/Tokyo"), "Asia/Tokyo"),
            // The core keeps the canonical name.
            (json!("  america/new_york "), "America/New_York"),
            (json!(""), ""),
            (json!("Europe/Berlin"), "Europe/Berlin"),
            (json!(null), ""),
        ] {
            let outcome = portal_timezone(&remote, sent.clone()).await;
            let settings = portal_settings(&remote).await;
            let stored = state.read().await.config.timezone.clone();
            seen.push((sent, kept, outcome, settings, stored));
        }
        // Leaving the key out leaves the zone alone.
        portal_timezone(&remote, json!("Asia/Kolkata"))
            .await
            .expect("set");
        let other = remote
            .execute_from_portal("config.set", &json!({"site_name": "Depot"}), &owner())
            .await;
        let after_other = state.read().await.config.clone();
        let setting_after_other = crate::local_time::zone_setting();
        let entries = audit_entries(&state).await;
        done(&state, &path).await;

        for (sent, kept, outcome, settings, stored) in seen {
            assert!(outcome.is_ok(), "{sent}: {outcome:?}");
            assert_eq!(settings["timezone"], kept, "{sent}");
            if kept.is_empty() {
                assert_ne!(
                    settings["timezone_effective"]["source"], "setting",
                    "{sent}"
                );
                assert_eq!(stored, None, "{sent}");
            } else {
                assert_eq!(settings["timezone_effective"]["name"], kept, "{sent}");
                assert_eq!(settings["timezone_effective"]["source"], "setting");
                assert_eq!(stored.as_deref(), Some(kept), "{sent}");
            }
        }
        assert!(other.is_ok(), "{other:?}");
        assert_eq!(after_other.site_name, "Depot");
        assert_eq!(after_other.timezone.as_deref(), Some("Asia/Kolkata"));
        assert_eq!(setting_after_other.as_deref(), Some("Asia/Kolkata"));
        // Each change is audited as the portal user and device.
        let changes: Vec<_> = entries[logged_before..]
            .iter()
            .filter(|entry| entry.action == "setting_changed" && entry.target == "timezone")
            .collect();
        assert_eq!(changes.len(), 6, "{changes:?}");
        let named = format!("portal:{PORTAL_USER_ID}");
        let from = format!("cloud:{PORTAL_DEVICE_ID}");
        assert!(changes
            .iter()
            .all(|entry| entry.result == "ok" && entry.actor == named && entry.source == from));
        assert_eq!(changes[0].details, r#"{"new":"Asia/Tokyo","old":null}"#);
    }

    #[tokio::test]
    async fn the_portal_cannot_set_a_time_zone_the_recorder_refuses() {
        let _zone = crate::local_time::testing::change().await;
        let (remote, state, path) = remote("timezone-refused");
        portal_timezone(&remote, json!("Asia/Tokyo"))
            .await
            .expect("set");
        let before = state.read().await.config.clone();
        let saved = std::fs::read_to_string(&path).unwrap_or_default();
        let logged_before = audit_entries(&state).await.len();
        let too_long = format!("Europe/{}", "x".repeat(70));
        let mut refused = Vec::new();
        for (bad, says) in [
            (json!("Mars/Base"), "not a known time zone"),
            (json!("+09:00"), "UTC offset"),
            (json!("UTC+9"), "UTC offset"),
            (json!("EST5EDT"), "POSIX TZ rule"),
            (json!("   "), "blank"),
            (json!(too_long), "longer than 64"),
            (json!(9), "must be a name"),
            (json!(true), "must be a name"),
            (json!(["Asia/Tokyo"]), "must be a name"),
            (json!({"name": "Asia/Tokyo"}), "must be a name"),
        ] {
            // Alone, and beside a valid change that must not happen either.
            for params in [
                json!({ "timezone": bad.clone() }),
                json!({ "site_name": "Changed", "timezone": bad.clone() }),
                json!({ "timezone": bad.clone(), "recording": {"segment_minutes": 7} }),
            ] {
                let outcome = remote
                    .execute_from_portal("config.set", &params, &owner())
                    .await;
                refused.push((params, says, outcome));
            }
        }
        let after = state.read().await.config.clone();
        let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
        let setting = crate::local_time::zone_setting();
        let logged_after = audit_entries(&state).await.len();
        done(&state, &path).await;

        for (params, says, outcome) in refused {
            let message = outcome.expect_err("refused");
            assert!(message.contains(says), "{params}: {message}");
        }
        // The core's own message, word for word.
        assert_eq!(
            check_timezone(&json!("+09:00")).unwrap_err(),
            crate::local_time::validate("+09:00")
                .unwrap_err()
                .to_string()
        );
        assert_eq!(after.timezone.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(after.site_name, before.site_name);
        assert_eq!(
            after.recording.segment_minutes,
            before.recording.segment_minutes
        );
        assert_eq!(setting.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(on_disk, saved, "nothing saved");
        assert_eq!(logged_after, logged_before, "refused before the core");
    }

    #[tokio::test]
    async fn a_portal_viewer_can_neither_read_nor_set_the_time_zone() {
        let _zone = crate::local_time::testing::change().await;
        let (remote, state, path) = remote("timezone-viewer");
        let logged_before = audit_entries(&state).await.len();
        let viewer = actor(DeviceRole::Viewer);
        let read = remote
            .execute_from_portal("config.get", &json!({}), &viewer)
            .await;
        let mut set = Vec::new();
        for timezone in [json!("Asia/Tokyo"), json!(""), json!(null)] {
            set.push(
                remote
                    .execute_from_portal("config.set", &json!({ "timezone": timezone }), &viewer)
                    .await,
            );
        }
        let stored = state.read().await.config.timezone.clone();
        let setting = crate::local_time::zone_setting();
        let logged_after = audit_entries(&state).await.len();
        done(&state, &path).await;

        assert_eq!(read.err().as_deref(), Some(ROLE_NOT_ALLOWED));
        for outcome in set {
            assert_eq!(outcome.err().as_deref(), Some(ROLE_NOT_ALLOWED));
        }
        assert_eq!(stored, None);
        assert_eq!(setting, None);
        assert_eq!(logged_after, logged_before, "nothing logged as changed");
    }

    #[tokio::test]
    async fn other_unknown_settings_are_still_refused_beside_the_time_zone() {
        let _zone = crate::local_time::testing::change().await;
        let (remote, state, path) = remote("timezone-unknown-keys");
        let mut refused = Vec::new();
        for params in [
            json!({"timezone_effective": {"name": "Asia/Tokyo"}}),
            json!({"timezone": "Asia/Tokyo", "debug": {"gst_log": "trace"}}),
            json!({"tz": "Asia/Tokyo"}),
            json!({"timezone": "Asia/Tokyo", "wall": {"rows": 3}}),
        ] {
            refused.push((
                params.clone(),
                remote
                    .execute_from_portal("config.set", &params, &owner())
                    .await,
            ));
        }
        let config = state.read().await.config.clone();
        let setting = crate::local_time::zone_setting();
        done(&state, &path).await;

        for (params, outcome) in refused {
            let message = outcome.expect_err("refused");
            assert!(
                message.contains("cannot be changed from the web portal"),
                "{params}: {message}"
            );
        }
        assert_eq!(config.timezone, None);
        assert_eq!(setting, None);
        assert_eq!(config.debug.gst_log, "warn");
    }

    #[test]
    fn passwords_are_replaced_by_a_flag() {
        let shown = redact(json!({"id": "a", "password_b64": "c2VjcmV0"}));
        assert_eq!(shown, json!({"id": "a", "has_password": true}));
        let none = redact(json!({"id": "a", "password_b64": null}));
        assert_eq!(none, json!({"id": "a", "has_password": false}));
    }

    #[test]
    fn only_bounded_recording_settings_can_be_changed() {
        assert!(check_recording_settings(
            &json!({"segment_minutes": 5, "pre_buffer_sec": 0, "local_all_cameras": true, "disk_threshold_percent": 80})
        )
        .is_ok());
        for bad in [
            json!({"segment_minutes": 0}),
            json!({"pre_buffer_sec": 61}),
            json!({"local_all_cameras": "yes"}),
            json!({"disk_threshold_percent": 100}),
            json!({"storage_path": "/etc"}),
            json!({"gst_log": "debug"}),
            json!("not an object"),
        ] {
            assert!(check_recording_settings(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn camera_ids_are_plain_identifiers() {
        assert!(check_camera_id(&json!("6f1c2a9e-0d5b-4e2f-9c1a-1b2c3d4e5f60")).is_ok());
        for bad in [
            json!(""),
            json!("../x"),
            json!("a b"),
            json!(7),
            json!("x".repeat(65)),
        ] {
            assert!(check_camera_id(&bad).is_err(), "{bad}");
        }
    }

    // Limited assistant devices.

    fn assistant(policy: Value, confirmed: Option<[u8; 32]>) -> PortalActor {
        let mut actor = device(DeviceKind::Mcp, Some(DeviceRole::Owner));
        actor.mcp = Some(Box::new(McpGrant {
            label: "Kitchen assistant".into(),
            policy: mcp_policy::McpPolicy::from_value(&policy).unwrap(),
            source: mcp_policy::McpSource::Cloud,
            confirmed,
        }));
        actor
    }

    fn every_method(cameras: Option<&[&str]>) -> Value {
        json!({
            "v": 1,
            "methods": mcp_policy::ASSISTANT_METHODS,
            "allow_pictures": true,
            "camera_ids": cameras,
        })
    }

    async fn with_cameras(state: &Arc<RwLock<AppState>>, ids: &[&str]) {
        let mut state = state.write().await;
        for id in ids {
            let mut camera = nw_core::camera::CameraConfig::new(
                *id,
                format!("rtsp://admin:hunter2@10.0.0.5/{id}"),
            );
            camera.id = (*id).into();
            camera.recording.local.enabled = true;
            state.config.cameras.push(camera);
        }
    }

    fn object(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn an_assistant_gets_only_allowlisted_fields_of_its_cameras() {
        let (remote, state, path) = remote("assistant-read");
        with_cameras(&state, &["front", "back"]).await;
        let all = remote
            .execute_from_portal(
                "camera.list",
                &json!({}),
                &assistant(every_method(None), None),
            )
            .await;
        let front = remote
            .execute_assistant(
                "camera.list",
                &json!({}),
                &assistant(every_method(Some(&["front"])), None),
            )
            .await;
        // Without a grant from admission, nothing runs.
        let ungranted = remote
            .execute_from_portal(
                "camera.list",
                &json!({}),
                &device(DeviceKind::Mcp, Some(DeviceRole::Owner)),
            )
            .await;
        let entries = audit_entries(&state).await;
        done(&state, &path).await;

        let all = all.unwrap();
        let text = all.to_string();
        for secret in ["hunter2", "10.0.0.5", "rtsp", "admin"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert_eq!(all.as_array().unwrap().len(), 2);
        let front = front.unwrap();
        assert_eq!(front.as_array().unwrap().len(), 1);
        assert_eq!(front[0]["id"], "front");
        assert_eq!(ungranted.err().as_deref(), Some(ROLE_NOT_ALLOWED));
        // Each request is audited as the assistant, with its label.
        let asked: Vec<_> = entries
            .iter()
            .filter(|entry| entry.action == "assistant_request")
            .collect();
        assert_eq!(asked.len(), 2);
        for entry in asked {
            assert_eq!(entry.actor, format!("mcp:{PORTAL_DEVICE_ID}"));
            assert_eq!(entry.source, "cloud");
            assert_eq!(entry.result, "ok");
            assert!(
                entry.details.contains("Kitchen assistant"),
                "{}",
                entry.details
            );
        }
    }

    #[tokio::test]
    async fn an_assistant_needs_a_confirmation_to_stop_recording_or_remove_a_camera() {
        let (remote, state, path) = remote("assistant-confirm");
        with_cameras(&state, &["front", "back"]).await;
        let by = assistant(every_method(None), None);
        let renamed = remote
            .execute_assistant(
                "camera.update",
                &json!({"id": "front", "name": "Porch"}),
                &by,
            )
            .await;
        let off = json!({"id": "front", "recording": {"local": {"enabled": false}}});
        let unconfirmed = remote.execute_assistant("camera.update", &off, &by).await;
        let still_recording = state.read().await.config.cameras[0].recording.local.enabled;
        let removal = remote
            .execute_from_portal("camera.remove", &json!({"id": "back"}), &by)
            .await;
        let still_there = state.read().await.config.cameras.len();
        let hash = mcp_policy::request_hash("camera.update", &object(&off));
        let confirmed = remote
            .execute_assistant(
                "camera.update",
                &off,
                &assistant(every_method(None), Some(hash)),
            )
            .await;
        let stopped = !state.read().await.config.cameras[0].recording.local.enabled;
        // A confirmation is for one request only.
        let other = remote
            .execute_assistant(
                "camera.remove",
                &json!({"id": "back"}),
                &assistant(every_method(None), Some(hash)),
            )
            .await;
        let forbidden_field = remote
            .execute_assistant(
                "camera.update",
                &json!({"id": "front", "url": "rtsp://cam.invalid/1"}),
                &by,
            )
            .await;
        let other_camera = remote
            .execute_assistant(
                "camera.update",
                &json!({"id": "back", "name": "Yard"}),
                &assistant(every_method(Some(&["front"])), None),
            )
            .await;
        let config = state.read().await.config.clone();
        let entries = audit_entries(&state).await;
        done(&state, &path).await;

        assert!(renamed.is_ok(), "{renamed:?}");
        assert_eq!(config.cameras[0].name, "Porch");
        let refusal = unconfirmed.unwrap_err();
        assert_eq!(refusal.code, mcp_policy::CONFIRMATION_REQUIRED);
        assert_eq!(refusal.request_hash, Some(hash));
        assert!(still_recording);
        let removal = removal.unwrap_err();
        assert_eq!(
            mcp_policy::refusal_code(&removal),
            Some(mcp_policy::CONFIRMATION_REQUIRED),
            "{removal}"
        );
        assert_eq!(still_there, 2);
        assert!(confirmed.is_ok(), "{confirmed:?}");
        assert!(stopped);
        assert_eq!(other.unwrap_err().code, mcp_policy::CONFIRMATION_REQUIRED);
        assert_eq!(
            forbidden_field.unwrap_err().code,
            mcp_policy::FIELD_NOT_ALLOWED
        );
        assert_eq!(
            other_camera.unwrap_err().code,
            mcp_policy::CAMERA_NOT_ALLOWED
        );
        assert_eq!(config.cameras.len(), 2);
        // The change is audited as the assistant, and so is each refusal.
        assert!(entries.iter().any(|entry| entry.action == "camera_changed"
            && entry.actor == format!("mcp:{PORTAL_DEVICE_ID}")));
        assert!(entries
            .iter()
            .any(|entry| entry.action == "assistant_request"
                && entry.result == "failed"
                && entry.details.contains(mcp_policy::CONFIRMATION_REQUIRED)));
    }

    #[tokio::test]
    async fn an_assistant_needs_a_confirmation_to_record_or_keep_less() {
        let (remote, state, path) = remote("assistant-record-less");
        // Continuous recording, no motion source and no plugin.
        with_cameras(&state, &["front"]).await;
        let by = assistant(every_method(None), None);
        let mut refused = Vec::new();
        for recording in [
            json!({"mode": "events"}),
            json!({"weekly_rules": [{"days": [0], "start": "03:00", "end": "03:01", "mode": "continuous"}],
                   "mode": "events"}),
            json!({"event_pre_sec": 5}),
            json!({"event_post_sec": 0}),
        ] {
            let request = json!({"id": "front", "recording": recording});
            refused.push(
                remote
                    .execute_assistant("camera.update", &request, &by)
                    .await,
            );
        }
        let unchanged = state.read().await.config.cameras[0].recording.clone();
        // More padding and a longer retention are free.
        let wider =
            json!({"id": "front", "recording": {"event_post_sec": 30, "non_event_keep_hours": 24}});
        let widened = remote.execute_assistant("camera.update", &wider, &by).await;
        // With a confirmation, events it is.
        let events = json!({"id": "front", "recording": {"mode": "events"}});
        let hash = mcp_policy::request_hash("camera.update", &object(&events));
        let confirmed = remote
            .execute_assistant(
                "camera.update",
                &events,
                &assistant(every_method(None), Some(hash)),
            )
            .await;
        // Shorter retention of unmarked footage on the events camera.
        let shorter = json!({"id": "front", "recording": {"non_event_keep_hours": 0}});
        let shortened = remote
            .execute_assistant("camera.update", &shorter, &by)
            .await;
        let after = state.read().await.config.cameras[0].recording.clone();
        done(&state, &path).await;

        for outcome in refused {
            let refusal = outcome.unwrap_err();
            assert_eq!(refusal.code, mcp_policy::CONFIRMATION_REQUIRED, "{refusal}");
        }
        assert_eq!(unchanged.mode, nw_core::camera::RecordingMode::Continuous);
        assert_eq!(
            (unchanged.event_pre_sec, unchanged.event_post_sec),
            (10, 15)
        );
        assert!(widened.is_ok(), "{widened:?}");
        assert!(confirmed.is_ok(), "{confirmed:?}");
        assert_eq!(
            shortened.unwrap_err().code,
            mcp_policy::CONFIRMATION_REQUIRED
        );
        assert_eq!(after.mode, nw_core::camera::RecordingMode::Events);
        assert_eq!((after.event_post_sec, after.non_event_keep_hours), (30, 24));
    }

    #[tokio::test]
    async fn an_assistant_changes_alert_rules_but_never_channels() {
        let (remote, state, path) = remote("assistant-alerts");
        let settings = json!({
            "channels": [{"id": "bot", "name": "Family", "kind": "telegram",
                          "bot_token": "123456:ABCDEFGHIJKLMNOPQRSTUVWXYZ", "chat_id": "-100"}],
            "rules": [{"id": "r", "name": "Motion", "kinds": ["motion"], "channels": ["bot"]}]
        });
        remote
            .execute_from_portal("alerts.set", &settings, &owner())
            .await
            .unwrap();
        let by = assistant(every_method(None), None);
        let read = remote
            .execute_assistant("alerts.get", &json!({}), &by)
            .await;
        let added = remote
            .execute_assistant(
                "alerts.set",
                &json!({"rules": [
                    {"id": "r", "name": "Motion", "kinds": ["motion"], "channel_ids": ["bot"]},
                    {"id": "p", "name": "Night", "kinds": ["motion"], "channel_ids": ["bot"]}
                ]}),
                &by,
            )
            .await;
        let removed = remote
            .execute_assistant(
                "alerts.set",
                &json!({"rules": [
                    {"id": "p", "name": "Night", "kinds": ["motion"], "channel_ids": ["bot"]}
                ]}),
                &by,
            )
            .await;
        let channel = remote
            .execute_assistant("alerts.set", &json!({"rules": [], "channels": []}), &by)
            .await;
        let stored = state.read().await.config.alerts.clone();
        done(&state, &path).await;

        let read = read.unwrap();
        assert!(!read.to_string().contains("123456"), "{read}");
        assert!(read.get("channels").is_none());
        assert_eq!(read["rules"][0]["channel_ids"], json!(["bot"]));
        let added = added.unwrap();
        assert_eq!(added["rules"].as_array().unwrap().len(), 2);
        assert_eq!(removed.unwrap_err().code, mcp_policy::CONFIRMATION_REQUIRED);
        assert_eq!(channel.unwrap_err().code, mcp_policy::FIELD_NOT_ALLOWED);
        assert_eq!(stored.rules.len(), 2);
        assert!(matches!(&stored.channels[0].target,
            crate::alerts::ChannelTarget::Telegram { bot_token, .. } if bot_token.starts_with("123456:")));
    }
}
