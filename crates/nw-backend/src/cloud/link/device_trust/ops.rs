//! Device-list operations: their format, their signature, and the rules
//! the recorder applies when an operation reaches it.
//!
//! Envelope `{"o":"<JSON text>","sig":…}` with
//! `sig = Ed25519(signer, "nw-device-op-v1\0" || SHA-256(o))`. `o` is a
//! strict JSON object with exactly
//! `v, op, op_id, node, node_key, tenant, list, iat, exp, signer, target`,
//! where `list` is the 16-byte id of the list instance (base64url) the
//! operation is for: an operation for an earlier list (before a local
//! reset) or another one is refused with `wrong_list`, whatever its
//! origin. `node`, `tenant` and every `user_id` are 1 to 64 ASCII
//! letters, digits, `-` or `_`. Entries the recorder writes itself
//! (`signer` `"local"` or `"relay"`) carry no signature.
//!
//! The cloud can take rights away but never grant them: the relay may
//! revoke browsers and phones and lower roles, never touch a recovery key,
//! never add, never raise. Granting needs a trusted device, the recovery
//! key, or a local admin at the recorder. Every rule is checked when the
//! operation is applied, against the list as it is then.
//!
//! An operation that would change nothing (revoking a key already revoked,
//! revoking a user with no devices left, setting the role a device already
//! has) gives [`OpOutcome::NoChange`]: it is not logged, not counted
//! towards the entry cap, and its `op_id` is not used up. So a signed
//! `set_role` that changed nothing can be sent again later and then apply,
//! if the list changed in between (the device's role was lowered). It is
//! checked again then, as a new operation: its signer must still be an
//! approved owner, and a raise must still be inside its `exp` (at most 30
//! days after an `iat` at most a day ahead). It can only do what its signer
//! could do at that moment.
//!
//! An owner browser or phone, the recovery key or a local admin may revoke
//! a key that is not on the list: the key gets a tombstone, so it can never
//! be added later. The relay may not (`unknown_device`), and neither may an
//! admin or viewer device (`not_allowed`).
//!
//! # Who may sign what
//!
//! - An owner browser or phone: every operation but `set_backup_key`
//!   (`renew` only for an assistant its own user approved, below).
//! - An admin browser or phone: `add` and `revoke` of viewer browsers and
//!   phones.
//! - Any browser or phone, for its own user: `add` of a browser, phone or
//!   assistant (`mcp`) at its own role or lower, `revoke` of that user's
//!   devices, `set_policy` that narrows that user's assistant's policy
//!   ([`McpPolicy::is_narrower_or_equal`]; a wider one needs an owner), and
//!   `renew` of an assistant that user approved, at the signer's role or
//!   lower.
//! - The recovery key: `add` (not of an assistant) and `revoke`.
//! - An assistant device: nothing, ever.
//! - A local admin: `add` (browsers, phones and assistants), `revoke`,
//!   `set_role`, `set_policy`.
//! - The relay: `revoke` of browsers, phones and assistants,
//!   `revoke_user`, and `set_role` to a lower role; never a recovery key,
//!   never a wider policy, never a later expiry.
//!
//! # Assistant devices
//!
//! `add` of `kind: "mcp"` needs a role, a strict versioned `policy`
//! ([`McpPolicy`]; `policy` is `null` for every other kind) and an
//! `expires_at` with `now < expires_at <= now + 30 days`. The device's
//! `first_added_at` is the time it was added. `renew {pub, expires_at}`
//! needs an assistant on the list, not revoked, that expired at most 7 days
//! ago, a new `expires_at` with `now < expires_at <= now + 30 days` and at
//! most 180 days after `first_added_at`, and a signer of the same user as
//! the device that approved it whose role is at least the assistant's. The
//! same `expires_at` again is `no_change`, as is `set_policy` with the
//! policy the device has.
//!
//! # Admission and replay
//!
//! The checks come in two sets, [`Rules`]:
//!
//! - Replay ([`Rules::Replay`]) is what rebuilding the list from its stored
//!   log checks: the binding (node, node key, organisation, list), the
//!   version, the origin and signer, the signature, that the signer was an
//!   approved device when the entry was applied, who may make the change
//!   (the signer table), unused `op_id`s, that the change is possible
//!   (tombstones, already approved, unknown), reserved operations, and
//!   that the entry changed something. An assistant's policy is read by
//!   its frozen version 1 shape ([`McpPolicy::from_stored_v1`]) and
//!   compared with the frozen [`McpPolicy::narrower_or_equal_v1`], never
//!   against the current method allowlist, camera cap or camera id rule.
//! - Admission ([`Rules::Admission`]) adds the policy for new operations:
//!   label and id rules, the size of `o`, the device and log caps, an
//!   assistant policy's methods, cameras and camera ids
//!   ([`McpPolicy::from_value`]), and the time limits on grants
//!   (lifetime, `exp`, an `iat` at most a day ahead, an `expires_at` still
//!   in the future, an assistant's 30-day approval, 7-day renewal grace and
//!   180-day total).
//!
//! An entry admitted once is always rebuilt, even after the admission
//! policy is tightened. A change to the replay rules needs a new operation
//! version (`o.v`), with entries of the earlier version replayed by the
//! earlier rules.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Map, Value};

use super::log::{ListId, LogOrigin};
use super::wire::{self, WireError, DEVICE_OP_LABEL};
use super::{DeviceKind, DeviceRole, PortalActor};
use crate::cloud::mcp_policy::{
    McpPolicy, MAX_ASSISTANT_LIFETIME_SECS, MAX_ASSISTANT_TOTAL_SECS, RENEW_GRACE_SECS,
};

pub const OP_VERSION: u64 = 1;
/// Longest a granting operation may be valid for (`exp - iat`).
pub const MAX_GRANT_LIFETIME_SECS: u64 = 30 * 86_400;
/// Longest device label, in characters.
pub const MAX_LABEL_CHARS: usize = 64;
/// Most active devices one user may have on a recorder.
pub const MAX_ACTIVE_PER_USER: usize = 20;
/// Most active devices on a recorder.
pub const MAX_ACTIVE_PER_RECORDER: usize = 200;
/// Log entries after which only revokes and downgrades are accepted.
pub const MAX_LOG_ENTRIES: u64 = 10_000;
/// Largest `o` text.
pub const MAX_OP_BYTES: usize = 8 * 1024;
/// How far ahead of the recorder's clock a granting operation's `iat` may
/// be (a day, for clocks that are off).
pub const MAX_FUTURE_IAT_SECS: u64 = 86_400;

/// Which checks apply: see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rules {
    /// A new operation reaching the recorder: every check.
    Admission,
    /// A stored entry while rebuilding the list: no admission policy.
    Replay,
}

impl Rules {
    fn admits(self) -> bool {
        self == Self::Admission
    }
}

const OP_KEYS: [&str; 11] = [
    "v", "op", "op_id", "node", "node_key", "tenant", "list", "iat", "exp", "signer", "target",
];
const ADD_KEYS: [&str; 7] = [
    "pub",
    "kind",
    "user_id",
    "role",
    "label",
    "policy",
    "expires_at",
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpError {
    #[error("the operation is malformed")]
    Malformed,
    #[error("the operation has a duplicate JSON key")]
    DuplicateKey,
    #[error("the operation has an unknown version")]
    Version,
    #[error("the operation is for another recorder")]
    WrongNode,
    #[error("the operation is for another recorder key")]
    WrongNodeKey,
    #[error("the operation is for another organisation")]
    WrongTenant,
    #[error("the operation is for an earlier or another device list")]
    WrongList,
    #[error("a node, tenant or user id is not 1 to 64 letters, digits, '-' or '_'")]
    InvalidId,
    #[error("this operation is not available yet")]
    Reserved,
    #[error("the operation's signature does not verify")]
    BadSignature,
    #[error("the key is not usable")]
    BadKey,
    #[error("this operation was already applied")]
    ReplayedOp,
    #[error("the operation has expired")]
    Expired,
    #[error("the operation's lifetime is invalid")]
    Lifetime,
    #[error("the signer is not an approved device")]
    SignerNotApproved,
    #[error("the signer may not make this change")]
    NotAllowed,
    #[error("a device may not raise its own role")]
    RaisesOwnRole,
    #[error("this key was revoked and cannot be added again")]
    Tombstoned,
    #[error("this device is already approved")]
    AlreadyActive,
    #[error("no such device")]
    UnknownDevice,
    #[error("the operation's target is invalid")]
    InvalidTarget,
    #[error("the device label is invalid")]
    Label,
    #[error("this user has the most devices allowed")]
    UserCap,
    #[error("this recorder has the most devices allowed")]
    RecorderCap,
    #[error("the device list is full; only removals and lower roles are accepted")]
    LogFull,
    #[error("the operation's signer does not match where it came from")]
    WrongOrigin,
    #[error("the operation was issued more than a day ahead of the recorder's clock")]
    FutureIat,
    #[error("the assistant's policy is invalid")]
    Policy,
    #[error("the assistant's expiry is outside what the recorder allows")]
    Expiry,
    #[error("the assistant expired too long ago to be renewed")]
    TooLate,
}

impl OpError {
    /// A stable code for fixtures, replies and logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::DuplicateKey => "duplicate_key",
            Self::Version => "version",
            Self::WrongNode => "wrong_node",
            Self::WrongNodeKey => "wrong_node_key",
            Self::WrongTenant => "wrong_tenant",
            Self::WrongList => "wrong_list",
            Self::InvalidId => "invalid_id",
            Self::Reserved => "reserved",
            Self::BadSignature => "bad_signature",
            Self::BadKey => "bad_key",
            Self::ReplayedOp => "replayed_op",
            Self::Expired => "expired",
            Self::Lifetime => "lifetime",
            Self::SignerNotApproved => "signer_not_approved",
            Self::NotAllowed => "not_allowed",
            Self::RaisesOwnRole => "raises_own_role",
            Self::Tombstoned => "tombstoned",
            Self::AlreadyActive => "already_active",
            Self::UnknownDevice => "unknown_device",
            Self::InvalidTarget => "invalid_target",
            Self::Label => "label",
            Self::UserCap => "user_cap",
            Self::RecorderCap => "recorder_cap",
            Self::LogFull => "log_full",
            Self::WrongOrigin => "wrong_origin",
            Self::FutureIat => "future_iat",
            Self::Policy => "policy",
            Self::Expiry => "expiry",
            Self::TooLate => "too_late",
        }
    }
}

impl From<WireError> for OpError {
    fn from(error: WireError) -> Self {
        match error {
            WireError::DuplicateKey => Self::DuplicateKey,
            WireError::BadKey => Self::BadKey,
            WireError::BadSignature => Self::BadSignature,
            _ => Self::Malformed,
        }
    }
}

/// The operation names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpKind {
    Add,
    Revoke,
    RevokeUser,
    SetRole,
    SetPolicy,
    Renew,
    SetBackupKey,
}

impl OpKind {
    pub const ALL: [Self; 7] = [
        Self::Add,
        Self::Revoke,
        Self::RevokeUser,
        Self::SetRole,
        Self::SetPolicy,
        Self::Renew,
        Self::SetBackupKey,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Revoke => "revoke",
            Self::RevokeUser => "revoke_user",
            Self::SetRole => "set_role",
            Self::SetPolicy => "set_policy",
            Self::Renew => "renew",
            Self::SetBackupKey => "set_backup_key",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// Who wrote an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpSigner {
    /// A device or recovery key (its Ed25519 public key).
    Device([u8; 32]),
    /// A local admin at the recorder.
    Local,
    /// The cloud's relay, unsigned (only the narrow relay rules apply).
    Relay,
}

impl OpSigner {
    fn to_json(self) -> Value {
        match self {
            Self::Device(public) => Value::String(wire::b64(&public)),
            Self::Local => Value::String("local".into()),
            Self::Relay => Value::String("relay".into()),
        }
    }

    fn parse(text: &str) -> Result<Self, OpError> {
        match text {
            "local" => Ok(Self::Local),
            "relay" => Ok(Self::Relay),
            other => Ok(Self::Device(wire::unb64_array(other)?)),
        }
    }
}

/// `add`'s target.
#[derive(Debug, Clone, PartialEq)]
pub struct AddTarget {
    pub public: [u8; 32],
    pub kind: DeviceKind,
    pub user_id: String,
    /// `None` for a recovery key.
    pub role: Option<DeviceRole>,
    pub label: String,
    /// An assistant's policy ([`McpPolicy`]); null for every other kind.
    pub policy: Value,
    pub expires_at: Option<u64>,
}

/// What an operation acts on.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Add(AddTarget),
    Revoke {
        public: [u8; 32],
    },
    RevokeUser {
        user_id: String,
    },
    SetRole {
        public: [u8; 32],
        role: DeviceRole,
    },
    /// An assistant's new policy.
    SetPolicy {
        public: [u8; 32],
        policy: Value,
    },
    /// An assistant's new expiry.
    Renew {
        public: [u8; 32],
        expires_at: u64,
    },
    /// Reserved.
    SetBackupKey {
        x25519_pub: [u8; 32],
        key_fp: String,
    },
}

impl Target {
    pub fn kind(&self) -> OpKind {
        match self {
            Self::Add(_) => OpKind::Add,
            Self::Revoke { .. } => OpKind::Revoke,
            Self::RevokeUser { .. } => OpKind::RevokeUser,
            Self::SetRole { .. } => OpKind::SetRole,
            Self::SetPolicy { .. } => OpKind::SetPolicy,
            Self::Renew { .. } => OpKind::Renew,
            Self::SetBackupKey { .. } => OpKind::SetBackupKey,
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Add(add) => json!({
                "pub": wire::b64(&add.public),
                "kind": add.kind.as_str(),
                "user_id": add.user_id,
                "role": add.role.map(DeviceRole::as_str),
                "label": add.label,
                "policy": add.policy,
                "expires_at": add.expires_at,
            }),
            Self::Revoke { public } => json!({"pub": wire::b64(public)}),
            Self::RevokeUser { user_id } => json!({"user_id": user_id}),
            Self::SetRole { public, role } => {
                json!({"pub": wire::b64(public), "role": role.as_str()})
            }
            Self::SetPolicy { public, policy } => {
                json!({"pub": wire::b64(public), "policy": policy})
            }
            Self::Renew { public, expires_at } => {
                json!({"pub": wire::b64(public), "expires_at": expires_at})
            }
            Self::SetBackupKey { x25519_pub, key_fp } => {
                json!({"x25519_pub": wire::b64(x25519_pub), "key_fp": key_fp})
            }
        }
    }

    fn parse(kind: OpKind, map: &Map<String, Value>, rules: Rules) -> Result<Self, OpError> {
        match kind {
            OpKind::Add => {
                wire::exact_keys(map, &ADD_KEYS)?;
                let kind =
                    DeviceKind::parse(wire::get_str(map, "kind")?).ok_or(OpError::Malformed)?;
                let role = match map.get("role") {
                    Some(Value::Null) => None,
                    Some(Value::String(text)) => {
                        Some(DeviceRole::parse(text).ok_or(OpError::Malformed)?)
                    }
                    _ => return Err(OpError::Malformed),
                };
                let expires_at = match map.get("expires_at") {
                    Some(Value::Null) => None,
                    Some(value) => Some(value.as_u64().ok_or(OpError::Malformed)?),
                    None => return Err(OpError::Malformed),
                };
                Ok(Self::Add(AddTarget {
                    public: wire::get_b64(map, "pub")?,
                    kind,
                    user_id: get_id(map, "user_id", rules)?,
                    role,
                    label: wire::get_str(map, "label")?.to_owned(),
                    policy: map.get("policy").cloned().unwrap_or(Value::Null),
                    expires_at,
                }))
            }
            OpKind::Revoke => {
                wire::exact_keys(map, &["pub"])?;
                Ok(Self::Revoke {
                    public: wire::get_b64(map, "pub")?,
                })
            }
            OpKind::RevokeUser => {
                wire::exact_keys(map, &["user_id"])?;
                Ok(Self::RevokeUser {
                    user_id: get_id(map, "user_id", rules)?,
                })
            }
            OpKind::SetRole => {
                wire::exact_keys(map, &["pub", "role"])?;
                Ok(Self::SetRole {
                    public: wire::get_b64(map, "pub")?,
                    role: DeviceRole::parse(wire::get_str(map, "role")?)
                        .ok_or(OpError::Malformed)?,
                })
            }
            OpKind::SetPolicy => {
                wire::exact_keys(map, &["pub", "policy"])?;
                Ok(Self::SetPolicy {
                    public: wire::get_b64(map, "pub")?,
                    policy: map.get("policy").cloned().unwrap_or(Value::Null),
                })
            }
            OpKind::Renew => {
                wire::exact_keys(map, &["pub", "expires_at"])?;
                Ok(Self::Renew {
                    public: wire::get_b64(map, "pub")?,
                    expires_at: wire::get_u64(map, "expires_at")?,
                })
            }
            OpKind::SetBackupKey => {
                wire::exact_keys(map, &["x25519_pub", "key_fp"])?;
                Ok(Self::SetBackupKey {
                    x25519_pub: wire::get_b64(map, "x25519_pub")?,
                    key_fp: wire::get_str(map, "key_fp")?.to_owned(),
                })
            }
        }
    }
}

/// A string field that must be an id (see [`wire::is_valid_id`]) when an
/// operation is admitted; any string when a stored one is replayed.
fn get_id(map: &Map<String, Value>, key: &str, rules: Rules) -> Result<String, OpError> {
    let id = wire::get_str(map, key)?;
    if !rules.admits() || wire::is_valid_id(id) {
        Ok(id.to_owned())
    } else {
        Err(OpError::InvalidId)
    }
}

/// A parsed operation (`o`).
#[derive(Debug, Clone, PartialEq)]
pub struct Operation {
    pub op_id: [u8; 16],
    pub node: String,
    /// `SHA-256(IK)` of the recorder.
    pub node_key: [u8; 32],
    pub tenant: String,
    /// The list instance the operation is for.
    pub list: ListId,
    pub iat: u64,
    pub exp: u64,
    pub signer: OpSigner,
    pub target: Target,
}

impl Operation {
    pub fn kind(&self) -> OpKind {
        self.target.kind()
    }

    /// Defined but not accepted yet: `set_backup_key`.
    pub fn is_reserved(&self) -> bool {
        matches!(self.target, Target::SetBackupKey { .. })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "v": OP_VERSION,
            "op": self.kind().as_str(),
            "op_id": wire::b64(&self.op_id),
            "node": self.node,
            "node_key": wire::b64(&self.node_key),
            "tenant": self.tenant,
            "list": wire::b64(&self.list),
            "iat": self.iat,
            "exp": self.exp,
            "signer": self.signer.to_json(),
            "target": self.target.to_json(),
        })
    }

    /// `o` as written (keys in byte order).
    pub fn to_text(&self) -> String {
        wire::canonical_text(&self.to_json())
    }

    /// Strict parse of `o` as a new operation.
    pub fn parse(o: &str) -> Result<Self, OpError> {
        Self::parse_with(o, Rules::Admission)
    }

    /// Strict parse of `o`; the size and id rules only apply on admission.
    pub fn parse_with(o: &str, rules: Rules) -> Result<Self, OpError> {
        if rules.admits() && o.len() > MAX_OP_BYTES {
            return Err(OpError::Malformed);
        }
        let map = wire::parse_strict_object(o)?;
        wire::exact_keys(&map, &OP_KEYS)?;
        if wire::get_u64(&map, "v")? != OP_VERSION {
            return Err(OpError::Version);
        }
        let kind = OpKind::parse(wire::get_str(&map, "op")?).ok_or(OpError::Malformed)?;
        let target = map
            .get("target")
            .and_then(Value::as_object)
            .ok_or(OpError::Malformed)?;
        Ok(Self {
            op_id: wire::get_b64(&map, "op_id")?,
            node: get_id(&map, "node", rules)?,
            node_key: wire::get_b64(&map, "node_key")?,
            tenant: get_id(&map, "tenant", rules)?,
            list: wire::get_b64(&map, "list")?,
            iat: wire::get_u64(&map, "iat")?,
            exp: wire::get_u64(&map, "exp")?,
            signer: OpSigner::parse(wire::get_str(&map, "signer")?)?,
            target: Target::parse(kind, target, rules)?,
        })
    }

    /// Sign with `key`, which must be the operation's `signer`.
    pub fn sign(&self, key: &SigningKey) -> Result<SignedOp, OpError> {
        let public = key.verifying_key().to_bytes();
        if self.signer != OpSigner::Device(public) {
            return Err(OpError::WrongOrigin);
        }
        let o = self.to_text();
        let sig = key.sign(&SignedOp::signing_bytes(&o)).to_bytes();
        Ok(SignedOp { o, sig })
    }
}

/// A device-signed operation as sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedOp {
    pub o: String,
    pub sig: [u8; 64],
}

impl SignedOp {
    /// `"nw-device-op-v1\0" || SHA-256(o)`.
    pub fn signing_bytes(o: &str) -> Vec<u8> {
        let mut out = DEVICE_OP_LABEL.to_vec();
        out.extend_from_slice(&wire::sha256(&[o.as_bytes()]));
        out
    }

    pub fn to_json(&self) -> Value {
        json!({"o": self.o, "sig": wire::b64(&self.sig)})
    }

    /// Strict: exactly `o` and `sig`.
    pub fn from_json(value: &Value) -> Result<Self, OpError> {
        let map = value.as_object().ok_or(OpError::Malformed)?;
        wire::exact_keys(map, &["o", "sig"])?;
        Ok(Self {
            o: wire::get_str(map, "o")?.to_owned(),
            sig: wire::get_b64(map, "sig")?,
        })
    }

    /// [`Self::from_json`] of JSON text, refusing duplicate keys.
    pub fn parse_text(text: &str) -> Result<Self, OpError> {
        Self::from_json(&wire::parse_strict_json(text)?)
    }
}

/// How a device came onto the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedBy {
    pub origin: LogOrigin,
    /// The approving device or recovery key (none for local pairing).
    pub approver: Option<[u8; 32]>,
    pub approver_user_id: Option<String>,
}

/// One approved device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRecord {
    pub public: [u8; 32],
    pub device_id: String,
    pub kind: DeviceKind,
    /// `None` only for a recovery key.
    pub role: Option<DeviceRole>,
    pub user_id: String,
    /// Plain text, at most 64 characters.
    pub label: String,
    pub added_at: u64,
    pub added_by: AddedBy,
    pub expires_at: Option<u64>,
    /// When the device was first added (its `add`'s `applied_at`): an
    /// assistant's renewals end 180 days after it.
    pub first_added_at: u64,
    /// An assistant's policy as stored ([`McpPolicy::to_value`]); null for
    /// every other kind.
    pub policy: Value,
}

impl DeviceRecord {
    pub fn is_expired(&self, now: u64) -> bool {
        self.expires_at.is_some_and(|expires| now >= expires)
    }

    /// The record as `devices.list` returns it (an assistant's with its
    /// `policy` and `first_added_at`).
    pub fn to_json(&self) -> Value {
        super::methods::ListedDevice::from_record(self).to_json()
    }
}

/// What an applied operation changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Added {
        public: [u8; 32],
    },
    Revoked {
        publics: Vec<[u8; 32]>,
    },
    RoleChanged {
        public: [u8; 32],
        from: DeviceRole,
        to: DeviceRole,
    },
    /// An assistant's policy changed.
    PolicyChanged {
        public: [u8; 32],
    },
    /// An assistant's expiry moved from `from` to `to`.
    Renewed {
        public: [u8; 32],
        from: Option<u64>,
        to: u64,
    },
}

/// An accepted operation that changed the list, ready to be appended to
/// the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub origin: LogOrigin,
    pub o: String,
    /// Empty for local and relay entries.
    pub sig: Vec<u8>,
    /// The time it was applied at (the recorder's non-decreasing clock).
    pub applied_at: u64,
    pub change: Change,
}

/// What an accepted operation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpOutcome {
    /// The list changed.
    Applied(Applied),
    /// Valid, but the list is already as asked (a key already revoked, a
    /// user with no devices left, the role a device already has). The
    /// list, the entry count and the used `op_id`s are unchanged.
    NoChange,
}

impl OpOutcome {
    /// The change, if there was one.
    pub fn applied(self) -> Option<Applied> {
        match self {
            Self::Applied(applied) => Some(applied),
            Self::NoChange => None,
        }
    }

    pub fn is_no_change(&self) -> bool {
        matches!(self, Self::NoChange)
    }

    /// `accept` or `no_change`, as fixtures and per-operation results
    /// name them.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Applied(_) => "accept",
            Self::NoChange => "no_change",
        }
    }
}

/// Who is applying an operation.
enum Actor {
    Device(Box<DeviceRecord>),
    Local,
    Relay,
}

impl Actor {
    fn origin(&self) -> LogOrigin {
        match self {
            Self::Device(signer) if signer.kind == DeviceKind::Recovery => LogOrigin::Recovery,
            Self::Device(_) => LogOrigin::Device,
            Self::Local => LogOrigin::Local,
            Self::Relay => LogOrigin::Relay,
        }
    }

    fn owner_device(&self) -> bool {
        matches!(self, Self::Device(signer)
            if signer.kind.is_interactive() && signer.role == Some(DeviceRole::Owner))
    }
}

/// What an accepted operation will do.
enum Plan {
    Add(Box<DeviceRecord>),
    Revoke(Vec<[u8; 32]>),
    SetRole {
        public: [u8; 32],
        from: DeviceRole,
        to: DeviceRole,
    },
    SetPolicy {
        public: [u8; 32],
        policy: Value,
    },
    Renew {
        public: [u8; 32],
        from: Option<u64>,
        to: u64,
    },
    Nothing,
}

/// A recorder's list of approved devices, as rebuilt from its log.
#[derive(Debug, Clone)]
pub struct DeviceState {
    node_id: String,
    node_key: [u8; 32],
    tenant: String,
    list_id: ListId,
    active: BTreeMap<[u8; 32], DeviceRecord>,
    /// Revoked keys (tombstones), kept forever with their last record.
    revoked: BTreeMap<[u8; 32], DeviceRecord>,
    /// Tombstones of keys that were revoked without ever being on the list.
    revoked_unknown: BTreeSet<[u8; 32]>,
    op_ids: HashSet<[u8; 16]>,
    entries: u64,
    highest_time: u64,
}

impl DeviceState {
    /// An empty list `list_id` for the link `node_id` with identity key
    /// `ik_pub` in organisation `tenant`.
    pub fn new(node_id: &str, ik_pub: &[u8; 32], tenant: &str, list_id: ListId) -> Self {
        Self {
            node_id: node_id.to_owned(),
            node_key: node_key(ik_pub),
            tenant: tenant.to_owned(),
            list_id,
            active: BTreeMap::new(),
            revoked: BTreeMap::new(),
            revoked_unknown: BTreeSet::new(),
            op_ids: HashSet::new(),
            entries: 0,
            highest_time: 0,
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn node_key(&self) -> &[u8; 32] {
        &self.node_key
    }

    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    /// The list instance every operation must name.
    pub fn list_id(&self) -> &ListId {
        &self.list_id
    }

    /// How many operations changed the list (operations that changed
    /// nothing are not counted).
    pub fn entries(&self) -> u64 {
        self.entries
    }

    /// The recorder's clock for device rules: `max(now, highest time
    /// applied)`, so a clock set back cannot revive an expired grant. The
    /// link passes this computer's own time as `now`, never the
    /// cloud-corrected one.
    pub fn clock(&self, now: u64) -> u64 {
        now.max(self.highest_time)
    }

    /// Record a time persisted elsewhere (the link state), so the clock
    /// never goes below it.
    pub fn observe_time(&mut self, persisted: u64) {
        self.highest_time = self.highest_time.max(persisted);
    }

    /// An approved, unexpired device.
    pub fn lookup_active_device(&self, public: &[u8; 32], now: u64) -> Option<&DeviceRecord> {
        let now = self.clock(now);
        self.active
            .get(public)
            .filter(|record| !record.is_expired(now))
    }

    /// A device on the list, expired or not (so an expired assistant can
    /// be told `device_expired`).
    pub fn lookup_listed_device(&self, public: &[u8; 32]) -> Option<&DeviceRecord> {
        self.active.get(public)
    }

    pub fn is_tombstoned(&self, public: &[u8; 32]) -> bool {
        self.revoked.contains_key(public) || self.revoked_unknown.contains(public)
    }

    /// The time of the last change (0 for an empty list).
    pub fn highest_time(&self) -> u64 {
        self.highest_time
    }

    pub fn knows_op_id(&self, op_id: &[u8; 16]) -> bool {
        self.op_ids.contains(op_id)
    }

    /// Put `record` on the list without an operation: only for tests.
    #[cfg(test)]
    pub(crate) fn insert_for_test(&mut self, record: DeviceRecord) {
        self.active.insert(record.public, record);
    }

    /// Every device on the list (expired ones included, so they can be
    /// revoked).
    pub fn devices(&self) -> impl Iterator<Item = &DeviceRecord> {
        self.active.values()
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Whether an unexpired owner browser or phone is on the list.
    pub fn has_active_owner(&self, now: u64) -> bool {
        let now = self.clock(now);
        self.active.values().any(|record| {
            record.kind.is_interactive()
                && record.role == Some(DeviceRole::Owner)
                && !record.is_expired(now)
        })
    }

    /// What `actor` may see with `devices.list`: owners, admins and the
    /// recovery key see every device; viewers their own user's.
    pub fn list_for_actor(&self, actor: &PortalActor) -> Vec<&DeviceRecord> {
        let all = match actor.kind {
            DeviceKind::Mcp => return Vec::new(),
            DeviceKind::Recovery => true,
            DeviceKind::Browser | DeviceKind::Phone => {
                actor.role.is_some_and(|role| role >= DeviceRole::Admin)
            }
        };
        self.active
            .values()
            .filter(|record| all || record.user_id == actor.user_id)
            .collect()
    }

    /// Apply a new operation signed by a device or the recovery key.
    pub fn apply_signed_op(&mut self, signed: &SignedOp, now: u64) -> Result<OpOutcome, OpError> {
        self.apply_signed_with(signed, now, Rules::Admission)
    }

    /// Apply a new operation a local admin made at the recorder (pairing,
    /// revoke, role change).
    pub fn apply_local_op(&mut self, o: &str, now: u64) -> Result<OpOutcome, OpError> {
        self.apply_unsigned(o, OpSigner::Local, Actor::Local, now, Rules::Admission)
    }

    /// Apply a new unsigned operation from the cloud's relay (revoke,
    /// revoke a user, lower a role; never a recovery key).
    pub fn apply_relay_op(&mut self, o: &str, now: u64) -> Result<OpOutcome, OpError> {
        self.apply_unsigned(o, OpSigner::Relay, Actor::Relay, now, Rules::Admission)
    }

    /// Apply a stored entry of `origin` while rebuilding the list, at the
    /// time it was applied (see [`Rules::Replay`]).
    pub fn replay_op(
        &mut self,
        origin: LogOrigin,
        o: &str,
        sig: &[u8],
        applied_at: u64,
    ) -> Result<OpOutcome, OpError> {
        match origin {
            LogOrigin::Device | LogOrigin::Recovery => {
                let sig: [u8; 64] = sig.try_into().map_err(|_| OpError::BadSignature)?;
                let signed = SignedOp {
                    o: o.to_owned(),
                    sig,
                };
                self.apply_signed_with(&signed, applied_at, Rules::Replay)
            }
            LogOrigin::Local => {
                self.apply_unsigned(o, OpSigner::Local, Actor::Local, applied_at, Rules::Replay)
            }
            LogOrigin::Relay => {
                self.apply_unsigned(o, OpSigner::Relay, Actor::Relay, applied_at, Rules::Replay)
            }
        }
    }

    fn apply_signed_with(
        &mut self,
        signed: &SignedOp,
        now: u64,
        rules: Rules,
    ) -> Result<OpOutcome, OpError> {
        let op = Operation::parse_with(&signed.o, rules)?;
        let OpSigner::Device(signer) = op.signer else {
            return Err(OpError::WrongOrigin);
        };
        self.check_binding(&op)?;
        if op.is_reserved() {
            return Err(OpError::Reserved);
        }
        wire::verify_ed25519(&signer, &SignedOp::signing_bytes(&signed.o), &signed.sig)?;
        let now = self.clock(now);
        let record = self
            .lookup_active_device(&signer, now)
            .cloned()
            .ok_or(OpError::SignerNotApproved)?;
        self.apply(
            op,
            Actor::Device(Box::new(record)),
            now,
            &signed.o,
            &signed.sig,
            rules,
        )
    }

    fn apply_unsigned(
        &mut self,
        o: &str,
        expected: OpSigner,
        actor: Actor,
        now: u64,
        rules: Rules,
    ) -> Result<OpOutcome, OpError> {
        let op = Operation::parse_with(o, rules)?;
        if op.signer != expected {
            return Err(OpError::WrongOrigin);
        }
        self.check_binding(&op)?;
        if op.is_reserved() {
            return Err(OpError::Reserved);
        }
        let now = self.clock(now);
        self.apply(op, actor, now, o, &[], rules)
    }

    fn check_binding(&self, op: &Operation) -> Result<(), OpError> {
        if op.node != self.node_id {
            return Err(OpError::WrongNode);
        }
        if !wire::ct_eq(&op.node_key, &self.node_key) {
            return Err(OpError::WrongNodeKey);
        }
        if op.tenant != self.tenant {
            return Err(OpError::WrongTenant);
        }
        if !wire::ct_eq(&op.list, &self.list_id) {
            return Err(OpError::WrongList);
        }
        Ok(())
    }

    /// The rules, in order: unused `op_id`, then per operation who may
    /// make it, time limits for granting, the target's validity, caps.
    /// Nothing changes unless every check passes, and nothing at all
    /// (not the count, not the used `op_id`s, not the clock) when the
    /// operation would leave the list as it is.
    fn apply(
        &mut self,
        op: Operation,
        actor: Actor,
        now: u64,
        o: &str,
        sig: &[u8],
        rules: Rules,
    ) -> Result<OpOutcome, OpError> {
        if self.op_ids.contains(&op.op_id) {
            return Err(OpError::ReplayedOp);
        }
        let plan = match &op.target {
            Target::Add(add) => self.plan_add(&op, add, &actor, now, rules)?,
            Target::Revoke { public } => self.plan_revoke(public, &actor)?,
            Target::RevokeUser { user_id } => self.plan_revoke_user(user_id, &actor)?,
            Target::SetRole { public, role } => {
                self.plan_set_role(&op, public, *role, &actor, now, rules)?
            }
            Target::SetPolicy { public, policy } => {
                self.plan_set_policy(&op, public, policy, &actor, now, rules)?
            }
            Target::Renew { public, expires_at } => {
                self.plan_renew(&op, public, *expires_at, &actor, now, rules)?
            }
            Target::SetBackupKey { .. } => return Err(OpError::Reserved),
        };
        let change = match plan {
            Plan::Nothing => return Ok(OpOutcome::NoChange),
            Plan::Add(record) => {
                let public = record.public;
                self.active.insert(public, *record);
                Change::Added { public }
            }
            Plan::Revoke(publics) => {
                for public in &publics {
                    match self.active.remove(public) {
                        Some(record) => {
                            self.revoked.insert(*public, record);
                        }
                        None => {
                            self.revoked_unknown.insert(*public);
                        }
                    }
                }
                Change::Revoked { publics }
            }
            Plan::SetRole { public, from, to } => {
                if let Some(record) = self.active.get_mut(&public) {
                    record.role = Some(to);
                }
                Change::RoleChanged { public, from, to }
            }
            Plan::SetPolicy { public, policy } => {
                if let Some(record) = self.active.get_mut(&public) {
                    record.policy = policy;
                }
                Change::PolicyChanged { public }
            }
            Plan::Renew { public, from, to } => {
                if let Some(record) = self.active.get_mut(&public) {
                    record.expires_at = Some(to);
                }
                Change::Renewed { public, from, to }
            }
        };
        self.op_ids.insert(op.op_id);
        self.entries = self.entries.saturating_add(1);
        self.highest_time = self.highest_time.max(now);
        Ok(OpOutcome::Applied(Applied {
            origin: actor.origin(),
            o: o.to_owned(),
            sig: sig.to_vec(),
            applied_at: now,
            change,
        }))
    }

    fn plan_add(
        &self,
        op: &Operation,
        add: &AddTarget,
        actor: &Actor,
        now: u64,
        rules: Rules,
    ) -> Result<Plan, OpError> {
        may_add(actor, add)?;
        if rules.admits() {
            check_grant_time(op, now)?;
        }
        wire::ed25519_public(&add.public).map_err(|_| OpError::BadKey)?;
        let role_fits = match add.kind {
            DeviceKind::Browser | DeviceKind::Phone | DeviceKind::Mcp => add.role.is_some(),
            DeviceKind::Recovery => add.role.is_none(),
        };
        // An assistant's expiry has its own check below (`expiry`).
        let expired_already = rules.admits()
            && add.kind != DeviceKind::Mcp
            && add.expires_at.is_some_and(|expires| expires <= now);
        let policy = if add.kind == DeviceKind::Mcp {
            let policy = parse_policy(&add.policy, rules)?.to_stored_v1();
            if add.expires_at.is_none() {
                return Err(OpError::InvalidTarget);
            }
            policy
        } else {
            if !add.policy.is_null() {
                return Err(OpError::InvalidTarget);
            }
            Value::Null
        };
        if !role_fits || expired_already {
            return Err(OpError::InvalidTarget);
        }
        if add.kind == DeviceKind::Mcp && rules.admits() {
            check_assistant_expiry(add.expires_at, now, now)?;
        }
        if rules.admits() && !wire::is_plain_text(&add.label, MAX_LABEL_CHARS) {
            return Err(OpError::Label);
        }
        if self.is_tombstoned(&add.public) {
            return Err(OpError::Tombstoned);
        }
        if self.active.contains_key(&add.public) {
            return Err(OpError::AlreadyActive);
        }
        if rules.admits() {
            if self.entries >= MAX_LOG_ENTRIES {
                return Err(OpError::LogFull);
            }
            let of_user = self
                .active
                .values()
                .filter(|record| record.user_id == add.user_id)
                .count();
            if of_user >= MAX_ACTIVE_PER_USER {
                return Err(OpError::UserCap);
            }
            if self.active.len() >= MAX_ACTIVE_PER_RECORDER {
                return Err(OpError::RecorderCap);
            }
        }
        let (approver, approver_user_id) = match actor {
            Actor::Device(signer) => (Some(signer.public), Some(signer.user_id.clone())),
            Actor::Local | Actor::Relay => (None, None),
        };
        Ok(Plan::Add(Box::new(DeviceRecord {
            public: add.public,
            device_id: wire::device_id(&add.public),
            kind: add.kind,
            role: add.role,
            user_id: add.user_id.clone(),
            label: add.label.clone(),
            added_at: now,
            added_by: AddedBy {
                origin: actor.origin(),
                approver,
                approver_user_id,
            },
            expires_at: add.expires_at,
            first_added_at: now,
            policy,
        })))
    }

    /// The assistant `public`, for `set_policy` and `renew`: on the list
    /// (expired or not) and of kind `mcp`.
    fn assistant_target(&self, public: &[u8; 32]) -> Result<&DeviceRecord, OpError> {
        let Some(record) = self.active.get(public) else {
            return Err(if self.is_tombstoned(public) {
                OpError::Tombstoned
            } else {
                OpError::UnknownDevice
            });
        };
        if record.kind != DeviceKind::Mcp {
            return Err(OpError::InvalidTarget);
        }
        Ok(record)
    }

    fn plan_set_policy(
        &self,
        op: &Operation,
        public: &[u8; 32],
        policy: &Value,
        actor: &Actor,
        now: u64,
        rules: Rules,
    ) -> Result<Plan, OpError> {
        let record = self.assistant_target(public)?;
        let new = parse_policy(policy, rules)?;
        // The stored policy is read by its shape only, whatever the
        // admission rules are now. It always parses; if it somehow does
        // not, only a local admin or an owner may replace it.
        let narrows = McpPolicy::from_stored_v1(&record.policy).is_ok_and(|current| match rules {
            Rules::Admission => new.is_narrower_or_equal(&current),
            Rules::Replay => new.narrower_or_equal_v1(&current),
        });
        let allowed = match actor {
            Actor::Local => true,
            Actor::Relay => false,
            Actor::Device(_) if actor.owner_device() => true,
            Actor::Device(signer) => {
                signer.kind.is_interactive() && signer.user_id == record.user_id && narrows
            }
        };
        if !allowed {
            return Err(OpError::NotAllowed);
        }
        let stored = new.to_stored_v1();
        // The policy the device already has: nothing to log.
        if stored == record.policy {
            return Ok(Plan::Nothing);
        }
        if !narrows && rules.admits() {
            if matches!(actor, Actor::Device(_)) {
                check_grant_time(op, now)?;
            }
            if self.entries >= MAX_LOG_ENTRIES {
                return Err(OpError::LogFull);
            }
        }
        Ok(Plan::SetPolicy {
            public: *public,
            policy: stored,
        })
    }

    fn plan_renew(
        &self,
        op: &Operation,
        public: &[u8; 32],
        expires_at: u64,
        actor: &Actor,
        now: u64,
        rules: Rules,
    ) -> Result<Plan, OpError> {
        let record = self.assistant_target(public)?;
        // Only a browser or phone of the user who approved the assistant,
        // whose role now is at least the assistant's (as for `add`: a
        // user lowered since cannot keep an assistant above their role
        // going); never a local admin (who adds a new one), the relay or
        // the recovery key. On rebuild the signer's role is the one the
        // list gave it when the entry was applied, so a later change of
        // role never stops a stored log from rebuilding.
        let allowed = match actor {
            Actor::Device(signer) => {
                signer.kind.is_interactive()
                    && record.added_by.approver_user_id.as_deref() == Some(signer.user_id.as_str())
                    && signer
                        .role
                        .zip(record.role)
                        .is_some_and(|(own, assistant)| assistant <= own)
            }
            Actor::Local | Actor::Relay => false,
        };
        if !allowed {
            return Err(OpError::NotAllowed);
        }
        if record.expires_at == Some(expires_at) {
            return Ok(Plan::Nothing);
        }
        if rules.admits() {
            check_grant_time(op, now)?;
            let current = record.expires_at.unwrap_or(0);
            if now > current.saturating_add(RENEW_GRACE_SECS) {
                return Err(OpError::TooLate);
            }
            check_assistant_expiry(Some(expires_at), now, record.first_added_at)?;
            if self.entries >= MAX_LOG_ENTRIES {
                return Err(OpError::LogFull);
            }
        }
        Ok(Plan::Renew {
            public: *public,
            from: record.expires_at,
            to: expires_at,
        })
    }

    fn plan_revoke(&self, public: &[u8; 32], actor: &Actor) -> Result<Plan, OpError> {
        let (record, already) = match (self.active.get(public), self.revoked.get(public)) {
            (Some(record), _) => (record, false),
            (None, Some(record)) => (record, true),
            (None, None) => {
                // A key never on the list: a tombstone, so it can never be
                // added, made only by those who could revoke any device.
                may_revoke_unknown(actor)?;
                return Ok(if self.revoked_unknown.contains(public) {
                    Plan::Nothing
                } else {
                    wire::ed25519_public(public).map_err(|_| OpError::BadKey)?;
                    Plan::Revoke(vec![*public])
                });
            }
        };
        may_revoke(actor, record)?;
        // Revoking twice is accepted, changes nothing and is not logged.
        Ok(if already {
            Plan::Nothing
        } else {
            Plan::Revoke(vec![*public])
        })
    }

    fn plan_revoke_user(&self, user_id: &str, actor: &Actor) -> Result<Plan, OpError> {
        if !(actor.owner_device() || matches!(actor, Actor::Relay)) {
            return Err(OpError::NotAllowed);
        }
        // A recovery key belongs to the organisation: only an explicit
        // revoke of its key removes it.
        let publics: Vec<[u8; 32]> = self
            .active
            .values()
            .filter(|record| record.user_id == user_id && record.kind != DeviceKind::Recovery)
            .map(|record| record.public)
            .collect();
        // No device of the user is left: nothing to log.
        Ok(if publics.is_empty() {
            Plan::Nothing
        } else {
            Plan::Revoke(publics)
        })
    }

    fn plan_set_role(
        &self,
        op: &Operation,
        public: &[u8; 32],
        to: DeviceRole,
        actor: &Actor,
        now: u64,
        rules: Rules,
    ) -> Result<Plan, OpError> {
        let Some(record) = self.active.get(public) else {
            return Err(if self.is_tombstoned(public) {
                OpError::Tombstoned
            } else {
                OpError::UnknownDevice
            });
        };
        let from = match (record.kind.is_interactive(), record.role) {
            (true, Some(role)) => role,
            _ => return Err(OpError::InvalidTarget),
        };
        let upward = to > from;
        if let Actor::Device(signer) = actor {
            if signer.public == *public && upward {
                return Err(OpError::RaisesOwnRole);
            }
        }
        let allowed = match actor {
            Actor::Relay => to < from,
            Actor::Local => true,
            Actor::Device(_) => actor.owner_device(),
        };
        if !allowed {
            return Err(OpError::NotAllowed);
        }
        if upward && rules.admits() {
            check_grant_time(op, now)?;
            if self.entries >= MAX_LOG_ENTRIES {
                return Err(OpError::LogFull);
            }
        }
        // The role the device already has: nothing to log.
        Ok(if to == from {
            Plan::Nothing
        } else {
            Plan::SetRole {
                public: *public,
                from,
                to,
            }
        })
    }
}

/// An assistant's policy in an `add` or `set_policy`: on admission the
/// strict current policy ([`McpPolicy::from_value`]); on rebuild, for
/// operations of version 1 (the only one), its frozen shape only
/// ([`McpPolicy::from_stored_v1`]), so a stored entry never depends on
/// the current method allowlist, camera cap or camera id rule.
fn parse_policy(policy: &Value, rules: Rules) -> Result<McpPolicy, OpError> {
    match rules {
        Rules::Admission => McpPolicy::from_value(policy),
        Rules::Replay => McpPolicy::from_stored_v1(policy),
    }
    .map_err(|_| OpError::Policy)
}

/// `SHA-256(IK)`, the `node_key` every operation names.
pub fn node_key(ik_pub: &[u8; 32]) -> [u8; 32] {
    wire::sha256(&[ik_pub.as_slice()])
}

/// A granting operation is valid for at most 30 days, not past `exp`, and
/// issued at most a day ahead of the recorder's clock.
fn check_grant_time(op: &Operation, now: u64) -> Result<(), OpError> {
    if op.exp < op.iat || op.exp - op.iat > MAX_GRANT_LIFETIME_SECS {
        return Err(OpError::Lifetime);
    }
    if op.iat > now.saturating_add(MAX_FUTURE_IAT_SECS) {
        return Err(OpError::FutureIat);
    }
    if now >= op.exp {
        return Err(OpError::Expired);
    }
    Ok(())
}

/// An assistant's `expires_at` at admission: after `now`, at most 30 days
/// ahead, and at most 180 days after it was first added.
fn check_assistant_expiry(
    expires_at: Option<u64>,
    now: u64,
    first_added_at: u64,
) -> Result<(), OpError> {
    let Some(expires) = expires_at else {
        return Err(OpError::InvalidTarget);
    };
    let fits = expires > now
        && expires <= now.saturating_add(MAX_ASSISTANT_LIFETIME_SECS)
        && expires <= first_added_at.saturating_add(MAX_ASSISTANT_TOTAL_SECS);
    if fits {
        Ok(())
    } else {
        Err(OpError::Expiry)
    }
}

/// Who may revoke a key that is not on the list (and so give it a
/// tombstone): an owner browser or phone, the recovery key, a local admin.
/// Never the relay, which may only take away what is there.
fn may_revoke_unknown(actor: &Actor) -> Result<(), OpError> {
    match actor {
        Actor::Relay => Err(OpError::UnknownDevice),
        Actor::Local => Ok(()),
        Actor::Device(signer) if signer.kind == DeviceKind::Recovery => Ok(()),
        Actor::Device(_) if actor.owner_device() => Ok(()),
        Actor::Device(_) => Err(OpError::NotAllowed),
    }
}

/// Who may `add` what.
fn may_add(actor: &Actor, add: &AddTarget) -> Result<(), OpError> {
    let allowed = match actor {
        Actor::Relay => false,
        // Pairing at the recorder: browsers, phones and assistants.
        Actor::Local => add.kind.is_interactive() || add.kind == DeviceKind::Mcp,
        Actor::Device(signer) => match signer.kind {
            DeviceKind::Mcp => false,
            DeviceKind::Recovery => add.kind != DeviceKind::Mcp,
            DeviceKind::Browser | DeviceKind::Phone => match signer.role {
                Some(DeviceRole::Owner) => true,
                Some(role) => {
                    let admin_adds_viewer = role == DeviceRole::Admin
                        && add.kind.is_interactive()
                        && add.role == Some(DeviceRole::Viewer);
                    let own_user = add.user_id == signer.user_id
                        && (add.kind.is_interactive() || add.kind == DeviceKind::Mcp)
                        && add.role.is_some_and(|added| added <= role);
                    admin_adds_viewer || own_user
                }
                None => false,
            },
        },
    };
    if allowed {
        Ok(())
    } else {
        Err(OpError::NotAllowed)
    }
}

/// Who may `revoke` `record`.
fn may_revoke(actor: &Actor, record: &DeviceRecord) -> Result<(), OpError> {
    let allowed = match actor {
        // The cloud may never remove the recovery key.
        Actor::Relay => matches!(
            record.kind,
            DeviceKind::Browser | DeviceKind::Phone | DeviceKind::Mcp
        ),
        Actor::Local => true,
        Actor::Device(signer) => match signer.kind {
            DeviceKind::Mcp => false,
            DeviceKind::Recovery => true,
            DeviceKind::Browser | DeviceKind::Phone => match signer.role {
                Some(DeviceRole::Owner) => true,
                Some(role) => {
                    let admin_revokes_viewer = role == DeviceRole::Admin
                        && record.kind.is_interactive()
                        && record.role == Some(DeviceRole::Viewer);
                    let own_user =
                        record.user_id == signer.user_id && record.kind != DeviceKind::Recovery;
                    admin_revokes_viewer || own_user
                }
                None => false,
            },
        },
    };
    if allowed {
        Ok(())
    } else {
        Err(OpError::NotAllowed)
    }
}
