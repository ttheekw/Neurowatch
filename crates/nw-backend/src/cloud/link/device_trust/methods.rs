//! The parameters and results of the `devices.*` methods.
//!
//! Every result travels in a sealed reply, whose plaintext also carries the
//! head statement of the list as it is after the request.
//!
//! - `devices.pair`: the parameters are a
//!   [`super::PairingRequest`]; the result is
//!   `{"confirm","sealing","device"}` ([`PairResult`]): the confirmation MAC
//!   over the head in the same reply, the recorder's current sealing-key
//!   statement and the new device as `devices.list` shows it.
//! - `devices.apply`: the parameters are `{"ops":[{"o","sig"},...]}`
//!   ([`ApplyParams`]), 1 to [`MAX_APPLY_OPS`] signed operations applied in
//!   order; one that is refused does not stop the ones after it. The result
//!   is `{"results":[{"op_id","result"},...]}` ([`ApplyResult`]), one item
//!   per operation in the same order, `result` being `accept`, `no_change`
//!   or the operation's error code and `op_id` null when `o` could not be
//!   read. The cloud's relay sends its unsigned operations the same way,
//!   unsealed, as `{"ops":[{"o"},...]}`, and gets the same result.
//! - `devices.list`: no parameters (`{}`); the result is
//!   `{"devices":[...],"head"}` ([`ListResult`]), each device as
//!   [`ListedDevice`]. Owners, admins and the recovery key see every
//!   device; viewers see their own user's.

use serde_json::{json, Map, Value};

use super::log::HeadStatement;
use super::ops::{DeviceRecord, OpError, Operation, SignedOp};
use super::sealing_key::SealingKeyStatement;
use super::wire;
use super::{DeviceKind, DeviceRole};
use crate::cloud::mcp_policy::McpPolicy;

/// Most operations in one `devices.apply`.
pub const MAX_APPLY_OPS: usize = 16;

const LISTED_KEYS: [&str; 9] = [
    "device_id",
    "pub",
    "kind",
    "role",
    "user_id",
    "label",
    "added_at",
    "added_by",
    "expires_at",
];

/// An assistant's (`kind: "mcp"`) listing has two more keys.
const LISTED_MCP_KEYS: [&str; 11] = [
    "device_id",
    "pub",
    "kind",
    "role",
    "user_id",
    "label",
    "added_at",
    "added_by",
    "expires_at",
    "policy",
    "first_added_at",
];

fn malformed<T>() -> Result<T, OpError> {
    Err(OpError::Malformed)
}

fn get_opt_str(map: &Map<String, Value>, key: &str) -> Result<Option<String>, OpError> {
    match map.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        _ => malformed(),
    }
}

fn get_opt_u64(map: &Map<String, Value>, key: &str) -> Result<Option<u64>, OpError> {
    match map.get(key) {
        Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or(OpError::Malformed),
        None => malformed(),
    }
}

/// One device as `devices.list` and `devices.pair` show it:
/// `{"device_id","pub","kind","role","user_id","label","added_at",
/// "added_by":{"origin","device_id","user_id"},"expires_at"}`, and for an
/// assistant (`kind: "mcp"`) also `"policy"` and `"first_added_at"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedDevice {
    pub device_id: String,
    pub public: [u8; 32],
    pub kind: DeviceKind,
    /// `None` only for a recovery key.
    pub role: Option<DeviceRole>,
    pub user_id: String,
    pub label: String,
    pub added_at: u64,
    /// `device`, `recovery`, `local` or `relay`.
    pub added_by_origin: String,
    pub added_by_device_id: Option<String>,
    pub added_by_user_id: Option<String>,
    pub expires_at: Option<u64>,
    /// An assistant's policy and first approval time; `None` for every
    /// other kind.
    pub assistant: Option<ListedAssistant>,
}

/// What `devices.list` adds for an assistant device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedAssistant {
    pub policy: Value,
    pub first_added_at: u64,
}

impl ListedDevice {
    pub fn from_record(record: &DeviceRecord) -> Self {
        Self {
            device_id: record.device_id.clone(),
            public: record.public,
            kind: record.kind,
            role: record.role,
            user_id: record.user_id.clone(),
            label: record.label.clone(),
            added_at: record.added_at,
            added_by_origin: record.added_by.origin.as_str().to_owned(),
            added_by_device_id: record
                .added_by
                .approver
                .map(|public| wire::device_id(&public)),
            added_by_user_id: record.added_by.approver_user_id.clone(),
            expires_at: record.expires_at,
            assistant: (record.kind == DeviceKind::Mcp).then(|| ListedAssistant {
                policy: record.policy.clone(),
                first_added_at: record.first_added_at,
            }),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "device_id": self.device_id,
            "pub": wire::b64(&self.public),
            "kind": self.kind.as_str(),
            "role": self.role.map(DeviceRole::as_str),
            "user_id": self.user_id,
            "label": self.label,
            "added_at": self.added_at,
            "added_by": {
                "origin": self.added_by_origin,
                "device_id": self.added_by_device_id,
                "user_id": self.added_by_user_id,
            },
            "expires_at": self.expires_at,
        });
        if let (Some(assistant), Some(map)) = (&self.assistant, value.as_object_mut()) {
            map.insert("policy".into(), assistant.policy.clone());
            map.insert("first_added_at".into(), assistant.first_added_at.into());
        }
        value
    }

    /// Strict, as a browser reads it; `device_id` must be the key's.
    pub fn from_json(value: &Value) -> Result<Self, OpError> {
        let map = value.as_object().ok_or(OpError::Malformed)?;
        let kind = DeviceKind::parse(wire::get_str(map, "kind")?).ok_or(OpError::Malformed)?;
        let assistant = if kind == DeviceKind::Mcp {
            wire::exact_keys(map, &LISTED_MCP_KEYS)?;
            let policy = map.get("policy").ok_or(OpError::Malformed)?;
            // A listed policy is one already on the list: read by its
            // stored shape, never by today's admission rules.
            McpPolicy::from_stored_v1(policy).map_err(|_| OpError::Malformed)?;
            Some(ListedAssistant {
                policy: policy.clone(),
                first_added_at: wire::get_u64(map, "first_added_at")?,
            })
        } else {
            wire::exact_keys(map, &LISTED_KEYS)?;
            None
        };
        let added_by = map
            .get("added_by")
            .and_then(Value::as_object)
            .ok_or(OpError::Malformed)?;
        wire::exact_keys(added_by, &["origin", "device_id", "user_id"])?;
        let public: [u8; 32] = wire::get_b64(map, "pub")?;
        let device_id = wire::get_str(map, "device_id")?.to_owned();
        if device_id != wire::device_id(&public) {
            return malformed();
        }
        let role = match get_opt_str(map, "role")? {
            None => None,
            Some(text) => Some(DeviceRole::parse(&text).ok_or(OpError::Malformed)?),
        };
        Ok(Self {
            device_id,
            public,
            kind,
            role,
            user_id: wire::get_str(map, "user_id")?.to_owned(),
            label: wire::get_str(map, "label")?.to_owned(),
            added_at: wire::get_u64(map, "added_at")?,
            added_by_origin: wire::get_str(added_by, "origin")?.to_owned(),
            added_by_device_id: get_opt_str(added_by, "device_id")?,
            added_by_user_id: get_opt_str(added_by, "user_id")?,
            expires_at: get_opt_u64(map, "expires_at")?,
            assistant,
        })
    }
}

/// The result of a `devices.pair` that added the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairResult {
    /// The confirmation MAC over the head sent in the same reply.
    pub confirm: [u8; 32],
    pub sealing: SealingKeyStatement,
    pub device: ListedDevice,
}

impl PairResult {
    pub fn to_json(&self) -> Value {
        json!({
            "confirm": wire::b64(&self.confirm),
            "sealing": self.sealing.to_json(),
            "device": self.device.to_json(),
        })
    }

    /// Strict: exactly `confirm`, `sealing`, `device`.
    pub fn from_json(value: &Value) -> Result<Self, OpError> {
        let map = value.as_object().ok_or(OpError::Malformed)?;
        wire::exact_keys(map, &["confirm", "sealing", "device"])?;
        let sealing = map.get("sealing").ok_or(OpError::Malformed)?;
        let device = map.get("device").ok_or(OpError::Malformed)?;
        Ok(Self {
            confirm: wire::get_b64(map, "confirm")?,
            sealing: SealingKeyStatement::from_json(sealing).map_err(|_| OpError::Malformed)?,
            device: ListedDevice::from_json(device)?,
        })
    }
}

/// One operation of a `devices.apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyItem {
    /// `{"o","sig"}` from a device or the recovery key, in a sealed request.
    Signed(SignedOp),
    /// `{"o"}` from the cloud's relay, unsealed.
    Relay(String),
}

impl ApplyItem {
    pub fn o(&self) -> &str {
        match self {
            Self::Signed(signed) => &signed.o,
            Self::Relay(o) => o,
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Signed(signed) => signed.to_json(),
            Self::Relay(o) => json!({"o": o}),
        }
    }
}

/// The parameters of a `devices.apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyParams {
    pub ops: Vec<ApplyItem>,
}

impl ApplyParams {
    /// Strict: exactly `ops`, 1 to [`MAX_APPLY_OPS`] items, each
    /// `{"o","sig"}` (`signed`) or `{"o"}` (from the relay).
    pub fn from_params(params: &Map<String, Value>, signed: bool) -> Result<Self, OpError> {
        wire::exact_keys(params, &["ops"])?;
        let items = params
            .get("ops")
            .and_then(Value::as_array)
            .ok_or(OpError::Malformed)?;
        if items.is_empty() || items.len() > MAX_APPLY_OPS {
            return malformed();
        }
        let ops = items
            .iter()
            .map(|item| {
                if signed {
                    SignedOp::from_json(item).map(ApplyItem::Signed)
                } else {
                    let map = item.as_object().ok_or(OpError::Malformed)?;
                    wire::exact_keys(map, &["o"])?;
                    Ok(ApplyItem::Relay(wire::get_str(map, "o")?.to_owned()))
                }
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { ops })
    }

    pub fn to_json(&self) -> Value {
        json!({"ops": self.ops.iter().map(ApplyItem::to_json).collect::<Vec<_>>()})
    }
}

/// What happened to one operation of a `devices.apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpResult {
    /// The operation's `op_id`, or `None` when `o` could not be read.
    pub op_id: Option<[u8; 16]>,
    /// `accept`, `no_change` or an error code.
    pub result: String,
}

impl OpResult {
    /// The result for `o` with `outcome` (`accept`, `no_change` or an error
    /// code).
    pub fn for_op(o: &str, outcome: &str) -> Self {
        Self {
            op_id: Operation::parse(o).ok().map(|op| op.op_id),
            result: outcome.to_owned(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "op_id": self.op_id.map(|op_id| wire::b64(&op_id)),
            "result": self.result,
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, OpError> {
        let map = value.as_object().ok_or(OpError::Malformed)?;
        wire::exact_keys(map, &["op_id", "result"])?;
        let op_id = match get_opt_str(map, "op_id")? {
            None => None,
            Some(text) => Some(wire::unb64_array(&text)?),
        };
        Ok(Self {
            op_id,
            result: wire::get_str(map, "result")?.to_owned(),
        })
    }
}

/// The result of a `devices.apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyResult {
    pub results: Vec<OpResult>,
}

impl ApplyResult {
    pub fn to_json(&self) -> Value {
        json!({"results": self.results.iter().map(OpResult::to_json).collect::<Vec<_>>()})
    }

    pub fn from_json(value: &Value) -> Result<Self, OpError> {
        let map = value.as_object().ok_or(OpError::Malformed)?;
        wire::exact_keys(map, &["results"])?;
        let results = map
            .get("results")
            .and_then(Value::as_array)
            .ok_or(OpError::Malformed)?
            .iter()
            .map(OpResult::from_json)
            .collect::<Result<_, _>>()?;
        Ok(Self { results })
    }
}

/// The parameters of a `devices.list`: none.
pub fn check_list_params(params: &Map<String, Value>) -> Result<(), OpError> {
    if params.is_empty() {
        Ok(())
    } else {
        malformed()
    }
}

/// The result of a `devices.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListResult {
    pub devices: Vec<ListedDevice>,
    pub head: HeadStatement,
}

impl ListResult {
    pub fn to_json(&self) -> Value {
        json!({
            "devices": self.devices.iter().map(ListedDevice::to_json).collect::<Vec<_>>(),
            "head": self.head.to_json(),
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, OpError> {
        let map = value.as_object().ok_or(OpError::Malformed)?;
        wire::exact_keys(map, &["devices", "head"])?;
        let devices = map
            .get("devices")
            .and_then(Value::as_array)
            .ok_or(OpError::Malformed)?
            .iter()
            .map(ListedDevice::from_json)
            .collect::<Result<_, _>>()?;
        let head = map.get("head").ok_or(OpError::Malformed)?;
        Ok(Self {
            devices,
            head: HeadStatement::from_json(head).map_err(|_| OpError::Malformed)?,
        })
    }
}
