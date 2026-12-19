//! The device list's hash chain, its signed head, and the anchor that
//! detects a rolled-back database.
//!
//! Each instance of a link's list has a random 16-byte `list_id`, made
//! when the link is created and again at every local reset, so an
//! operation signed for an earlier list never applies to a later one.
//!
//! `genesis = SHA-256("nw-device-log-genesis-v1\0" || LP(node_id) || IK[32]
//!            || list_id[16])`;
//! `entry_hash = SHA-256("nw-device-log-v1\0" || prev[32] || u64be(seq)
//!               || u8(origin) || u64be(applied_at) || LP(o) || LP(sig))`,
//! `sig` empty for local and relay entries; the head is the last entry
//! hash (the genesis at `seq` 0). The head statement is
//! `Ed25519(IK, "nw-device-head-v1\0" || LP(node_id) || list_id[16]
//!          || u64be(seq) || head[32] || u64be(signed_at))`,
//! JSON `{"list","seq","head","signed_at","sig"}`.
//!
//! Only operations that change the list are appended. One that changes
//! nothing gives [`Prepared::NoChange`]: no entry, no `seq`, nothing
//! counted towards the entry cap, and its `op_id` is not used up.
//!
//! A change is made in two steps, so the list in memory is never ahead of
//! the database: [`DeviceLog::prepare_signed`] (or `prepare_local`,
//! `prepare_relay`) checks the operation against the list and gives the
//! entry and the list as it will be; the caller stores the entry, and only
//! once that is committed calls [`DeviceLog::commit`]. A head statement is
//! only ever signed for a committed list.
//!
//! Rebuilding from stored entries ([`DeviceLog::rebuild`]) checks the
//! chain and replays each entry under [`super::ops::Rules::Replay`] at the
//! `applied_at` it was stored with, so a later change of admission policy
//! never makes an existing log unreadable.

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};

use super::ops::{Applied, Change, DeviceState, OpError, OpOutcome, SignedOp};
use super::sealing_key::{SealingKeyError, SealingKeyStatement};
use super::wire::{self, WireError, DEVICE_HEAD_LABEL, DEVICE_LOG_GENESIS_LABEL, DEVICE_LOG_LABEL};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LogError {
    #[error("the device list statement is malformed")]
    Malformed,
    #[error("the device list statement's signature does not verify")]
    BadSignature,
    #[error("a device list field is too long")]
    TooLong,
    #[error("device list entry {found} is out of order (expected {expected})")]
    Sequence { expected: u64, found: u64 },
    #[error("device list entry {seq} does not match its hash")]
    HashMismatch { seq: u64 },
    #[error("device list entry {seq} has a signature where none belongs, or none where one does")]
    Signature { seq: u64 },
    #[error("device list entry {seq} names the wrong origin")]
    OriginMismatch { seq: u64 },
    #[error("device list entry {seq} breaks the rules: {error}")]
    Op { seq: u64, error: OpError },
    #[error("device list entry {seq} changes nothing")]
    NoChange { seq: u64 },
    #[error("device list entry {seq} is dated before the entry it follows")]
    AppliedAt { seq: u64 },
    #[error("the change was prepared for another state of the device list")]
    Stale,
    #[error("the sealing-key statement is invalid: {0}")]
    Sealing(SealingKeyError),
    #[error("the system's random numbers are not available")]
    NoRandomness,
}

impl LogError {
    /// A stable code for fixtures and logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::BadSignature => "bad_signature",
            Self::TooLong => "too_long",
            Self::Sequence { .. } => "sequence",
            Self::HashMismatch { .. } => "hash_mismatch",
            Self::Signature { .. } => "signature",
            Self::OriginMismatch { .. } => "origin_mismatch",
            Self::Op { .. } => "op",
            Self::NoChange { .. } => "no_change",
            Self::AppliedAt { .. } => "applied_at",
            Self::Stale => "stale",
            Self::Sealing(_) => "sealing",
            Self::NoRandomness => "no_randomness",
        }
    }
}

impl From<WireError> for LogError {
    fn from(error: WireError) -> Self {
        match error {
            WireError::TooLong => Self::TooLong,
            WireError::BadKey | WireError::BadSignature => Self::BadSignature,
            _ => Self::Malformed,
        }
    }
}

/// Where an entry came from (stored as one byte in the entry hash).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum LogOrigin {
    /// Signed by an approved browser or phone.
    Device = 1,
    /// Signed by the recovery key.
    Recovery = 2,
    /// Made by a local admin at the recorder.
    Local = 3,
    /// Sent unsigned by the cloud's relay.
    Relay = 4,
}

impl LogOrigin {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Device),
            2 => Some(Self::Recovery),
            3 => Some(Self::Local),
            4 => Some(Self::Relay),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Recovery => "recovery",
            Self::Local => "local",
            Self::Relay => "relay",
        }
    }

    /// Whether entries of this origin carry a signature.
    pub fn is_signed(self) -> bool {
        matches!(self, Self::Device | Self::Recovery)
    }
}

/// Bytes of a list id.
pub const LIST_ID_BYTES: usize = 16;

/// One instance of a link's device list: random, new when the link is
/// created and at every local reset. Every operation names it (`list`).
pub type ListId = [u8; LIST_ID_BYTES];

/// A fresh random list id, for a new link or a local reset.
pub fn generate_list_id() -> Result<ListId, LogError> {
    let mut list_id = [0u8; LIST_ID_BYTES];
    getrandom::getrandom(&mut list_id).map_err(|_| LogError::NoRandomness)?;
    Ok(list_id)
}

/// The hash a list's log starts from:
/// `SHA-256(label || LP(node_id) || IK[32] || list_id[16])`.
pub fn genesis_hash(
    node_id: &str,
    ik_pub: &[u8; 32],
    list_id: &ListId,
) -> Result<[u8; 32], WireError> {
    let node = wire::lp(node_id.as_bytes())?;
    Ok(wire::sha256(&[
        DEVICE_LOG_GENESIS_LABEL,
        &node,
        ik_pub,
        list_id,
    ]))
}

/// The hash of entry `seq` after `prev`: `SHA-256(label || prev[32] ||
/// u64be(seq) || u8(origin) || u64be(applied_at) || LP(o) || LP(sig))`.
pub fn entry_hash(
    prev: &[u8; 32],
    seq: u64,
    origin: LogOrigin,
    applied_at: u64,
    o: &[u8],
    sig: &[u8],
) -> Result<[u8; 32], WireError> {
    let o = wire::lp(o)?;
    let sig = wire::lp(sig)?;
    Ok(wire::sha256(&[
        DEVICE_LOG_LABEL,
        prev,
        &seq.to_be_bytes(),
        &[origin.as_u8()],
        &applied_at.to_be_bytes(),
        &o,
        &sig,
    ]))
}

/// The bytes the identity key signs for a head: `label || LP(node_id) ||
/// list_id[16] || u64be(seq) || head[32] || u64be(signed_at)`.
pub fn head_signing_bytes(
    node_id: &str,
    list_id: &ListId,
    seq: u64,
    head: &[u8; 32],
    signed_at: u64,
) -> Result<Vec<u8>, WireError> {
    let mut out = DEVICE_HEAD_LABEL.to_vec();
    wire::put_lp(&mut out, node_id.as_bytes())?;
    out.extend_from_slice(list_id);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(head);
    out.extend_from_slice(&signed_at.to_be_bytes());
    Ok(out)
}

/// The recorder's signed statement of its list and the log's head; in
/// every sealed reply and every pull. Browsers sign operations for the
/// `list` of a statement they verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadStatement {
    pub list: ListId,
    pub seq: u64,
    pub head: [u8; 32],
    pub signed_at: u64,
    pub sig: [u8; 64],
}

impl HeadStatement {
    pub fn sign(
        ik: &SigningKey,
        node_id: &str,
        list: &ListId,
        seq: u64,
        head: &[u8; 32],
        signed_at: u64,
    ) -> Result<Self, WireError> {
        let bytes = head_signing_bytes(node_id, list, seq, head, signed_at)?;
        Ok(Self {
            list: *list,
            seq,
            head: *head,
            signed_at,
            sig: ik.sign(&bytes).to_bytes(),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "list": wire::b64(&self.list),
            "seq": self.seq,
            "head": wire::b64(&self.head),
            "signed_at": self.signed_at,
            "sig": wire::b64(&self.sig),
        })
    }

    /// Strict: exactly `list`, `seq`, `head`, `signed_at`, `sig`.
    pub fn from_json(value: &Value) -> Result<Self, LogError> {
        let map = value.as_object().ok_or(LogError::Malformed)?;
        wire::exact_keys(map, &["list", "seq", "head", "signed_at", "sig"])?;
        Ok(Self {
            list: wire::get_b64(map, "list")?,
            seq: wire::get_u64(map, "seq")?,
            head: wire::get_b64(map, "head")?,
            signed_at: wire::get_u64(map, "signed_at")?,
            sig: wire::get_b64(map, "sig")?,
        })
    }

    /// Check the statement against the recorder's identity key.
    pub fn verify(&self, ik_pub: &[u8; 32], node_id: &str) -> Result<(), LogError> {
        let bytes = head_signing_bytes(node_id, &self.list, self.seq, &self.head, self.signed_at)?;
        wire::verify_ed25519(ik_pub, &bytes, &self.sig).map_err(|_| LogError::BadSignature)
    }
}

/// What the recorder adds to its signed configuration pull:
/// `{"rn","sealing","head"}`. The current list id travels in the head
/// statement (`head.list`), signed by the identity key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceTrustProof {
    pub rn: [u8; 16],
    pub sealing: SealingKeyStatement,
    pub head: HeadStatement,
}

impl DeviceTrustProof {
    /// The list operations must name now.
    pub fn list_id(&self) -> &ListId {
        &self.head.list
    }

    pub fn to_json(&self) -> Value {
        json!({
            "rn": wire::b64(&self.rn),
            "sealing": self.sealing.to_json(),
            "head": self.head.to_json(),
        })
    }

    /// Strict: exactly `rn`, `sealing`, `head`.
    pub fn from_json(value: &Value) -> Result<Self, LogError> {
        let map = value.as_object().ok_or(LogError::Malformed)?;
        wire::exact_keys(map, &["rn", "sealing", "head"])?;
        let sealing = map.get("sealing").ok_or(LogError::Malformed)?;
        let head = map.get("head").ok_or(LogError::Malformed)?;
        Ok(Self {
            rn: wire::get_b64(map, "rn")?,
            sealing: SealingKeyStatement::from_json(sealing).map_err(LogError::Sealing)?,
            head: HeadStatement::from_json(head)?,
        })
    }

    /// Check both statements as a browser does.
    pub fn verify(
        &self,
        ik_pub: &[u8; 32],
        node_id: &str,
        now: u64,
        min_gen: u32,
    ) -> Result<(), LogError> {
        self.sealing
            .verify(ik_pub, node_id, now, min_gen)
            .map_err(LogError::Sealing)?;
        self.head.verify(ik_pub, node_id)
    }
}

/// One stored log entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub seq: u64,
    pub origin: LogOrigin,
    pub o: String,
    /// Empty for local and relay entries.
    pub sig: Vec<u8>,
    pub entry_hash: [u8; 32],
    pub applied_at: u64,
}

impl LogEntry {
    pub fn to_json(&self) -> Value {
        json!({
            "seq": self.seq,
            "origin": self.origin.as_u8(),
            "o": self.o,
            "sig": wire::b64(&self.sig),
            "entry_hash": wire::b64(&self.entry_hash),
            "applied_at": self.applied_at,
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, LogError> {
        let map = value.as_object().ok_or(LogError::Malformed)?;
        wire::exact_keys(
            map,
            &["seq", "origin", "o", "sig", "entry_hash", "applied_at"],
        )?;
        let origin = u8::try_from(wire::get_u64(map, "origin")?)
            .ok()
            .and_then(LogOrigin::from_u8)
            .ok_or(LogError::Malformed)?;
        Ok(Self {
            seq: wire::get_u64(map, "seq")?,
            origin,
            o: wire::get_str(map, "o")?.to_owned(),
            sig: wire::unb64(wire::get_str(map, "sig")?)?,
            entry_hash: wire::get_b64(map, "entry_hash")?,
            applied_at: wire::get_u64(map, "applied_at")?,
        })
    }
}

/// A change checked against the list and not yet stored: store
/// [`Self::entry`], then [`DeviceLog::commit`] it.
#[derive(Debug, Clone)]
pub struct PendingChange {
    log: DeviceLog,
    entry: LogEntry,
    change: Change,
}

impl PendingChange {
    /// The entry to store.
    pub fn entry(&self) -> &LogEntry {
        &self.entry
    }

    /// What the entry changes.
    pub fn change(&self) -> &Change {
        &self.change
    }

    /// The list as it will be once the entry is committed.
    pub fn log(&self) -> &DeviceLog {
        &self.log
    }
}

/// What preparing an operation gave.
#[derive(Debug, Clone)]
pub enum Prepared {
    /// The list would change: store the entry, then commit.
    Append(Box<PendingChange>),
    /// The operation is valid but changes nothing: nothing to store, the
    /// head and `seq` are unchanged, and its `op_id` is not used up.
    NoChange,
}

/// What a [`DeviceLog`] did with an operation (tests apply in one step,
/// with nothing to store first).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogOutcome {
    /// The list changed; store this entry (and only then use the new head).
    Appended(LogEntry),
    /// The operation is valid but changes nothing: nothing to store, the
    /// head and `seq` are unchanged, and its `op_id` is not used up.
    NoChange,
}

#[cfg(test)]
impl LogOutcome {
    /// The entry to store, if the list changed.
    pub fn entry(self) -> Option<LogEntry> {
        match self {
            Self::Appended(entry) => Some(entry),
            Self::NoChange => None,
        }
    }

    pub fn is_no_change(&self) -> bool {
        matches!(self, Self::NoChange)
    }
}

/// A link's device list with its chain.
#[derive(Debug, Clone)]
pub struct DeviceLog {
    node_id: String,
    list_id: ListId,
    genesis: [u8; 32],
    state: DeviceState,
    /// `hashes[i]` is the hash of entry `i + 1`.
    hashes: Vec<[u8; 32]>,
}

impl DeviceLog {
    /// An empty log for the list `list_id` of the link `node_id`.
    pub fn new(
        node_id: &str,
        ik_pub: &[u8; 32],
        tenant: &str,
        list_id: ListId,
    ) -> Result<Self, LogError> {
        Ok(Self {
            node_id: node_id.to_owned(),
            list_id,
            genesis: genesis_hash(node_id, ik_pub, &list_id)?,
            state: DeviceState::new(node_id, ik_pub, tenant, list_id),
            hashes: Vec::new(),
        })
    }

    /// A new empty list with a fresh random list id: when a link is
    /// created and at every local reset.
    pub fn create(node_id: &str, ik_pub: &[u8; 32], tenant: &str) -> Result<Self, LogError> {
        Self::new(node_id, ik_pub, tenant, generate_list_id()?)
    }

    /// Rebuild the list `list_id` from stored entries, checking every
    /// entry's sequence number, hash (which covers `applied_at`),
    /// signature and the replay rules ([`super::ops::Rules::Replay`]), at the
    /// `applied_at` it was stored with, which never goes back. An entry
    /// that changes nothing is refused: the recorder never stores one.
    pub fn rebuild(
        node_id: &str,
        ik_pub: &[u8; 32],
        tenant: &str,
        list_id: ListId,
        entries: &[LogEntry],
    ) -> Result<Self, LogError> {
        let mut log = Self::new(node_id, ik_pub, tenant, list_id)?;
        for entry in entries {
            let expected = log.seq().saturating_add(1);
            if entry.seq != expected {
                return Err(LogError::Sequence {
                    expected,
                    found: entry.seq,
                });
            }
            let hash = entry_hash(
                &log.head(),
                entry.seq,
                entry.origin,
                entry.applied_at,
                entry.o.as_bytes(),
                &entry.sig,
            )?;
            if !wire::ct_eq(&hash, &entry.entry_hash) {
                return Err(LogError::HashMismatch { seq: entry.seq });
            }
            if entry.applied_at < log.state.highest_time() {
                return Err(LogError::AppliedAt { seq: entry.seq });
            }
            let applied = match log.state_replay(entry)? {
                OpOutcome::Applied(applied) => applied,
                OpOutcome::NoChange => return Err(LogError::NoChange { seq: entry.seq }),
            };
            if applied.origin != entry.origin {
                return Err(LogError::OriginMismatch { seq: entry.seq });
            }
            log.hashes.push(hash);
        }
        Ok(log)
    }

    fn state_replay(&mut self, entry: &LogEntry) -> Result<OpOutcome, LogError> {
        let seq = entry.seq;
        let signature_fits = if entry.origin.is_signed() {
            entry.sig.len() == 64
        } else {
            entry.sig.is_empty()
        };
        if !signature_fits {
            return Err(LogError::Signature { seq });
        }
        self.state
            .replay_op(entry.origin, &entry.o, &entry.sig, entry.applied_at)
            .map_err(|error| LogError::Op { seq, error })
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// The list every operation must name.
    pub fn list_id(&self) -> &ListId {
        &self.list_id
    }

    pub fn genesis(&self) -> [u8; 32] {
        self.genesis
    }

    /// The number of entries (0 for an empty log).
    pub fn seq(&self) -> u64 {
        u64::try_from(self.hashes.len()).unwrap_or(u64::MAX)
    }

    /// The last entry's hash, or the genesis.
    pub fn head(&self) -> [u8; 32] {
        self.hashes.last().copied().unwrap_or(self.genesis)
    }

    /// The head after entry `seq` (the genesis for 0).
    pub fn hash_at(&self, seq: u64) -> Option<[u8; 32]> {
        if seq == 0 {
            return Some(self.genesis);
        }
        let index = usize::try_from(seq - 1).ok()?;
        self.hashes.get(index).copied()
    }

    pub fn state(&self) -> &DeviceState {
        &self.state
    }

    /// Check a new signed operation against the list. A change gives the
    /// entry to store and the list as it will be; an operation that changes
    /// nothing gives [`Prepared::NoChange`]. The log itself is unchanged
    /// either way, until [`Self::commit`].
    pub fn prepare_signed(&self, signed: &SignedOp, now: u64) -> Result<Prepared, LogError> {
        let mut state = self.state.clone();
        let outcome = state
            .apply_signed_op(signed, now)
            .map_err(|error| self.op_error(error))?;
        self.prepare(state, outcome)
    }

    /// Check a local admin's new operation, as [`Self::prepare_signed`].
    pub fn prepare_local(&self, o: &str, now: u64) -> Result<Prepared, LogError> {
        let mut state = self.state.clone();
        let outcome = state
            .apply_local_op(o, now)
            .map_err(|error| self.op_error(error))?;
        self.prepare(state, outcome)
    }

    /// Check a new relay operation, as [`Self::prepare_signed`].
    pub fn prepare_relay(&self, o: &str, now: u64) -> Result<Prepared, LogError> {
        let mut state = self.state.clone();
        let outcome = state
            .apply_relay_op(o, now)
            .map_err(|error| self.op_error(error))?;
        self.prepare(state, outcome)
    }

    /// Take a change whose entry is now stored. Refused (and nothing
    /// changes) if the log moved on since the change was prepared.
    pub fn commit(&mut self, pending: PendingChange) -> Result<LogEntry, LogError> {
        let follows = pending.log.list_id == self.list_id
            && pending.entry.seq == self.seq().saturating_add(1)
            && pending
                .log
                .hash_at(self.seq())
                .is_some_and(|hash| wire::ct_eq(&hash, &self.head()));
        if !follows {
            return Err(LogError::Stale);
        }
        *self = pending.log;
        Ok(pending.entry)
    }

    fn op_error(&self, error: OpError) -> LogError {
        LogError::Op {
            seq: self.seq().saturating_add(1),
            error,
        }
    }

    /// The entry and the list after it, when the operation changed the
    /// list.
    fn prepare(&self, state: DeviceState, outcome: OpOutcome) -> Result<Prepared, LogError> {
        let applied: Applied = match outcome {
            OpOutcome::Applied(applied) => applied,
            OpOutcome::NoChange => return Ok(Prepared::NoChange),
        };
        let seq = self.seq().saturating_add(1);
        let hash = entry_hash(
            &self.head(),
            seq,
            applied.origin,
            applied.applied_at,
            applied.o.as_bytes(),
            &applied.sig,
        )?;
        let mut log = self.clone();
        log.state = state;
        log.hashes.push(hash);
        Ok(Prepared::Append(Box::new(PendingChange {
            log,
            entry: LogEntry {
                seq,
                origin: applied.origin,
                o: applied.o,
                sig: applied.sig,
                entry_hash: hash,
                applied_at: applied.applied_at,
            },
            change: applied.change,
        })))
    }

    /// Prepare and commit at once, with nothing to store first (tests).
    #[cfg(test)]
    fn apply_now(&mut self, prepared: Prepared) -> Result<LogOutcome, LogError> {
        match prepared {
            Prepared::NoChange => Ok(LogOutcome::NoChange),
            Prepared::Append(pending) => Ok(LogOutcome::Appended(self.commit(*pending)?)),
        }
    }

    /// [`Self::prepare_signed`] and [`Self::commit`] at once (tests).
    #[cfg(test)]
    pub fn apply_signed(&mut self, signed: &SignedOp, now: u64) -> Result<LogOutcome, LogError> {
        let prepared = self.prepare_signed(signed, now)?;
        self.apply_now(prepared)
    }

    /// [`Self::prepare_local`] and [`Self::commit`] at once (tests).
    #[cfg(test)]
    pub fn apply_local(&mut self, o: &str, now: u64) -> Result<LogOutcome, LogError> {
        let prepared = self.prepare_local(o, now)?;
        self.apply_now(prepared)
    }

    /// [`Self::prepare_relay`] and [`Self::commit`] at once (tests).
    #[cfg(test)]
    pub fn apply_relay(&mut self, o: &str, now: u64) -> Result<LogOutcome, LogError> {
        let prepared = self.prepare_relay(o, now)?;
        self.apply_now(prepared)
    }

    /// The signed list id and head, as of `signed_at`.
    pub fn head_statement(
        &self,
        ik: &SigningKey,
        signed_at: u64,
    ) -> Result<HeadStatement, LogError> {
        Ok(HeadStatement::sign(
            ik,
            &self.node_id,
            &self.list_id,
            self.seq(),
            &self.head(),
            signed_at,
        )?)
    }

    /// The anchor to write after the entries are committed.
    pub fn anchor(&self) -> Anchor {
        Anchor {
            node_id: self.node_id.clone(),
            list: self.list_id,
            seq: self.seq(),
            head: self.head(),
        }
    }

    /// Compare the log (as read from the database) with the anchor file.
    pub fn compare_anchor(&self, anchor: Option<&Anchor>) -> AnchorComparison {
        compare_anchor(self, anchor)
    }
}

/// The last committed head, kept outside the database:
/// `{"node_id","list","seq","head"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub node_id: String,
    pub list: ListId,
    pub seq: u64,
    pub head: [u8; 32],
}

impl Anchor {
    pub fn to_json(&self) -> Value {
        json!({
            "node_id": self.node_id,
            "list": wire::b64(&self.list),
            "seq": self.seq,
            "head": wire::b64(&self.head),
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, LogError> {
        let map = value.as_object().ok_or(LogError::Malformed)?;
        wire::exact_keys(map, &["node_id", "list", "seq", "head"])?;
        Ok(Self {
            node_id: wire::get_str(map, "node_id")?.to_owned(),
            list: wire::get_b64(map, "list")?,
            seq: wire::get_u64(map, "seq")?,
            head: wire::get_b64(map, "head")?,
        })
    }

    /// The anchor file's text.
    pub fn parse_text(text: &str) -> Result<Self, LogError> {
        Self::from_json(&wire::parse_strict_json(text)?)
    }
}

/// How the database's log stands against the anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorComparison {
    /// The same head.
    Match,
    /// The database has the anchor's head and more after it (a crash
    /// between commit and anchor write), or there is no anchor and no
    /// entry yet: accept and rewrite the anchor.
    DbAhead,
    /// The database is behind the anchor, forked from it, for another link
    /// or another list of the link, or has entries without any anchor:
    /// refuse every remote device until a local admin resets the list.
    RolledBack,
}

impl AnchorComparison {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::DbAhead => "db_ahead",
            Self::RolledBack => "rolled_back",
        }
    }
}

/// Compare `log` with `anchor`.
pub fn compare_anchor(log: &DeviceLog, anchor: Option<&Anchor>) -> AnchorComparison {
    let Some(anchor) = anchor else {
        return if log.seq() == 0 {
            AnchorComparison::DbAhead
        } else {
            AnchorComparison::RolledBack
        };
    };
    if anchor.node_id != log.node_id || !wire::ct_eq(&anchor.list, &log.list_id) {
        return AnchorComparison::RolledBack;
    }
    match log.hash_at(anchor.seq) {
        Some(hash) if wire::ct_eq(&hash, &anchor.head) => {
            if anchor.seq == log.seq() {
                AnchorComparison::Match
            } else {
                AnchorComparison::DbAhead
            }
        }
        _ => AnchorComparison::RolledBack,
    }
}
