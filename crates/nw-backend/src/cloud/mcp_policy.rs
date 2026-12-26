//! Limited assistant devices (`kind: "mcp"`): what the recorder lets an AI
//! assistant do, whether its requests come through NeuroWatch Cloud
//! (sealed and signed with the assistant's own device key, like a
//! browser's) or from a local assistant server over the local connection
//! (`mcp.call`). Both go through this module, in the same order:
//!
//! 1. **The device.** An active `mcp` device on the recorder's own list
//!    whose `expires_at` has not passed (`device_expired` otherwise).
//! 2. **Its rate.** At most [`DEVICE_REQUESTS_PER_WINDOW`] requests per
//!    [`DEVICE_WINDOW`] per device (`rate_limited`), counted on the
//!    recorder, refused ones included.
//! 3. **The method.** Only [`ASSISTANT_METHODS`], whatever the device's
//!    role, and within the role ([`super::link::device_trust::min_role_for_method`]).
//!    Everything else is refused (`not_allowed`).
//! 4. **Its policy.** The device's policy ([`McpPolicy`]) must name the
//!    method (`policy_denied`); pictures (`events.thumbnail`,
//!    `camera.snapshot`, and a stream test's still) need `allow_pictures`
//!    (`pictures_not_allowed`); with `camera_ids` set, only those cameras
//!    and their events (`camera_not_allowed`).
//! 5. **The request's fields** ([`check_request`]): only each method's own
//!    fields (`field_not_allowed`). `camera.update` sets only `name` and the
//!    recording policy (`recording.local.enabled`, `mode`, `weekly_rules`,
//!    `event_pre_sec`, `event_post_sec`, `non_event_keep_hours`), never an
//!    address, login, ONVIF, TLS, privacy mask or storage setting.
//!    `camera.discovery.*` searches the current network only and adds a
//!    camera by its `candidate_id` and stream ids. `alerts.set` takes rules
//!    only, never channels.
//! 6. **Credential attempts.** `camera.discovery.test` and `.add` use the
//!    login a trusted device gave for a candidate: at most
//!    [`CANDIDATE_ATTEMPTS_PER_WINDOW`] per [`CANDIDATE_WINDOW`] per
//!    `candidate_id` (`candidate_limited`).
//! 7. **One-time confirmations** ([`Confirmation`]): removing a camera,
//!    a `camera.update` that stops, restricts or shortens recording or what
//!    is kept, decided by its effect on the camera's week
//!    ([`camera_update_needs_confirmation`]: any minute recorded less, less
//!    event padding or a shorter retention of unmarked footage, as well as
//!    `recording.local.enabled: false`, `mode: "off"`, a weekly rule that
//!    turns it off or emptying its weekly schedule), and an `alerts.set`
//!    that removes, disables or changes an enabled rule in any way but a
//!    strictly wider one ([`alerts_set_needs_confirmation`]) need `approve`: a statement signed by an active browser or phone (never
//!    an assistant or the recovery key) whose role allows the method, for
//!    this recorder's node, key, organisation and list, naming this
//!    assistant and the request's hash ([`request_hash`]), at most
//!    [`MAX_CONFIRMATION_LIFETIME_SECS`] long and used once
//!    (`confirmation_required`, `confirmation_invalid`).
//! 8. **Every answer is projected** ([`project`]): a new JSON value holding
//!    only named, harmless fields. No stream or ONVIF address, host, IP,
//!    port, MAC, serial number, network interface, login, storage path or
//!    alert channel ever reaches an assistant, and free text is scrubbed of
//!    addresses ([`scrub_text`]).
//!
//! Each assistant request is written to the audit log as
//! `mcp:<device_id>`, with the assistant's label and `cloud` or `local` as
//! its source ([`crate::audit::Caller::mcp`]).

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::audit::{Action, Caller, NewEntry};

use super::link::device_trust::ops::{DeviceRecord, DeviceState};
use super::link::device_trust::{min_role_for_method, wire, DeviceKind, DeviceRole};

/// The only policy version.
pub const POLICY_VERSION: u64 = 1;
/// Longest an assistant device is approved for at a time (`add`, `renew`).
pub const MAX_ASSISTANT_LIFETIME_SECS: u64 = 30 * 86_400;
/// How long after it expired an assistant device may still be renewed.
pub const RENEW_GRACE_SECS: u64 = 7 * 86_400;
/// Longest an assistant device may live in total, from its first approval.
pub const MAX_ASSISTANT_TOTAL_SECS: u64 = 180 * 86_400;
/// Most cameras a policy may name.
pub const MAX_POLICY_CAMERAS: usize = 256;
/// Longest a confirmation is valid (`exp - iat`).
pub const MAX_CONFIRMATION_LIFETIME_SECS: u64 = 600;
/// How far ahead of the recorder's clock a confirmation's `iat` may be.
pub const MAX_CONFIRMATION_FUTURE_SECS: u64 = 300;
/// Most unexpired confirmations remembered as used.
pub const MAX_USED_CONFIRMATIONS: usize = 1024;
/// Requests one assistant device may make per [`DEVICE_WINDOW`].
pub const DEVICE_REQUESTS_PER_WINDOW: u32 = 60;
pub const DEVICE_WINDOW: Duration = Duration::from_secs(60);
/// Credentialed attempts per discovery candidate per [`CANDIDATE_WINDOW`].
pub const CANDIDATE_ATTEMPTS_PER_WINDOW: u32 = 5;
pub const CANDIDATE_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Most devices or candidates the rate limits track at once; a new one
/// beyond it is refused until a window ends.
pub const MAX_TRACKED: usize = 256;

/// Every method an assistant device may ever call.
pub const ASSISTANT_METHODS: &[&str] = &[
    "camera.list",
    "camera.update",
    "camera.remove",
    "camera.discovery.start",
    "camera.discovery.results",
    "camera.discovery.cancel",
    "camera.discovery.test",
    "camera.discovery.add",
    "events.list",
    "events.get",
    "events.thumbnail",
    "camera.snapshot",
    "alerts.get",
    "alerts.set",
];

/// Methods that return pictures: only with `allow_pictures`.
pub const PICTURE_METHODS: &[&str] = &["events.thumbnail", "camera.snapshot"];

/// Methods that use a login a trusted device gave for a candidate.
pub const CREDENTIAL_METHODS: &[&str] = &["camera.discovery.test", "camera.discovery.add"];

/// The `events.list` filters an assistant may send.
const EVENT_LIST_FIELDS: &[&str] = &[
    "limit",
    "camera_ids",
    "kinds",
    "choices",
    "from_ms",
    "to_ms",
    "before_ms",
    "before_id",
    "unacknowledged",
    "ongoing",
    "search",
    "source",
    "topic",
];

/// The recording fields `camera.update` may set.
const RECORDING_FIELDS: &[&str] = &[
    "local",
    "mode",
    "weekly_rules",
    "event_pre_sec",
    "event_post_sec",
    "non_event_keep_hours",
];

/// The fields of one weekly recording rule.
const WEEKLY_RULE_FIELDS: &[&str] = &["days", "start", "end", "mode"];

/// The fields of one alert rule as an assistant sees and sets it
/// (`channel_ids`: the ids of existing channels, never their settings).
const ALERT_RULE_FIELDS: &[&str] = &[
    "id",
    "name",
    "enabled",
    "kinds",
    "plugins",
    "cameras",
    "schedule",
    "cooldown_sec",
    "channel_ids",
];

/// Most alert rules in one `alerts.set`.
const MAX_ALERT_RULES: usize = 64;
/// Longest id (scan, candidate, stream) taken from an assistant.
const MAX_REF_CHARS: usize = 128;
/// Longest camera name an assistant may set.
const MAX_NAME_CHARS: usize = 64;
/// Longest free text passed on to an assistant.
const MAX_TEXT_CHARS: usize = 256;

// Refusal codes.
pub const DEVICE_EXPIRED: &str = "device_expired";
pub const NOT_ALLOWED: &str = "not_allowed";
pub const POLICY_DENIED: &str = "policy_denied";
pub const PICTURES_NOT_ALLOWED: &str = "pictures_not_allowed";
pub const CAMERA_NOT_ALLOWED: &str = "camera_not_allowed";
pub const FIELD_NOT_ALLOWED: &str = "field_not_allowed";
pub const CONFIRMATION_REQUIRED: &str = "confirmation_required";
pub const CONFIRMATION_INVALID: &str = "confirmation_invalid";
pub const RATE_LIMITED: &str = "rate_limited";
pub const CANDIDATE_LIMITED: &str = "candidate_limited";
pub const MALFORMED: &str = "malformed";
/// The recorder refused the request itself (the message says why).
pub const REFUSED: &str = "refused";

/// Why an assistant request was refused: a stable code and a message for
/// the person using the assistant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
    /// For `confirmation_required`: the request's hash, for a trusted
    /// device to confirm.
    pub request_hash: Option<[u8; 32]>,
}

impl Refusal {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            request_hash: None,
        }
    }

    fn field(field: &str) -> Self {
        Self::new(
            FIELD_NOT_ALLOWED,
            format!("An assistant may not send '{}'", clip(field, 64)),
        )
    }

    fn camera() -> Self {
        Self::new(
            CAMERA_NOT_ALLOWED,
            "This assistant's policy does not include this camera",
        )
    }

    fn malformed(what: &str) -> Self {
        Self::new(MALFORMED, what.to_owned())
    }

    fn invalid_confirmation(why: &str) -> Self {
        Self::new(
            CONFIRMATION_INVALID,
            format!("The confirmation was refused: {why}"),
        )
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(hash) = &self.request_hash {
            write!(f, " (request_hash {})", wire::b64(hash))?;
        }
        Ok(())
    }
}

// The policy.

/// Why a policy was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("the assistant policy has an unknown version")]
    Version,
    #[error("the assistant policy is malformed")]
    Malformed,
}

/// The keys of a version 1 policy as rebuilding the device list reads it.
/// Frozen: see [`McpPolicy::from_stored_v1`].
const STORED_V1_KEYS: [&str; 4] = ["v", "methods", "allow_pictures", "camera_ids"];

/// What one assistant device may do, chosen when it is approved and
/// changed with `set_policy`. Strict JSON, version 1:
/// `{"v":1,"methods":[...],"allow_pictures":bool,"camera_ids":null|[...]}`,
/// with exactly these keys (no duplicates), `methods` a set of
/// [`ASSISTANT_METHODS`], `camera_ids` null for every camera or a set of
/// at most [`MAX_POLICY_CAMERAS`] camera ids.
///
/// Two readers: [`Self::from_value`] for a new policy (admission: the
/// shape and the current rules) and [`Self::from_stored_v1`] for one
/// already on the device list (the shape only, frozen), so a later release
/// that removes a method, tightens camera ids or lowers the camera cap
/// still rebuilds every stored list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPolicy {
    pub methods: BTreeSet<String>,
    pub allow_pictures: bool,
    /// `None`: every camera.
    pub camera_ids: Option<BTreeSet<String>>,
}

/// Version 1 of the policy (the only one).
pub type PolicyV1 = McpPolicy;

impl McpPolicy {
    /// Strict, for a new policy: the version 1 shape
    /// ([`Self::from_stored_v1`]) and the current admission rules: every
    /// method one of [`ASSISTANT_METHODS`], at most [`MAX_POLICY_CAMERAS`]
    /// cameras, each a valid camera id. Duplicate keys are refused where
    /// the text is read ([`Self::parse_text`], and the operation that
    /// carries it).
    pub fn from_value(value: &Value) -> Result<Self, PolicyError> {
        let policy = Self::from_stored_v1(value)?;
        if policy
            .methods
            .iter()
            .any(|method| !ASSISTANT_METHODS.contains(&method.as_str()))
        {
            return Err(PolicyError::Malformed);
        }
        if let Some(ids) = &policy.camera_ids {
            if ids.len() > MAX_POLICY_CAMERAS || !ids.iter().all(|id| is_camera_id(id)) {
                return Err(PolicyError::Malformed);
            }
        }
        Ok(policy)
    }

    /// A policy as stored on the device list, read while rebuilding the
    /// list from its log (operations of version 1) and when a list is
    /// read back. Only the shape: an object with exactly the version 1
    /// keys, `v` 1, `methods` a list of distinct strings, `allow_pictures`
    /// a boolean, `camera_ids` null or a list of distinct strings. No
    /// method allowlist, camera cap or camera id rule: those are admission
    /// rules and may be tightened by a later release, while an entry
    /// admitted once must always rebuild.
    ///
    /// Frozen: never change what this accepts or gives. A new policy
    /// shape needs a new operation version with its own reader.
    pub fn from_stored_v1(value: &Value) -> Result<Self, PolicyError> {
        let map = value.as_object().ok_or(PolicyError::Malformed)?;
        match map.get("v").map(Value::as_u64) {
            Some(Some(1)) => {}
            Some(Some(_)) => return Err(PolicyError::Version),
            _ => return Err(PolicyError::Malformed),
        }
        wire::exact_keys(map, &STORED_V1_KEYS).map_err(|_| PolicyError::Malformed)?;
        let distinct = |value: Option<&Value>| -> Result<BTreeSet<String>, PolicyError> {
            let mut set = BTreeSet::new();
            for item in value
                .and_then(Value::as_array)
                .ok_or(PolicyError::Malformed)?
            {
                let item = item.as_str().ok_or(PolicyError::Malformed)?;
                if !set.insert(item.to_owned()) {
                    return Err(PolicyError::Malformed);
                }
            }
            Ok(set)
        };
        let methods = distinct(map.get("methods"))?;
        let allow_pictures = map
            .get("allow_pictures")
            .and_then(Value::as_bool)
            .ok_or(PolicyError::Malformed)?;
        let camera_ids = match map.get("camera_ids") {
            Some(Value::Null) => None,
            ids @ Some(Value::Array(_)) => Some(distinct(ids)?),
            _ => return Err(PolicyError::Malformed),
        };
        Ok(Self {
            methods,
            allow_pictures,
            camera_ids,
        })
    }

    /// [`Self::from_value`] of JSON text, refusing duplicate keys.
    pub fn parse_text(text: &str) -> Result<Self, PolicyError> {
        Self::from_value(&wire::parse_strict_json(text).map_err(|_| PolicyError::Malformed)?)
    }

    /// The policy as stored and shown: [`Self::to_stored_v1`].
    pub fn to_value(&self) -> Value {
        self.to_stored_v1()
    }

    /// The version 1 stored form (sorted sets), what an `add` or
    /// `set_policy` puts on the list, on admission and on rebuild alike.
    /// Frozen, like [`Self::from_stored_v1`].
    pub fn to_stored_v1(&self) -> Value {
        json!({
            "v": 1,
            "methods": self.methods.iter().collect::<Vec<_>>(),
            "allow_pictures": self.allow_pictures,
            "camera_ids": self.camera_ids.as_ref().map(|ids| ids.iter().collect::<Vec<_>>()),
        })
    }

    /// Whether `self` allows nothing that `other` does not: its methods a
    /// subset, pictures only if `other` allows them, and its cameras a
    /// subset (every camera is wider than any list). `set_policy` from a
    /// non-owner device must narrow. Today the same as
    /// [`Self::narrower_or_equal_v1`]; admission may tighten this one.
    pub fn is_narrower_or_equal(&self, other: &Self) -> bool {
        self.narrower_or_equal_v1(other)
    }

    /// [`Self::is_narrower_or_equal`] as rebuilding a version 1 entry
    /// decides it: by the sets alone, with no admission constant. Frozen.
    pub fn narrower_or_equal_v1(&self, other: &Self) -> bool {
        let cameras = match (&self.camera_ids, &other.camera_ids) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(mine), Some(theirs)) => mine.is_subset(theirs),
        };
        self.methods.is_subset(&other.methods)
            && (!self.allow_pictures || other.allow_pictures)
            && cameras
    }

    /// Whether the policy names `method` and, for a picture, allows
    /// pictures.
    pub fn allows_method(&self, method: &str) -> bool {
        self.methods.contains(method) && (!PICTURE_METHODS.contains(&method) || self.allow_pictures)
    }

    /// Whether the policy covers the camera `id`.
    pub fn allows_camera(&self, id: &str) -> bool {
        self.camera_ids.as_ref().is_none_or(|ids| ids.contains(id))
    }

    /// Whether the policy covers every camera.
    pub fn all_cameras(&self) -> bool {
        self.camera_ids.is_none()
    }
}

/// A camera id: 1 to 64 ASCII letters, digits, `-` or `_`.
fn is_camera_id(id: &str) -> bool {
    crate::ipc::handler::valid_camera_id(id)
}

// Where a request came from, and what admission granted.

/// How an assistant request reached the recorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSource {
    /// Through NeuroWatch Cloud, sealed and signed by the device.
    Cloud,
    /// From a local assistant server over the local connection.
    Local,
}

impl McpSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloud => "cloud",
            Self::Local => "local",
        }
    }
}

/// What admission found for one assistant request, carried with its actor
/// to the code that runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpGrant {
    pub label: String,
    pub policy: McpPolicy,
    pub source: McpSource,
    /// The request hash a valid, unused confirmation named.
    pub confirmed: Option<[u8; 32]>,
}

// Requests.

/// The request without `approve`, and `approve` if sent.
pub fn split_request(params: &Map<String, Value>) -> (Map<String, Value>, Option<&Value>) {
    let mut request = params.clone();
    request.remove("approve");
    (request, params.get("approve"))
}

/// `SHA-256(label || canonical {"method","params"})` of a request without
/// its `approve`: what a confirmation names.
pub fn request_hash(method: &str, request: &Map<String, Value>) -> [u8; 32] {
    let text = wire::canonical_text(&json!({"method": method, "params": request}));
    wire::sha256(&[wire::ASSISTANT_REQUEST_LABEL, text.as_bytes()])
}

fn text_field<'a>(
    request: &'a Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<&'a str>, Refusal> {
    match request.get(key) {
        None => Ok(None),
        Some(Value::String(text)) if !text.is_empty() && text.chars().count() <= max => {
            Ok(Some(text.as_str()))
        }
        Some(_) => Err(Refusal::malformed(&format!(
            "'{key}' must be text of 1 to {max} characters"
        ))),
    }
}

fn required_text<'a>(
    request: &'a Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<&'a str, Refusal> {
    text_field(request, key, max)?.ok_or_else(|| Refusal::malformed(&format!("Missing '{key}'")))
}

fn camera_field<'a>(request: &'a Map<String, Value>, key: &str) -> Result<&'a str, Refusal> {
    let id = required_text(request, key, 64)?;
    if is_camera_id(id) {
        Ok(id)
    } else {
        Err(Refusal::malformed("not a camera id"))
    }
}

fn only_fields(map: &Map<String, Value>, fields: &[&str]) -> Result<(), Refusal> {
    match map.keys().find(|key| !fields.contains(&key.as_str())) {
        Some(key) => Err(Refusal::field(key)),
        None => Ok(()),
    }
}

/// The static checks of an assistant request (without `approve`): its
/// fields, and the cameras its policy covers. Run when a request is
/// admitted and again before it runs.
pub fn check_request(
    method: &str,
    request: &Map<String, Value>,
    policy: &McpPolicy,
) -> Result<(), Refusal> {
    let fields: &[&str] = match method {
        "camera.list" | "alerts.get" => &[],
        "camera.update" => &["id", "name", "recording"],
        "camera.remove" | "camera.snapshot" | "events.get" | "events.thumbnail" => &["id"],
        "camera.discovery.start" => &["scope"],
        "camera.discovery.results" | "camera.discovery.cancel" => &["scan_id"],
        "camera.discovery.test" => &["candidate_id", "stream_id"],
        "camera.discovery.add" => &[
            "candidate_id",
            "main_stream_id",
            "sub_stream_id",
            "name",
            "record",
        ],
        "events.list" => EVENT_LIST_FIELDS,
        "alerts.set" => &["rules"],
        _ => {
            return Err(Refusal::new(
                NOT_ALLOWED,
                "An assistant may not make this request",
            ))
        }
    };
    only_fields(request, fields)?;
    match method {
        "camera.update" => {
            if !policy.allows_camera(camera_field(request, "id")?) {
                return Err(Refusal::camera());
            }
            if let Some(name) = text_field(request, "name", MAX_NAME_CHARS)? {
                if !wire::is_plain_text(name, MAX_NAME_CHARS) || name.trim().is_empty() {
                    return Err(Refusal::malformed("the camera name is not plain text"));
                }
            }
            if let Some(recording) = request.get("recording") {
                check_recording(recording)?;
            }
        }
        "camera.remove" | "camera.snapshot" => {
            if !policy.allows_camera(camera_field(request, "id")?) {
                return Err(Refusal::camera());
            }
        }
        "events.get" | "events.thumbnail" => {
            if !request
                .get("id")
                .and_then(Value::as_i64)
                .is_some_and(|id| id > 0)
            {
                return Err(Refusal::malformed("Missing 'id'"));
            }
        }
        m if m.starts_with("camera.discovery.") => {
            // A new camera would be outside a policy limited to some cameras.
            if !policy.all_cameras() {
                return Err(Refusal::camera());
            }
            match m {
                "camera.discovery.start" => {
                    if request
                        .get("scope")
                        .is_some_and(|scope| scope.as_str() != Some("current"))
                    {
                        return Err(Refusal::new(
                            FIELD_NOT_ALLOWED,
                            "An assistant searches the current network only",
                        ));
                    }
                }
                "camera.discovery.results" | "camera.discovery.cancel" => {
                    required_text(request, "scan_id", MAX_REF_CHARS)?;
                }
                "camera.discovery.test" => {
                    required_text(request, "candidate_id", MAX_REF_CHARS)?;
                    required_text(request, "stream_id", MAX_REF_CHARS)?;
                }
                _ => {
                    required_text(request, "candidate_id", MAX_REF_CHARS)?;
                    required_text(request, "main_stream_id", MAX_REF_CHARS)?;
                    text_field(request, "sub_stream_id", MAX_REF_CHARS)?;
                    if let Some(name) = text_field(request, "name", MAX_NAME_CHARS)? {
                        if !wire::is_plain_text(name, MAX_NAME_CHARS) {
                            return Err(Refusal::malformed("the camera name is not plain text"));
                        }
                    }
                    if request
                        .get("record")
                        .is_some_and(|record| !record.is_boolean())
                    {
                        return Err(Refusal::malformed("'record' must be true or false"));
                    }
                }
            }
        }
        "events.list" => {
            if let Some(ids) = request.get("camera_ids") {
                let ids = ids
                    .as_array()
                    .ok_or_else(|| Refusal::malformed("'camera_ids' must be a list"))?;
                for id in ids {
                    let id = id
                        .as_str()
                        .ok_or_else(|| Refusal::malformed("'camera_ids' must be a list"))?;
                    if !policy.allows_camera(id) {
                        return Err(Refusal::camera());
                    }
                }
            }
        }
        "alerts.set" => {
            // Alert rules apply to every camera.
            if !policy.all_cameras() {
                return Err(Refusal::camera());
            }
            let rules = request
                .get("rules")
                .and_then(Value::as_array)
                .ok_or_else(|| Refusal::malformed("Missing 'rules'"))?;
            if rules.len() > MAX_ALERT_RULES {
                return Err(Refusal::malformed("too many alert rules"));
            }
            for rule in rules {
                let rule = rule
                    .as_object()
                    .ok_or_else(|| Refusal::malformed("an alert rule must be an object"))?;
                only_fields(rule, ALERT_RULE_FIELDS)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_recording(recording: &Value) -> Result<(), Refusal> {
    let recording = recording
        .as_object()
        .ok_or_else(|| Refusal::malformed("'recording' must be an object"))?;
    only_fields(recording, RECORDING_FIELDS)?;
    if let Some(local) = recording.get("local") {
        let local = local
            .as_object()
            .ok_or_else(|| Refusal::malformed("'recording.local' must be an object"))?;
        only_fields(local, &["enabled"])?;
        if local
            .get("enabled")
            .is_some_and(|enabled| !enabled.is_boolean())
        {
            return Err(Refusal::malformed("'enabled' must be true or false"));
        }
    }
    if let Some(rules) = recording.get("weekly_rules") {
        for rule in rules
            .as_array()
            .ok_or_else(|| Refusal::malformed("'weekly_rules' must be a list"))?
        {
            let rule = rule
                .as_object()
                .ok_or_else(|| Refusal::malformed("a weekly rule must be an object"))?;
            only_fields(rule, WEEKLY_RULE_FIELDS)?;
        }
    }
    Ok(())
}

/// What the recorder knows about a camera beyond its stored settings, for
/// [`camera_update_needs_confirmation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CameraFacts {
    /// The recorder records every camera, whatever the camera's own switch
    /// says (`recording.local_all_cameras`).
    pub records_all_cameras: bool,
}

/// Whether a `camera.update` stops, restricts or shortens the camera's
/// recording or what it keeps, decided by effect. `current` is the camera
/// as stored, `facts` what else the recorder knows about it. Needs a
/// confirmation:
///
/// - the earlier triggers: recording switched off while it records, the
///   mode set to `off`, a weekly schedule emptied, or a new schedule with a
///   rule that records nothing;
/// - any minute of the week recording less than before: the recording
///   settings as they are and as they would be after the update (merged as
///   the recorder merges them) are laid out as weekly grids
///   ([`crate::recording::policy::weekly_modes`]) and ranked continuous >
///   events > off, a camera that does not record at all being off
///   everywhere, and a minute whose mode stays the same never being a
///   drop. Events rank below continuous whether or not the camera can
///   raise events (a camera with no motion source and no plugin raising
///   events for it keeps nothing an event marks), so moving any minute
///   from continuous to events needs a confirmation. Events already in
///   the stored settings rank as events even on such a camera: the
///   recorder keeps its footage while no detector can mark it, so taking
///   them away stops recording;
/// - less padding around events or a shorter time unmarked footage is
///   kept (`event_pre_sec`, `event_post_sec`, `non_event_keep_hours`
///   lower than stored, the recorder's default standing for a value not
///   stored);
/// - recording settings or a schedule that cannot be read into a grid
///   (failing closed).
///
/// A request without `recording` (a new name) needs none, and neither does
/// one that keeps or widens what is recorded and kept.
pub fn camera_update_needs_confirmation(
    current: &Value,
    request: &Map<String, Value>,
    facts: CameraFacts,
) -> bool {
    use crate::recording::policy::weekly_modes;
    use nw_core::camera::{CameraRecordingConfig, RecordingMode};

    let Some(recording) = request.get("recording") else {
        return false;
    };
    let stored = current
        .get("recording")
        .filter(|stored| stored.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    if turns_recording_off(&stored, recording) {
        return true;
    }
    let Some(changes) = recording.as_object() else {
        return true;
    };
    let merged = merge_recording(&stored, changes);
    let (Ok(old), Ok(new)) = (
        serde_json::from_value::<CameraRecordingConfig>(stored),
        serde_json::from_value::<CameraRecordingConfig>(merged),
    ) else {
        return true;
    };
    if new.non_event_keep_hours < old.non_event_keep_hours
        || new.event_pre_sec < old.event_pre_sec
        || new.event_post_sec < old.event_post_sec
    {
        return true;
    }
    let grid = |settings: &CameraRecordingConfig| {
        weekly_modes(settings.mode, &settings.weekly_rules)
            .ok()
            .map(|modes| (settings.local.enabled || facts.records_all_cameras, modes))
    };
    let (Some((was_on, before)), Some((is_on, after))) = (grid(&old), grid(&new)) else {
        return true;
    };
    let rank = |on: bool, mode: RecordingMode| -> u8 {
        match mode {
            _ if !on => 0,
            RecordingMode::Continuous => 2,
            RecordingMode::Events => 1,
            RecordingMode::Off => 0,
        }
    };
    before
        .iter()
        .zip(&after)
        .any(|(old_mode, new_mode)| rank(is_on, *new_mode) < rank(was_on, *old_mode))
}

/// The earlier, literal triggers: recording switched off while it records,
/// the mode set to `off`, a weekly schedule emptied, or a new weekly
/// schedule with a rule that records nothing. `stored` is the camera's
/// recording settings, `recording` the request's.
fn turns_recording_off(stored: &Value, recording: &Value) -> bool {
    let records = stored
        .get("local")
        .and_then(|local| local.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let switched_off = recording
        .get("local")
        .and_then(|local| local.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false);
    if switched_off && records {
        return true;
    }
    let stored_mode = stored.get("mode").and_then(Value::as_str);
    if recording.get("mode").and_then(Value::as_str) == Some("off") && stored_mode != Some("off") {
        return true;
    }
    if let Some(rules) = recording.get("weekly_rules").and_then(Value::as_array) {
        let stored_rules = stored.get("weekly_rules").and_then(Value::as_array);
        let unchanged = stored_rules.is_some_and(|stored| stored == rules);
        if rules.is_empty() && stored_rules.is_some_and(|stored| !stored.is_empty()) {
            return true;
        }
        let turns_off = rules
            .iter()
            .any(|rule| rule.get("mode").and_then(Value::as_str) == Some("off"));
        if turns_off && !unchanged {
            return true;
        }
    }
    false
}

/// The recording settings after `camera.update`, as the recorder merges
/// them: each field the request sets replaces the stored one, except
/// `local`, whose fields are set one by one.
fn merge_recording(stored: &Value, changes: &Map<String, Value>) -> Value {
    let mut merged = stored.as_object().cloned().unwrap_or_default();
    for (field, value) in changes {
        if field == "local" {
            if let Some(local_changes) = value.as_object() {
                let local = merged.entry("local").or_insert(Value::Null);
                if !local.is_object() {
                    *local = json!({});
                }
                if let Some(local) = local.as_object_mut() {
                    local.extend(local_changes.clone());
                }
                continue;
            }
        }
        merged.insert(field.clone(), value.clone());
    }
    Value::Object(merged)
}

/// Whether an `alerts.set` (which replaces every rule) turns alerts off or
/// sends fewer of them, decided rule by rule for each rule enabled now:
/// left out, disabled, or changed in any way but a strictly wider one
/// ([`alert_rule_covers`]). `current` and `rules` as the recorder stores
/// them (`channels`). New rules, enabling a disabled rule, a new name and
/// any edit of a rule disabled now need none: a rule that is off sends
/// nothing, so changing it can only add alerts. A rule that cannot be read
/// counts as changed.
pub fn alerts_set_needs_confirmation(current: &[Value], rules: &[Value]) -> bool {
    use crate::alerts::config::AlertRule;
    let read = |rule: &Value| serde_json::from_value::<AlertRule>(rule.clone()).ok();
    current.iter().any(|stored| {
        let Some(old) = read(stored) else {
            // Unreadable: changed unless it was off.
            return stored.get("enabled").and_then(Value::as_bool) != Some(false);
        };
        if !old.enabled {
            return false;
        }
        let new = rules
            .iter()
            .find(|new| new.get("id").and_then(Value::as_str) == Some(old.id.as_str()))
            .and_then(read);
        !new.is_some_and(|new| alert_rule_covers(&new, &old))
    })
}

/// Whether the rule `new` sends at least every alert `old` sends: still
/// enabled; its kinds and channels supersets; its plugins every plugin
/// (`"*"`) or a superset; its cameras every camera (empty) or a superset of
/// a list; active at every minute `old` is (an empty schedule: always); a
/// cooldown no longer. Anything it cannot compare counts as narrower.
fn alert_rule_covers(
    new: &crate::alerts::config::AlertRule,
    old: &crate::alerts::config::AlertRule,
) -> bool {
    use crate::alerts::config::ANY_PLUGIN;
    let plugins = new.plugins.iter().any(|id| id == ANY_PLUGIN)
        || old.plugins.iter().all(|id| new.plugins.contains(id));
    let cameras = new.cameras.is_empty()
        || (!old.cameras.is_empty() && old.cameras.iter().all(|id| new.cameras.contains(id)));
    let schedule = match (alert_minutes(&new.schedule), alert_minutes(&old.schedule)) {
        (Some(new), Some(old)) => old.iter().zip(&new).all(|(was, is)| !was || *is),
        _ => false,
    };
    new.enabled
        && old.kinds.iter().all(|kind| new.kinds.contains(kind))
        && plugins
        && cameras
        && old.channels.iter().all(|id| new.channels.contains(id))
        && new.cooldown_sec <= old.cooldown_sec
        && schedule
}

/// The minutes of the week (Monday 00:00 first) an alert schedule is
/// active, as `AlertWindow::contains` decides them: a window from `start`
/// to `end` on each of its days, an `end` not after `start` running into
/// the next day (Sunday into Monday); an empty schedule is always active.
/// `None` for a window the recorder would not accept (no days, a day past
/// Sunday, a time that is not HH:MM, `start` equal to `end`).
fn alert_minutes(schedule: &[crate::alerts::config::AlertWindow]) -> Option<Vec<bool>> {
    use crate::recording::policy::minute_of_day;
    const DAY: usize = 1440;
    const WEEK: usize = 7 * DAY;
    if schedule.is_empty() {
        return Some(vec![true; WEEK]);
    }
    let mut active = vec![false; WEEK];
    for window in schedule {
        let start = minute_of_day(&window.start).ok()?;
        let end = minute_of_day(&window.end).ok()?;
        if window.days.is_empty() || start == end {
            return None;
        }
        for day in &window.days {
            let day = usize::from(*day);
            if day > 6 {
                return None;
            }
            let length = if start < end {
                end - start
            } else {
                DAY - start + end
            };
            for offset in 0..length {
                *active.get_mut((day * DAY + start + offset) % WEEK)? = true;
            }
        }
    }
    Some(active)
}

/// The assistant's alert rules as the recorder stores them: `channel_ids`
/// becomes `channels` (ids of existing channels, checked by the recorder).
pub fn alert_rules_for_recorder(request: &Map<String, Value>) -> Vec<Value> {
    request
        .get("rules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|rule| {
            let mut stored: Map<String, Value> = rule
                .iter()
                .filter(|(key, _)| key.as_str() != "channel_ids")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            stored.insert(
                "channels".into(),
                rule.get("channel_ids")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            );
            Value::Object(stored)
        })
        .collect()
}

// Confirmations.

const CONFIRM_KEYS: [&str; 12] = [
    "v",
    "op",
    "request_hash",
    "node",
    "node_key",
    "tenant",
    "list",
    "device",
    "iat",
    "exp",
    "nonce",
    "signer",
];

/// What a confirmation says.
#[derive(Clone, PartialEq, Eq)]
pub struct ConfirmFields {
    pub request_hash: [u8; 32],
    pub node: String,
    /// `SHA-256(IK)` of the recorder.
    pub node_key: [u8; 32],
    pub tenant: String,
    pub list: [u8; 16],
    /// The assistant's device id.
    pub device: String,
    pub iat: u64,
    pub exp: u64,
    pub nonce: [u8; 16],
    /// The confirming browser's or phone's key.
    pub signer: [u8; 32],
}

impl ConfirmFields {
    pub fn to_json(&self) -> Value {
        json!({
            "v": 1,
            "op": "approve",
            "request_hash": wire::b64(&self.request_hash),
            "node": self.node,
            "node_key": wire::b64(&self.node_key),
            "tenant": self.tenant,
            "list": wire::b64(&self.list),
            "device": self.device,
            "iat": self.iat,
            "exp": self.exp,
            "nonce": wire::b64(&self.nonce),
            "signer": wire::b64(&self.signer),
        })
    }

    /// `c` as written (keys in byte order).
    pub fn to_text(&self) -> String {
        wire::canonical_text(&self.to_json())
    }
}

/// A one-time confirmation of one assistant request by a trusted browser
/// or phone, sent as the request's `approve`: `{"c","sig"}`, `c` the strict
/// JSON object `{"v":1,"op":"approve","request_hash","node","node_key",
/// "tenant","list","device","iat","exp","nonce","signer"}` and
/// `sig = Ed25519(signer, "nw-assistant-confirm-v1\0" || SHA-256(c))`.
/// `Debug` shows neither `c` nor the signature.
#[derive(Clone)]
pub struct Confirmation {
    c: String,
    sig: [u8; 64],
    fields: ConfirmFields,
}

impl fmt::Debug for Confirmation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Confirmation")
            .field("device", &self.fields.device)
            .field("exp", &self.fields.exp)
            .finish_non_exhaustive()
    }
}

/// `label || SHA-256(c)`, what a confirmation's signer signs.
pub fn confirmation_signing_bytes(c: &str) -> Vec<u8> {
    let mut out = wire::ASSISTANT_CONFIRM_LABEL.to_vec();
    out.extend_from_slice(&wire::sha256(&[c.as_bytes()]));
    out
}

impl Confirmation {
    /// Strict: `{"c","sig"}`, `c` exactly as documented on the type.
    pub fn from_json(value: &Value) -> Result<Self, Refusal> {
        let bad = || Refusal::invalid_confirmation("it is malformed");
        let map = value.as_object().ok_or_else(bad)?;
        wire::exact_keys(map, &["c", "sig"]).map_err(|_| bad())?;
        let c = wire::get_str(map, "c").map_err(|_| bad())?.to_owned();
        let sig = wire::get_b64(map, "sig").map_err(|_| bad())?;
        let inner = wire::parse_strict_object(&c).map_err(|_| bad())?;
        wire::exact_keys(&inner, &CONFIRM_KEYS).map_err(|_| bad())?;
        if wire::get_u64(&inner, "v").ok() != Some(1)
            || wire::get_str(&inner, "op").ok() != Some("approve")
        {
            return Err(bad());
        }
        let fields = (|| -> Result<ConfirmFields, wire::WireError> {
            Ok(ConfirmFields {
                request_hash: wire::get_b64(&inner, "request_hash")?,
                node: wire::get_str(&inner, "node")?.to_owned(),
                node_key: wire::get_b64(&inner, "node_key")?,
                tenant: wire::get_str(&inner, "tenant")?.to_owned(),
                list: wire::get_b64(&inner, "list")?,
                device: wire::get_str(&inner, "device")?.to_owned(),
                iat: wire::get_u64(&inner, "iat")?,
                exp: wire::get_u64(&inner, "exp")?,
                nonce: wire::get_b64(&inner, "nonce")?,
                signer: wire::get_b64(&inner, "signer")?,
            })
        })()
        .map_err(|_| bad())?;
        Ok(Self { c, sig, fields })
    }

    /// Sign `fields` with `key` (which must be `fields.signer`), as a
    /// trusted device does: the `approve` value to send.
    pub fn sign(fields: &ConfirmFields, key: &ed25519_dalek::SigningKey) -> Value {
        use ed25519_dalek::Signer as _;
        let c = fields.to_text();
        let sig = key.sign(&confirmation_signing_bytes(&c)).to_bytes();
        json!({"c": c, "sig": wire::b64(&sig)})
    }

    pub fn fields(&self) -> &ConfirmFields {
        &self.fields
    }

    /// Check the confirmation for `method` with hash `request_hash` from
    /// `assistant`, against the list `state` at the recorder's `now`.
    /// Gives its nonce, to be used up.
    pub fn verify(
        &self,
        state: &DeviceState,
        assistant: &DeviceRecord,
        method: &str,
        request_hash: &[u8; 32],
        now: u64,
    ) -> Result<[u8; 16], Refusal> {
        let f = &self.fields;
        if f.node != state.node_id()
            || !wire::ct_eq(&f.node_key, state.node_key())
            || f.tenant != state.tenant()
            || !wire::ct_eq(&f.list, state.list_id())
        {
            return Err(Refusal::invalid_confirmation(
                "it is for another recorder or device list",
            ));
        }
        if f.device != assistant.device_id {
            return Err(Refusal::invalid_confirmation("it is for another assistant"));
        }
        if !wire::ct_eq(&f.request_hash, request_hash) {
            return Err(Refusal::invalid_confirmation("it is for another request"));
        }
        let now = state.clock(now);
        if f.exp <= f.iat || f.exp - f.iat > MAX_CONFIRMATION_LIFETIME_SECS {
            return Err(Refusal::invalid_confirmation("its lifetime is invalid"));
        }
        if f.iat > now.saturating_add(MAX_CONFIRMATION_FUTURE_SECS) {
            return Err(Refusal::invalid_confirmation("it was issued in the future"));
        }
        if now >= f.exp {
            return Err(Refusal::invalid_confirmation("it has expired"));
        }
        let signer = state
            .lookup_active_device(&f.signer, now)
            .filter(|record| record.kind.is_interactive())
            .ok_or_else(|| {
                Refusal::invalid_confirmation("it is not from an approved browser or phone")
            })?;
        let needed = min_role_for_method(method).unwrap_or(DeviceRole::Owner);
        if signer.role.is_none_or(|role| role < needed) {
            return Err(Refusal::invalid_confirmation(
                "the confirming device's role does not allow this request",
            ));
        }
        wire::verify_ed25519(&f.signer, &confirmation_signing_bytes(&self.c), &self.sig)
            .map_err(|_| Refusal::invalid_confirmation("its signature does not verify"))?;
        Ok(f.nonce)
    }
}

// Rate limits and admission.

/// Fixed-window counters by key, at most [`MAX_TRACKED`] keys.
#[derive(Debug, Default)]
struct WindowCounter {
    windows: HashMap<String, (Instant, u32)>,
}

impl WindowCounter {
    /// Count one for `key`; false when `limit` is reached in its window,
    /// or when a new key does not fit.
    fn hit(&mut self, key: &str, limit: u32, window: Duration, at: Instant) -> bool {
        if !self.windows.contains_key(key) && self.windows.len() >= MAX_TRACKED {
            self.windows
                .retain(|_, (start, _)| at.saturating_duration_since(*start) < window);
            if self.windows.len() >= MAX_TRACKED {
                return false;
            }
        }
        let entry = self.windows.entry(key.to_owned()).or_insert((at, 0));
        if at.saturating_duration_since(entry.0) >= window {
            *entry = (at, 0);
        }
        if entry.1 >= limit {
            return false;
        }
        entry.1 += 1;
        true
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.windows.len()
    }
}

/// The recorder's memory for assistant requests: rate limits and used
/// confirmations. One per device list, shared by the cloud and the local
/// connection.
#[derive(Debug, Default)]
pub struct McpGuard {
    devices: WindowCounter,
    candidates: WindowCounter,
    /// Nonce → `exp` of confirmations used, until they expire.
    used: HashMap<[u8; 16], u64>,
}

impl McpGuard {
    /// Admit one request of the assistant device `record` (see the module
    /// documentation, steps 1 to 7). `params` as sent, `approve` included.
    #[allow(clippy::too_many_arguments)]
    pub fn admit(
        &mut self,
        state: &DeviceState,
        record: &DeviceRecord,
        method: &str,
        params: &Map<String, Value>,
        source: McpSource,
        now: u64,
        at: Instant,
    ) -> Result<McpGrant, Refusal> {
        if record.kind != DeviceKind::Mcp {
            return Err(Refusal::new(NOT_ALLOWED, "This is not an assistant device"));
        }
        if record.is_expired(state.clock(now)) {
            return Err(Refusal::new(
                DEVICE_EXPIRED,
                "This assistant's approval has expired; renew it from a trusted browser or phone",
            ));
        }
        if !self.devices.hit(
            &record.device_id,
            DEVICE_REQUESTS_PER_WINDOW,
            DEVICE_WINDOW,
            at,
        ) {
            return Err(Refusal::new(
                RATE_LIMITED,
                "This assistant is making too many requests; try again in a minute",
            ));
        }
        let role_allows = min_role_for_method(method)
            .zip(record.role)
            .is_some_and(|(needed, role)| role >= needed);
        if !ASSISTANT_METHODS.contains(&method) || !role_allows {
            return Err(Refusal::new(
                NOT_ALLOWED,
                "An assistant may not make this request",
            ));
        }
        let policy = McpPolicy::from_value(&record.policy)
            .map_err(|_| Refusal::new(NOT_ALLOWED, "This assistant's policy cannot be read"))?;
        if !policy.methods.contains(method) {
            return Err(Refusal::new(
                POLICY_DENIED,
                "This assistant's policy does not allow this request",
            ));
        }
        if !policy.allows_method(method) {
            return Err(Refusal::new(
                PICTURES_NOT_ALLOWED,
                "This assistant's policy does not allow pictures",
            ));
        }
        let (request, approve) = split_request(params);
        check_request(method, &request, &policy)?;
        if CREDENTIAL_METHODS.contains(&method) {
            let candidate = required_text(&request, "candidate_id", MAX_REF_CHARS)?;
            if !self.candidates.hit(
                candidate,
                CANDIDATE_ATTEMPTS_PER_WINDOW,
                CANDIDATE_WINDOW,
                at,
            ) {
                return Err(Refusal::new(
                    CANDIDATE_LIMITED,
                    "Too many attempts with this camera's login; try again later",
                ));
            }
        }
        let confirmed = match approve {
            None => None,
            Some(approve) => {
                let hash = request_hash(method, &request);
                let confirmation = Confirmation::from_json(approve)?;
                let nonce = confirmation.verify(state, record, method, &hash, now)?;
                self.use_confirmation(nonce, confirmation.fields.exp, state.clock(now))?;
                Some(hash)
            }
        };
        Ok(McpGrant {
            label: record.label.clone(),
            policy,
            source,
            confirmed,
        })
    }

    fn use_confirmation(&mut self, nonce: [u8; 16], exp: u64, now: u64) -> Result<(), Refusal> {
        self.used.retain(|_, until| *until > now);
        if self.used.contains_key(&nonce) {
            return Err(Refusal::invalid_confirmation("it was already used"));
        }
        if self.used.len() >= MAX_USED_CONFIRMATIONS {
            return Err(Refusal::new(
                RATE_LIMITED,
                "Too many confirmations at once; try again in a few minutes",
            ));
        }
        self.used.insert(nonce, exp);
        Ok(())
    }
}

/// The audit entry for one assistant request: as `mcp:<device id>` from
/// `source`, with the method and, when refused, the code.
pub fn audit_entry(
    device_id: &str,
    label: &str,
    source: McpSource,
    method: &str,
    refusal: Option<&Refusal>,
) -> NewEntry {
    let caller = Caller::mcp(device_id, label, source.as_str());
    let details = match refusal {
        None => json!({"method": method}),
        Some(refusal) => json!({"method": method, "code": refusal.code}),
    };
    NewEntry::new(
        &caller,
        Action::AssistantRequest,
        clip(method, 64),
        details,
        refusal.is_none(),
    )
}

/// The refusal code at the start of `error` (a [`Refusal`] as text), if
/// it is one of the codes above.
pub fn refusal_code(error: &str) -> Option<&'static str> {
    const CODES: [&str; 12] = [
        DEVICE_EXPIRED,
        NOT_ALLOWED,
        POLICY_DENIED,
        PICTURES_NOT_ALLOWED,
        CAMERA_NOT_ALLOWED,
        FIELD_NOT_ALLOWED,
        CONFIRMATION_REQUIRED,
        CONFIRMATION_INVALID,
        RATE_LIMITED,
        CANDIDATE_LIMITED,
        MALFORMED,
        REFUSED,
    ];
    let (code, _) = error.split_once(": ")?;
    CODES.into_iter().find(|known| *known == code)
}

/// The refusal for a request that needs a confirmation it does not carry.
pub fn confirmation_required(method: &str, request: &Map<String, Value>) -> Refusal {
    Refusal {
        code: CONFIRMATION_REQUIRED,
        message: "This change needs a one-time confirmation from a trusted browser or phone".into(),
        request_hash: Some(request_hash(method, request)),
    }
}

// Projections: every answer an assistant gets is built here from named
// fields only.

/// Free text for an assistant: control characters dropped, anything that
/// looks like an address (a URL, a login, an IP address with or without a
/// port, a MAC address) or a file path replaced, at most `max` characters.
pub fn scrub_text(text: &str, max: usize) -> String {
    let words: Vec<&str> = text
        .split_whitespace()
        .map(|word| {
            if looks_like_address(word) {
                "[address]"
            } else if looks_like_path(word) {
                "[path]"
            } else {
                word
            }
        })
        .collect();
    clip(&words.join(" "), max)
}

/// `/srv/x`, `~/x`, `C:\x`, `\\server\share`, `./x`: a file or folder.
fn looks_like_path(word: &str) -> bool {
    let word = word.trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\'' | ',' | ';'));
    let bytes = word.as_bytes();
    let drive = bytes.len() >= 3
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), Some(b'\\' | b'/'));
    drive
        || word.starts_with("\\\\")
        || word.starts_with("~/")
        || word.starts_with("./")
        || word.starts_with("../")
        || (word.starts_with('/') && word.len() > 1)
        || word.matches('\\').count() >= 2
}

fn clip(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !wire::is_invisible_or_format(*c))
        .take(max)
        .collect()
}

fn looks_like_address(word: &str) -> bool {
    let trimmed = word.trim_matches(|c: char| {
        matches!(
            c,
            '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | ',' | ';' | '.' | '!' | '?'
        )
    });
    let host = trimmed
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(trimmed, |(host, _)| host);
    word.contains("://")
        || trimmed.contains('@')
        || trimmed.parse::<IpAddr>().is_ok()
        || host.parse::<IpAddr>().is_ok()
        || trimmed
            .trim_start_matches('[')
            .split(']')
            .next()
            .is_some_and(|inner| inner.contains(':') && inner.parse::<IpAddr>().is_ok())
        || is_mac(trimmed)
}

fn is_mac(word: &str) -> bool {
    let groups: Vec<&str> = word.split([':', '-']).collect();
    groups.len() == 6
        && groups
            .iter()
            .all(|group| group.len() == 2 && group.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Copy `key` from `from` when it is a boolean or a number.
fn put_scalar(out: &mut Map<String, Value>, from: &Value, key: &str) {
    if let Some(value) = from.get(key).filter(|v| v.is_boolean() || v.is_number()) {
        out.insert(key.to_owned(), value.clone());
    }
}

/// Copy `key` from `from` when it is text, scrubbed.
fn put_text(out: &mut Map<String, Value>, from: &Value, key: &str, max: usize) {
    if let Some(text) = from.get(key).and_then(Value::as_str) {
        out.insert(key.to_owned(), Value::String(scrub_text(text, max)));
    }
}

/// Copy `key` from `from` when it is an id token (no scrubbing needed).
fn put_id(out: &mut Map<String, Value>, from: &Value, key: &str) {
    if let Some(id) = from
        .get(key)
        .and_then(Value::as_str)
        .filter(|id| id.len() <= MAX_REF_CHARS && id.bytes().all(|b| b.is_ascii_graphic()))
    {
        out.insert(key.to_owned(), Value::String(id.to_owned()));
    }
}

/// A list of short texts (`days` numbers, kinds, ids).
fn put_list(out: &mut Map<String, Value>, from: &Value, key: &str) {
    if let Some(items) = from.get(key).and_then(Value::as_array) {
        let items: Vec<Value> = items
            .iter()
            .filter_map(|item| match item {
                Value::Number(_) | Value::Bool(_) => Some(item.clone()),
                Value::String(text) => Some(Value::String(scrub_text(text, 64))),
                _ => None,
            })
            .collect();
        out.insert(key.to_owned(), Value::Array(items));
    }
}

fn project_weekly_rule(rule: &Value) -> Value {
    let mut out = Map::new();
    put_list(&mut out, rule, "days");
    put_text(&mut out, rule, "start", 8);
    put_text(&mut out, rule, "end", 8);
    put_text(&mut out, rule, "mode", 16);
    Value::Object(out)
}

/// A camera: its id and name, its recording policy and status, and a few
/// harmless facts. Never an address, login, stream, ONVIF, TLS, storage,
/// notes or privacy mask detail.
pub fn project_camera(camera: &Value) -> Value {
    let mut out = Map::new();
    put_id(&mut out, camera, "id");
    put_text(&mut out, camera, "name", MAX_TEXT_CHARS);
    if let Some(recording) = camera.get("recording") {
        let mut projected = Map::new();
        if let Some(enabled) = recording
            .get("local")
            .and_then(|local| local.get("enabled"))
            .and_then(Value::as_bool)
        {
            projected.insert("local".into(), json!({"enabled": enabled}));
        }
        put_text(&mut projected, recording, "mode", 16);
        if let Some(rules) = recording.get("weekly_rules").and_then(Value::as_array) {
            projected.insert(
                "weekly_rules".into(),
                Value::Array(rules.iter().map(project_weekly_rule).collect()),
            );
        }
        for key in ["event_pre_sec", "event_post_sec", "non_event_keep_hours"] {
            put_scalar(&mut projected, recording, key);
        }
        out.insert("recording".into(), Value::Object(projected));
    }
    if let Some(status) = camera.get("recording_policy_status") {
        let mut projected = Map::new();
        for key in ["active_mode", "detail", "next_change"] {
            put_text(&mut projected, status, key, MAX_TEXT_CHARS);
        }
        for key in ["manual_override", "cleanup_active", "next_change_ms"] {
            put_scalar(&mut projected, status, key);
        }
        out.insert("recording_policy_status".into(), Value::Object(projected));
    }
    if let Some(source) = camera
        .get("motion")
        .and_then(|motion| motion.get("source"))
        .and_then(Value::as_str)
    {
        out.insert(
            "motion_source".into(),
            Value::String(scrub_text(source, 16)),
        );
    }
    let masked = camera
        .get("privacy_masks")
        .and_then(Value::as_array)
        .is_some_and(|masks| !masks.is_empty());
    out.insert("privacy_masked".into(), Value::Bool(masked));
    Value::Object(out)
}

fn project_candidate(candidate: &Value) -> Value {
    let mut out = Map::new();
    put_id(&mut out, candidate, "candidate_id");
    for key in ["manufacturer", "model", "name", "firmware", "state"] {
        put_text(&mut out, candidate, key, MAX_TEXT_CHARS);
    }
    put_list(&mut out, candidate, "found_by");
    put_scalar(&mut out, candidate, "activated");
    put_scalar(&mut out, candidate, "stream_url_needed");
    if let Some(matched) = candidate.get("matched_camera") {
        let mut camera = Map::new();
        put_id(&mut camera, matched, "id");
        put_text(&mut camera, matched, "name", MAX_TEXT_CHARS);
        out.insert("matched_camera".into(), Value::Object(camera));
    }
    Value::Object(out)
}

/// A camera search: its id, progress and what it found, without the
/// searched range, addresses, MACs, serial numbers or the search's error.
fn project_scan(scan: &Value) -> Value {
    let mut out = Map::new();
    put_id(&mut out, scan, "scan_id");
    put_text(&mut out, scan, "status", 16);
    put_scalar(&mut out, scan, "probed");
    put_scalar(&mut out, scan, "total");
    let candidates: Vec<Value> = scan
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        // Devices on another subnet stay on the recorder's own desktop.
        .filter(|c| c.get("wrong_subnet").and_then(Value::as_bool) != Some(true))
        .map(project_candidate)
        .collect();
    out.insert("candidates".into(), Value::Array(candidates));
    out.insert(
        "failed".into(),
        Value::Bool(scan.get("error").is_some_and(|error| !error.is_null())),
    );
    Value::Object(out)
}

fn project_stream_test(test: &Value, pictures: bool) -> Value {
    let mut out = Map::new();
    for key in ["ok", "width", "height", "fps"] {
        put_scalar(&mut out, test, key);
    }
    put_text(&mut out, test, "codec", 32);
    put_text(&mut out, test, "error", MAX_TEXT_CHARS);
    if pictures {
        put_picture_data(&mut out, test, "thumbnail_b64");
    }
    Value::Object(out)
}

fn put_picture_data(out: &mut Map<String, Value>, from: &Value, key: &str) {
    if let Some(data) = from.get(key).and_then(Value::as_str).filter(|data| {
        data.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    }) {
        out.insert(key.to_owned(), Value::String(data.to_owned()));
    }
}

/// An event: what happened, where and when, without its picture's file.
pub fn project_event(event: &Value) -> Value {
    let event = if event.get("event").is_some_and(Value::is_object) {
        event.get("event").unwrap_or(event)
    } else {
        event
    };
    let mut out = Map::new();
    for key in [
        "id",
        "start_ms",
        "end_ms",
        "acknowledged",
        "kept",
        "detection",
        "legacy",
        "has_image",
        "score",
    ] {
        put_scalar(&mut out, event, key);
    }
    put_id(&mut out, event, "camera_id");
    put_text(&mut out, event, "kind", 32);
    put_text(&mut out, event, "source", 32);
    put_text(&mut out, event, "topic", MAX_TEXT_CHARS);
    put_text(&mut out, event, "detail", MAX_TEXT_CHARS);
    let saved_picture = event
        .get("thumbnail")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty());
    if saved_picture {
        out.insert("has_image".into(), Value::Bool(true));
    }
    put_list(&mut out, event, "zones");
    if let Some(names) = event.get("zone_names").and_then(Value::as_object) {
        let names: Map<String, Value> = names
            .iter()
            .filter_map(|(id, name)| {
                Some((
                    scrub_text(id, 64),
                    Value::String(scrub_text(name.as_str()?, 128)),
                ))
            })
            .collect();
        out.insert("zone_names".into(), Value::Object(names));
    }
    if let Some(bbox) = event
        .get("bbox")
        .and_then(Value::as_array)
        .filter(|bbox| bbox.len() == 4 && bbox.iter().all(Value::is_number))
    {
        out.insert("bbox".into(), Value::Array(bbox.clone()));
    }
    if let Some(plugin) = event.get("plugin") {
        let mut projected = Map::new();
        put_text(&mut projected, plugin, "id", 64);
        put_text(&mut projected, plugin, "name", 64);
        out.insert("plugin".into(), Value::Object(projected));
    }
    Value::Object(out)
}

fn event_camera_allowed(event: &Value, policy: &McpPolicy) -> bool {
    if policy.all_cameras() {
        return true;
    }
    let event = event.get("event").unwrap_or(event);
    event
        .get("camera_id")
        .and_then(Value::as_str)
        .is_some_and(|camera| policy.allows_camera(camera))
}

fn project_events(answer: &Value, policy: &McpPolicy) -> Value {
    let events: Vec<Value> = answer
        .get("events")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|event| event_camera_allowed(event, policy))
        .map(project_event)
        .collect();
    let mut out = Map::new();
    out.insert("events".into(), Value::Array(events));
    put_id(&mut out, answer, "boot");
    put_scalar(&mut out, answer, "seq");
    Value::Object(out)
}

/// A picture: the JPEG and its size, nothing about where it is kept.
fn project_picture(answer: &Value) -> Value {
    let mut out = Map::new();
    put_picture_data(&mut out, answer, "jpeg_b64");
    let available = out.contains_key("jpeg_b64");
    out.insert("available".into(), Value::Bool(available));
    if available {
        out.insert("mime".into(), Value::String("image/jpeg".into()));
        for key in ["width", "height", "aspect", "captured_ms"] {
            put_scalar(&mut out, answer, key);
        }
    }
    Value::Object(out)
}

/// An alert rule: which events, cameras and times, and which channels by
/// id only (`channel_ids`), never a channel's settings.
pub fn project_alert_rule(rule: &Value) -> Value {
    let mut out = Map::new();
    put_id(&mut out, rule, "id");
    put_text(&mut out, rule, "name", MAX_TEXT_CHARS);
    put_scalar(&mut out, rule, "enabled");
    put_scalar(&mut out, rule, "cooldown_sec");
    for key in ["kinds", "plugins", "cameras"] {
        put_list(&mut out, rule, key);
    }
    if let Some(windows) = rule.get("schedule").and_then(Value::as_array) {
        let windows: Vec<Value> = windows
            .iter()
            .map(|window| {
                let mut projected = Map::new();
                put_list(&mut projected, window, "days");
                put_text(&mut projected, window, "start", 8);
                put_text(&mut projected, window, "end", 8);
                Value::Object(projected)
            })
            .collect();
        out.insert("schedule".into(), Value::Array(windows));
    }
    let channel_ids: Vec<Value> = rule
        .get("channels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|id| {
            id.as_str()
                .filter(|id| id.len() <= MAX_REF_CHARS)
                .map(|id| Value::String(scrub_text(id, MAX_REF_CHARS)))
        })
        .collect();
    out.insert("channel_ids".into(), Value::Array(channel_ids));
    Value::Object(out)
}

/// Alert settings: the rules only. A policy limited to some cameras sees
/// only the rules limited to those cameras.
fn project_alerts(answer: &Value, policy: &McpPolicy) -> Value {
    let rules: Vec<Value> = answer
        .get("rules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|rule| {
            policy.all_cameras()
                || rule
                    .get("cameras")
                    .and_then(Value::as_array)
                    .is_some_and(|cameras| {
                        !cameras.is_empty()
                            && cameras.iter().all(|camera| {
                                camera.as_str().is_some_and(|id| policy.allows_camera(id))
                            })
                    })
        })
        .map(project_alert_rule)
        .collect();
    json!({ "rules": rules })
}

/// The answer to `method` as an assistant with `grant` gets it: a fresh
/// value of named fields only.
pub fn project(method: &str, answer: &Value, grant: &McpGrant) -> Value {
    let policy = &grant.policy;
    match method {
        "camera.list" => Value::Array(
            answer
                .as_array()
                .into_iter()
                .flatten()
                .filter(|camera| {
                    camera
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| policy.allows_camera(id))
                })
                .map(project_camera)
                .collect(),
        ),
        "camera.update" | "camera.discovery.add" => project_camera(answer),
        "camera.remove" => json!({
            "removed": answer.get("removed").and_then(Value::as_bool).unwrap_or(false)
        }),
        "camera.discovery.start" | "camera.discovery.results" => project_scan(answer),
        "camera.discovery.cancel" => json!({
            "cancelled": answer.get("cancelled").and_then(Value::as_bool).unwrap_or(false)
        }),
        "camera.discovery.test" => project_stream_test(answer, policy.allow_pictures),
        "events.list" => project_events(answer, policy),
        "events.get" => project_event(answer),
        "events.thumbnail" | "camera.snapshot" => project_picture(answer),
        "alerts.get" | "alerts.set" => project_alerts(answer, policy),
        _ => json!({}),
    }
}

/// Whether the event in `answer` is on a camera `policy` covers.
pub fn event_allowed(answer: &Value, policy: &McpPolicy) -> bool {
    event_camera_allowed(answer, policy)
}

#[cfg(test)]
mod confirmation_tests;
#[cfg(test)]
mod tests;
