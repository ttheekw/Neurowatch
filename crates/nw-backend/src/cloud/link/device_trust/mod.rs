//! Approved devices for web-portal requests: the formats and rules.
//!
//! A portal request is accepted only when it is sealed to the recorder's own
//! sealing key and signed by a device on the recorder's own list of approved
//! devices, with a role that allows the method. The list is a hash-chained
//! log of operations that the cloud can shrink but never grow; the first
//! device is paired at the recorder.
//!
//! This module holds the wire formats, the cryptographic helpers, the
//! operation rules, the log verifier and the pairing code. It does no I/O:
//! storing the log, the anchor and the sealing key file, and routing
//! requests through it, is the link's job.
//!
//! - [`wire`]: length prefixes, labels, Crockford base32, fingerprints,
//!   strict JSON.
//! - [`sealing_key`]: the X25519 sealing key, its statement and rotation.
//! - [`envelope`]: sealed requests and replies (version 2).
//! - [`freshness`]: the recorder's freshness value and the replay cache.
//! - [`ops`]: device-list operations and who may sign them.
//! - [`log`]: the hash chain, head statement and anchor.
//! - [`methods`]: the parameters and results of `devices.pair`,
//!   `devices.apply` and `devices.list`.
//! - [`pairing`]: pairing codes made at the recorder.
//! - [`queue`]: operations the cloud kept for the recorder while it was
//!   offline (`device-operations/pull` and `/results`).
//! - [`roles`]: the minimum role of each relayed method, and the few an
//!   assistant device may call.
//!
//! # The device list's byte layouts
//!
//! `LP(x) = u16be(len(x)) || x`; integers are big-endian; base64url
//! without padding in JSON.
//!
//! - **List instance.** `list_id`: 16 random bytes, new when a link is
//!   created and at every local reset ([`DeviceLog::create`]).
//! - **Operation.** `{"o","sig"}` with `o` the strict JSON object
//!   `{"v":1,"op","op_id","node","node_key","tenant","list","iat","exp",
//!   "signer","target"}`, `list` the base64url `list_id`;
//!   `sig = Ed25519(signer, "nw-device-op-v1\0" || SHA-256(o))`. An
//!   operation whose `list` is not the current one is refused
//!   (`wrong_list`) for every origin: device, recovery, local and relay.
//! - **Ids.** `node`, `tenant` and every `user_id` are 1 to 64 ASCII
//!   letters, digits, `-` or `_` (`invalid_id` otherwise). Like the size,
//!   label, time and cap rules, this is an admission rule: a stored entry
//!   is replayed without it ([`Rules::Replay`]).
//! - **Labels.** At most 64 characters, no control characters, no
//!   Unicode format (`Cf`) or tag characters, no line or paragraph
//!   separators, no Hangul fillers.
//! - **Genesis.** `SHA-256("nw-device-log-genesis-v1\0" || LP(node_id) ||
//!   IK[32] || list_id[16])`.
//! - **Entry hash.** `SHA-256("nw-device-log-v1\0" || prev[32] ||
//!   u64be(seq) || u8(origin) || u64be(applied_at) || LP(o) || LP(sig))`,
//!   origin 1 device, 2 recovery, 3 local, 4 relay; `sig` empty for local
//!   and relay entries.
//! - **Head statement.** `Ed25519(IK, "nw-device-head-v1\0" ||
//!   LP(node_id) || list_id[16] || u64be(seq) || head[32] ||
//!   u64be(signed_at))`, JSON `{"list","seq","head","signed_at","sig"}`.
//!   It is in every sealed reply and, inside `device_trust.head`, in every
//!   signed configuration pull.
//! - **Anchor.** `{"node_id","list","seq","head"}`.
//! - **No change, no entry.** An operation that leaves the list as it is
//!   (a key already revoked, a user with no devices left, the role a
//!   device already has) is answered `no_change`: it is not logged, not
//!   counted towards the 10,000-entry cap, and its `op_id` is not used up.
//! - **Pairing.** `devices.pair` must be signed by the key it asks to add;
//!   [`PairingCodeState::check`] takes the verified request and enforces
//!   it. Every refusal before the MAC matches is answered with the same
//!   code, [`PAIRING_REFUSED`].
//! - **Assistant devices.** `add` of `kind: "mcp"` carries a strict,
//!   versioned `policy` (every other kind `null`) and an `expires_at` at
//!   most 30 days ahead; `set_policy {pub, policy}` changes it (only an
//!   owner, a local admin, or for a narrower policy a device of the same
//!   user); `renew {pub, expires_at}` extends it (only a device of the user
//!   who approved it, at most 7 days after it expired, at most 30 days
//!   ahead and 180 days after it was first added). An assistant device
//!   never signs an operation.
//! - **Logging.** `Debug` of requests, replies and pairing requests never
//!   shows `p`, `reply_key`, a reply's result or a MAC.

use std::fmt;

pub mod envelope;
pub mod freshness;
pub mod log;
pub mod methods;
pub mod ops;
pub mod pairing;
pub mod queue;
pub mod roles;
pub mod sealing_key;
pub mod wire;

#[cfg(test)]
mod assistant_log_tests;
#[cfg(test)]
mod assistant_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;

#[cfg(test)]
pub use self::log::LogOutcome;
pub use self::log::{
    entry_hash, generate_list_id, genesis_hash, Anchor, AnchorComparison, DeviceLog,
    DeviceTrustProof, HeadStatement, ListId, LogEntry, LogError, LogOrigin, PendingChange,
    Prepared, LIST_ID_BYTES,
};
pub use envelope::{
    open_reply, open_request, open_request_with_key, seal_reply, seal_reply_with,
    seal_request_with, EnvelopeError, InnerRequest, OpenContext, OpenedRequest, Recipient,
    ReplyEnvelope, ReplyOutcome, ReplyTo, RequestEnvelope, SignedFields, VerifiedRequest,
};
pub use freshness::{Freshness, FreshnessError, ReplayCache};
pub use methods::{
    check_list_params, ApplyItem, ApplyParams, ApplyResult, ListResult, ListedDevice, OpResult,
    PairResult, MAX_APPLY_OPS,
};
pub use ops::{
    AddTarget, AddedBy, Applied, Change, DeviceRecord, DeviceState, OpError, OpKind, OpOutcome,
    OpSigner, Operation, Rules, SignedOp, Target,
};
pub use pairing::{
    confirm_mac, device_record_bytes, pairing_mac, PairingCode, PairingCodeState, PairingDevice,
    PairingError, PairingGrant, PairingRequest, PairingSecret, PAIRING_REFUSED,
};
pub use queue::{PulledOps, QueuedOp, MAX_PULLED_OPS, MAX_RESULTS};
pub use roles::{allowed_for_actor, min_role_for_method, strip_recorder_context};
pub use sealing_key::{
    startup_key, SealingKey, SealingKeyError, SealingKeyStatement, SealingKeys, StartupKey,
};
pub use wire::{device_id, fingerprint, fp_hash, FingerprintType};

/// What an approved device may do. Ordered: `Viewer < Admin < Owner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DeviceRole {
    Viewer,
    Admin,
    Owner,
}

impl DeviceRole {
    pub const ALL: [Self; 3] = [Self::Viewer, Self::Admin, Self::Owner];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Admin => "admin",
            Self::Owner => "owner",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "viewer" => Some(Self::Viewer),
            "admin" => Some(Self::Admin),
            "owner" => Some(Self::Owner),
            _ => None,
        }
    }
}

impl fmt::Display for DeviceRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What kind of key a device is. `Recovery` is the organisation's recovery
/// key (no role; it may only change the list). `Mcp` is a limited assistant
/// device: approved for at most 30 days at a time with a policy
/// ([`crate::cloud::mcp_policy`]), it may call a few methods and never
/// change the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    Browser,
    Phone,
    Recovery,
    Mcp,
}

impl DeviceKind {
    pub const ALL: [Self; 4] = [Self::Browser, Self::Phone, Self::Recovery, Self::Mcp];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::Phone => "phone",
            Self::Recovery => "recovery",
            Self::Mcp => "mcp",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "browser" => Some(Self::Browser),
            "phone" => Some(Self::Phone),
            "recovery" => Some(Self::Recovery),
            "mcp" => Some(Self::Mcp),
            _ => None,
        }
    }

    /// A browser or a phone: a device a person signs in on.
    pub fn is_interactive(self) -> bool {
        matches!(self, Self::Browser | Self::Phone)
    }
}

impl fmt::Display for DeviceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The approved device behind a portal request, as the recorder's own list
/// records it. Roles never come from the relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalActor {
    pub device_id: String,
    pub user_id: String,
    pub tenant: String,
    /// `None` only for a recovery key.
    pub role: Option<DeviceRole>,
    pub kind: DeviceKind,
    /// For an assistant device: what admitting this request found (its
    /// label, policy, source and confirmation). An assistant actor without
    /// it is refused everything.
    pub mcp: Option<Box<crate::cloud::mcp_policy::McpGrant>>,
}

impl PortalActor {
    /// The actor for `record` on a link with `tenant` (an assistant's grant
    /// is added when its request is admitted).
    pub fn from_record(record: &DeviceRecord, tenant: &str) -> Self {
        Self {
            device_id: record.device_id.clone(),
            user_id: record.user_id.clone(),
            tenant: tenant.to_owned(),
            role: record.role,
            kind: record.kind,
            mcp: None,
        }
    }
}
