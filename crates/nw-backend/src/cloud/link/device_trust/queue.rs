//! Device-list operations NeuroWatch Cloud keeps for a recorder that was
//! offline when they were made, and the recorder's answers.
//!
//! The portal keeps two kinds, per recorder:
//!
//! - **signed**: `{"o","sig"}` exactly as an approved device (allowed to
//!   make that change by the same role rules as an online change) or the
//!   recovery key signed it (approvals, removals, role changes, recovery
//!   keys); the portal cannot make or change one;
//! - **relay**: `{"o"}`, the relay's own unsigned operation
//!   (`signer: "relay"`): remove a browser or phone, remove a user's
//!   devices, lower a role. The portal writes it for the list the recorder
//!   names when it pulls.
//!
//! The exchange, each request a signed node proof:
//!
//! - `POST /v1/nodes/{node_id}/device-operations/pull` (operation
//!   `device_ops_pull`) with `"list"`: the current list id, base64url (22
//!   characters), and `"device_trust"`: the list's signed statement
//!   `{"rn","sealing","head"}` exactly as the configuration pull carries
//!   it, as it is before the batch (left out while the list cannot be
//!   used). The answer is `{"signed":[{"o","sig"},...],
//!   "relay":[{"o"},...]}`, at most [`MAX_PULLED_OPS`] of each; other keys
//!   are ignored. An operation is held for the recorder's answer for two
//!   minutes, then handed out again.
//! - `POST /v1/nodes/{node_id}/device-operations/results` (operation
//!   `device_ops_result`) with `"results":[{"op_id","result"},...]`, 1 to
//!   [`MAX_RESULTS`] items, `op_id` base64url (22 characters) or null when
//!   `o` names none, `result` `accept`, `no_change` or the recorder's error
//!   code (`^[a-z][a-z0-9_]{0,63}$`), and `"device_trust"` as it is right
//!   after the batch was applied (left out as above). The answer is 204.
//!
//! Both are signed node proofs: `device_trust`, when there, is signed with
//! the rest. A head whose `seq` is lower than one the portal already had
//! for the same list says the recorder's list went back (a disk image put
//! back takes the database and `devices.anchor` back together); the portal
//! can then send again the removals and lowered roles it had had
//! accepted. They are checked as new operations and apply again: only
//! grants have time limits.
//!
//! Each operation is checked exactly as in `devices.apply` (signature,
//! binding to this recorder, its key, organisation and list, unused
//! `op_id`, who may make the change, tombstones, time limits on grants).
//! Within a pull the signed ones are applied first, then the relay's, each
//! kind in the order given: the cloud may only take rights away, so its
//! removals come last and a grant delivered with them cannot undo them.
//! When the signed ones fill their batch ([`MAX_PULLED_OPS`]), more may
//! wait in the next pull, so the relay's are held (neither applied nor
//! answered) until a pull brings fewer signed ones: a relay removal never
//! overtakes an older signed operation still waiting.
//!
//! This module only reads the answer and writes the results; applying the
//! operations and deciding which results to send is the link's job
//! (`devices.rs`).

use serde_json::{json, Value};

use super::methods::{ApplyItem, OpResult};
use super::ops::{OpError, SignedOp, MAX_OP_BYTES};
use super::wire;

/// Most operations of each kind (signed, relay) in one pull. A pull that
/// brings this many of either kind may have left more behind.
pub const MAX_PULLED_OPS: usize = 16;
/// Most results in one report.
pub const MAX_RESULTS: usize = 2 * MAX_PULLED_OPS;
/// Longest result code.
const MAX_CODE_CHARS: usize = 64;

/// One pulled operation: the item to apply, or why it cannot be read, and
/// its `op_id` (read leniently, so even an operation that cannot be read
/// gets an answer the portal can match, when it names one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedOp {
    pub item: Result<ApplyItem, OpError>,
    pub op_id: Option<[u8; 16]>,
}

impl QueuedOp {
    fn signed(value: &Value) -> Self {
        Self {
            item: SignedOp::from_json(value).map(ApplyItem::Signed),
            op_id: op_id_in(value),
        }
    }

    fn relay(value: &Value) -> Self {
        let item = (|| {
            let map = value.as_object().ok_or(OpError::Malformed)?;
            wire::exact_keys(map, &["o"])?;
            Ok(ApplyItem::Relay(wire::get_str(map, "o")?.to_owned()))
        })();
        Self {
            item,
            op_id: op_id_in(value),
        }
    }
}

/// The `op_id` an item's `o` names, if it names one that can be read
/// (16 bytes of base64url), however malformed the rest is.
fn op_id_in(item: &Value) -> Option<[u8; 16]> {
    let o = item.get("o")?.as_str()?;
    op_id_of(o)
}

/// The `op_id` of the operation text `o`, read leniently, in one parse.
/// An `o` longer than [`MAX_OP_BYTES`] is refused anyway, so it is not
/// parsed at all: it names no `op_id`.
pub fn op_id_of(o: &str) -> Option<[u8; 16]> {
    if o.len() > MAX_OP_BYTES {
        return None;
    }
    let value: Value = serde_json::from_str(o).ok()?;
    wire::unb64_array(value.get("op_id")?.as_str()?).ok()
}

/// What one pull brought.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PulledOps {
    pub signed: Vec<QueuedOp>,
    pub relay: Vec<QueuedOp>,
}

impl PulledOps {
    /// The pull answer `{"signed":[...],"relay":[...]}`: both lists must be
    /// there, each at most [`MAX_PULLED_OPS`] long. An item that cannot be
    /// read does not spoil the rest: it is answered with its error.
    pub fn from_json(value: &Value) -> Result<Self, OpError> {
        let map = value.as_object().ok_or(OpError::Malformed)?;
        let list = |key: &str| -> Result<&Vec<Value>, OpError> {
            let items = map
                .get(key)
                .and_then(Value::as_array)
                .ok_or(OpError::Malformed)?;
            if items.len() > MAX_PULLED_OPS {
                return Err(OpError::Malformed);
            }
            Ok(items)
        };
        Ok(Self {
            signed: list("signed")?.iter().map(QueuedOp::signed).collect(),
            relay: list("relay")?.iter().map(QueuedOp::relay).collect(),
        })
    }

    pub fn to_json(&self) -> Value {
        let items = |ops: &[QueuedOp]| -> Vec<Value> {
            ops.iter()
                .filter_map(|op| op.item.as_ref().ok().map(ApplyItem::to_json))
                .collect()
        };
        json!({"signed": items(&self.signed), "relay": items(&self.relay)})
    }

    pub fn len(&self) -> usize {
        self.signed.len() + self.relay.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A full batch of either kind: the portal may hold more.
    pub fn is_full(&self) -> bool {
        self.signed.len() >= MAX_PULLED_OPS || self.relay.len() >= MAX_PULLED_OPS
    }

    /// Every operation in the order it is applied: the signed ones, then
    /// the relay's.
    pub fn in_order(&self) -> impl Iterator<Item = &QueuedOp> {
        self.signed.iter().chain(&self.relay)
    }
}

/// Whether `code` is a result the portal takes: `^[a-z][a-z0-9_]{0,63}$`.
pub fn is_result_code(code: &str) -> bool {
    let mut bytes = code.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && code.len() <= MAX_CODE_CHARS
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The `"results"` of a report: `[{"op_id","result"},...]`, `op_id` null
/// when unknown. `None` for no results or more than [`MAX_RESULTS`], or a
/// result the portal would refuse.
pub fn results_json(results: &[OpResult]) -> Option<Value> {
    if results.is_empty()
        || results.len() > MAX_RESULTS
        || !results.iter().all(|result| is_result_code(&result.result))
    {
        return None;
    }
    Some(Value::Array(
        results.iter().map(OpResult::to_json).collect(),
    ))
}

/// The `"list"` of a pull: the list id as base64url.
pub fn list_json(list: &super::ListId) -> Value {
    Value::String(wire::b64(list))
}

/// Read a results report back, as the portal does (tests).
#[cfg(test)]
pub fn results_from_json(value: &Value) -> Result<Vec<OpResult>, OpError> {
    let items = value.as_array().ok_or(OpError::Malformed)?;
    if items.is_empty() || items.len() > MAX_RESULTS {
        return Err(OpError::Malformed);
    }
    items
        .iter()
        .map(|item| {
            let result = OpResult::from_json(item)?;
            if !is_result_code(&result.result) {
                return Err(OpError::Malformed);
            }
            Ok(result)
        })
        .collect()
}
