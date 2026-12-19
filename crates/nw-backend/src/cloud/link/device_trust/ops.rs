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
//! towards the entry cap, and its `op_id` is not used up.

use std::collections::{BTreeMap, HashSet};

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Map, Value};

use super::log::{ListId, LogOrigin};
use super::wire::{self, WireError, DEVICE_OP_LABEL};
use super::{DeviceKind, DeviceRole, PortalActor};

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
    /// Must be null for the kinds that can be added now.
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
    /// Reserved.
    SetPolicy {
        public: [u8; 32],
        policy: Value,
    },
    /// Reserved.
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

    fn parse(kind: OpKind, map: &Map<String, Value>) -> Result<Self, OpError> {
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
                    user_id: get_id(map, "user_id")?,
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
                    user_id: get_id(map, "user_id")?,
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

/// A string field that must be an id (see [`wire::is_valid_id`]).
fn get_id(map: &Map<String, Value>, key: &str) -> Result<String, OpError> {
    let id = wire::get_str(map, key)?;
    if wire::is_valid_id(id) {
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

    /// Defined but not accepted yet: `add` of an `mcp` device,
    /// `set_policy`, `renew`, `set_backup_key`.
    pub fn is_reserved(&self) -> bool {
        match &self.target {
            Target::Add(add) => add.kind == DeviceKind::Mcp,
            Target::Revoke { .. } | Target::RevokeUser { .. } | Target::SetRole { .. } => false,
            Target::SetPolicy { .. } | Target::Renew { .. } | Target::SetBackupKey { .. } => true,
        }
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

    /// Strict parse of `o`.
    pub fn parse(o: &str) -> Result<Self, OpError> {
        if o.len() > MAX_OP_BYTES {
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
            node: get_id(&map, "node")?,
            node_key: wire::get_b64(&map, "node_key")?,
            tenant: get_id(&map, "tenant")?,
            list: wire::get_b64(&map, "list")?,
            iat: wire::get_u64(&map, "iat")?,
            exp: wire::get_u64(&map, "exp")?,
            signer: OpSigner::parse(wire::get_str(&map, "signer")?)?,
            target: Target::parse(kind, target)?,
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
}

impl DeviceRecord {
    pub fn is_expired(&self, now: u64) -> bool {
        self.expires_at.is_some_and(|expires| now >= expires)
    }

    /// The record as `devices.list` returns it.
    pub fn to_json(&self) -> Value {
        json!({
            "device_id": self.device_id,
            "pub": wire::b64(&self.public),
            "kind": self.kind.as_str(),
            "role": self.role.map(DeviceRole::as_str),
            "user_id": self.user_id,
            "label": self.label,
            "added_at": self.added_at,
            "added_by": {
                "origin": self.added_by.origin.as_str(),
                "device_id": self.added_by.approver.map(|public| wire::device_id(&public)),
                "user_id": self.added_by.approver_user_id,
            },
            "expires_at": self.expires_at,
        })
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
    Device(DeviceRecord),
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
    /// applied)`, so a clock set back cannot revive an expired grant.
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

    pub fn is_tombstoned(&self, public: &[u8; 32]) -> bool {
        self.revoked.contains_key(public)
    }

    pub fn knows_op_id(&self, op_id: &[u8; 16]) -> bool {
        self.op_ids.contains(op_id)
    }

    /// Put `record` on the list without an operation: only for testing
    /// rules about kinds that cannot be added yet.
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

    /// Apply an operation signed by a device or the recovery key.
    pub fn apply_signed_op(&mut self, signed: &SignedOp, now: u64) -> Result<OpOutcome, OpError> {
        let op = Operation::parse(&signed.o)?;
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
        self.apply(op, Actor::Device(record), now, &signed.o, &signed.sig)
    }

    /// Apply an operation a local admin made at the recorder (pairing,
    /// revoke, role change).
    pub fn apply_local_op(&mut self, o: &str, now: u64) -> Result<OpOutcome, OpError> {
        self.apply_unsigned(o, OpSigner::Local, Actor::Local, now)
    }

    /// Apply an unsigned operation from the cloud's relay (revoke, revoke a
    /// user, lower a role; never a recovery key).
    pub fn apply_relay_op(&mut self, o: &str, now: u64) -> Result<OpOutcome, OpError> {
        self.apply_unsigned(o, OpSigner::Relay, Actor::Relay, now)
    }

    fn apply_unsigned(
        &mut self,
        o: &str,
        expected: OpSigner,
        actor: Actor,
        now: u64,
    ) -> Result<OpOutcome, OpError> {
        let op = Operation::parse(o)?;
        if op.signer != expected {
            return Err(OpError::WrongOrigin);
        }
        self.check_binding(&op)?;
        if op.is_reserved() {
            return Err(OpError::Reserved);
        }
        let now = self.clock(now);
        self.apply(op, actor, now, o, &[])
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
    ) -> Result<OpOutcome, OpError> {
        if self.op_ids.contains(&op.op_id) {
            return Err(OpError::ReplayedOp);
        }
        let plan = match &op.target {
            Target::Add(add) => self.plan_add(&op, add, &actor, now)?,
            Target::Revoke { public } => self.plan_revoke(public, &actor)?,
            Target::RevokeUser { user_id } => self.plan_revoke_user(user_id, &actor)?,
            Target::SetRole { public, role } => {
                self.plan_set_role(&op, public, *role, &actor, now)?
            }
            Target::SetPolicy { .. } | Target::Renew { .. } | Target::SetBackupKey { .. } => {
                return Err(OpError::Reserved);
            }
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
                    if let Some(record) = self.active.remove(public) {
                        self.revoked.insert(*public, record);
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
    ) -> Result<Plan, OpError> {
        may_add(actor, add)?;
        check_grant_time(op, now)?;
        wire::ed25519_public(&add.public).map_err(|_| OpError::BadKey)?;
        let role_fits = match add.kind {
            DeviceKind::Browser | DeviceKind::Phone => add.role.is_some(),
            DeviceKind::Recovery => add.role.is_none(),
            DeviceKind::Mcp => false,
        };
        if !role_fits
            || !add.policy.is_null()
            || add.expires_at.is_some_and(|expires| expires <= now)
        {
            return Err(OpError::InvalidTarget);
        }
        if !wire::is_plain_text(&add.label, MAX_LABEL_CHARS) {
            return Err(OpError::Label);
        }
        if self.revoked.contains_key(&add.public) {
            return Err(OpError::Tombstoned);
        }
        if self.active.contains_key(&add.public) {
            return Err(OpError::AlreadyActive);
        }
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
        })))
    }

    fn plan_revoke(&self, public: &[u8; 32], actor: &Actor) -> Result<Plan, OpError> {
        let (record, already) = match (self.active.get(public), self.revoked.get(public)) {
            (Some(record), _) => (record, false),
            (None, Some(record)) => (record, true),
            (None, None) => return Err(OpError::UnknownDevice),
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
    ) -> Result<Plan, OpError> {
        let Some(record) = self.active.get(public) else {
            return Err(if self.revoked.contains_key(public) {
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
        if upward {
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

/// `SHA-256(IK)`, the `node_key` every operation names.
pub fn node_key(ik_pub: &[u8; 32]) -> [u8; 32] {
    wire::sha256(&[ik_pub.as_slice()])
}

/// A granting operation is valid for at most 30 days and not past `exp`.
fn check_grant_time(op: &Operation, now: u64) -> Result<(), OpError> {
    if op.exp < op.iat || op.exp - op.iat > MAX_GRANT_LIFETIME_SECS {
        return Err(OpError::Lifetime);
    }
    if now >= op.exp {
        return Err(OpError::Expired);
    }
    Ok(())
}

/// Who may `add` what.
fn may_add(actor: &Actor, add: &AddTarget) -> Result<(), OpError> {
    let allowed = match actor {
        Actor::Relay => false,
        // Pairing at the recorder: browsers and phones.
        Actor::Local => add.kind.is_interactive(),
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
                        && add.kind.is_interactive()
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
