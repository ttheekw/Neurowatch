//! The recorder's approved devices at run time: where the list is kept, how
//! web-portal requests are routed through it, and what a local admin can do
//! with it.
//!
//! # Storage
//!
//! - The log is the `device_log` table of the recorder database (one row
//!   per entry, `(node_id, list_id, seq)`, append-only), and the list's
//!   instance and highest sealing-key generation are its
//!   `device_trust_state` row.
//! - `devices.anchor` beside `node.key` holds the last committed head,
//!   `{"node_id","list","seq","head"}`. It is written atomically after each
//!   database commit, so a crash in between leaves the database ahead (the
//!   anchor is rewritten at the next start) and never behind. A database
//!   that is behind the anchor, forked from it, for another list, or has
//!   lost its list while the anchor names this link, is rolled back: remote
//!   devices and pairing are refused, `cloud.status` says so, the audit log
//!   gets a `device_list_rolled_back` entry, and only a local reset
//!   (`cloud.devices.reset`) starts a new list.
//! - `sealing.key` beside `node.key` holds the sealing key
//!   (`u32be(gen) || u64be(created_at) || secret[32]`, protected like
//!   `node.key`). The highest generation is stored in the database before a
//!   new key is written or shown. When this logon cannot open the file (a
//!   Windows recorder started before the user signed in), a new key one
//!   generation up is used from memory only.
//!
//! A change is prepared against the list, stored in one database
//! transaction, and only then taken into memory and anchored: the list in
//! memory is never ahead of the database, and no head is signed before it
//! is stored.
//!
//! # Link changes
//!
//! - A new link (and a link made again after unlinking) gets a new list id,
//!   an empty list, a new anchor and a new sealing key.
//! - Unlinking (here, and once the cloud confirms an unlink) removes the
//!   anchor and then the database rows, after the unlinked state is saved;
//!   a start that finds rows or an anchor while not linked removes them.
//! - A local reset makes a new list id, empties the list, replaces the
//!   sealing key with one of a higher generation (the previous key is
//!   dropped at once), starts a new freshness value, empties the replay
//!   cache and writes a new anchor at `seq` 0, so a request captured before
//!   the reset cannot be used after it, even by the same browser key paired
//!   again. As soon as the database holds the new list, the old one is no
//!   longer served: remote devices and pairing are refused until the new
//!   anchor is written, and stay refused if anything after the database
//!   step fails (the reset is then made again). A crash in the middle of a
//!   reset leaves the list rolled back, so the reset is made again.
//!
//! # Clock
//!
//! The device rules use this computer's own clock (`now`, Unix seconds),
//! never the cloud-corrected clock the link signs its cloud requests with,
//! so the cloud's answers cannot move them: a device's `expires_at`, a
//! grant's `iat` and `exp` (with the one-day limit on an `iat` ahead), the
//! `applied_at` of new entries, the head statement's `signed_at`, and the
//! sealing key's creation, rotation and expiry. The list's clock never goes
//! below the latest `applied_at` it holds. Request freshness, the previous
//! sealing key's grace and the pairing code's lifetime use the monotonic
//! clock (`at`).
//!
//! # Routing
//!
//! Web-portal requests are sealed (version 2) and nothing else is run. A
//! request is opened, its device signature checked and its `rn` checked;
//! `devices.pair` is checked against the active pairing code, and every
//! refusal before the code matches gets the same sealed answer
//! (`pairing_refused`; the reason is only logged here), so a key not on
//! the list cannot learn whether a code is active; any other
//! request must come from a device on the list, is admitted once to the
//! replay cache and must be allowed for the device's role. `devices.apply`
//! and `devices.list` are answered here; any other method goes to the
//! portal handler with the device's actor, and its answer is sealed with
//! the head after it. The one unsealed request accepted is `devices.apply`
//! with the cloud relay's own operations (revoke, revoke a user, lower a
//! role), under the relay rules.
//!
//! # Operations kept by the cloud
//!
//! Operations made while the recorder was offline wait in the cloud
//! ([`super::device_trust::queue`]): ones signed by an approved device or
//! the recovery key, and the relay's own. The link pulls them for the
//! current list ([`DeviceTrust::queue_list`], nothing while the list is
//! rolled back, damaged or unavailable) and applies them with
//! [`DeviceTrust::apply_queued`], under the same rules as `devices.apply`:
//! the signed ones first, then the relay's, which wait while a full batch
//! of signed ones says more may follow. The answers go back to the cloud.
//! Both requests carry the list's signed head statement
//! ([`DeviceTrust::proof`]): the pull the head before the batch, the
//! answers the head after it. Each change is audited like any other, as the
//! signing device (the portal for the relay's own), with `"queued": true`
//! in its details.

use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ed25519_dalek::SigningKey;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use zeroize::Zeroizing;

use super::device_trust::methods::{ApplyItem, ApplyParams, ApplyResult, ListResult};
use super::device_trust::ops::{self, AddTarget, OpSigner, Operation, Target};
use super::device_trust::pairing::{qr_svg, qr_unicode, PAIRING_CODE_LIFETIME};
use super::device_trust::queue::{PulledOps, QueuedOp, MAX_PULLED_OPS};
use super::device_trust::roles::PAIR_METHOD;
use super::device_trust::{
    allowed_for_actor, check_list_params, fingerprint, generate_list_id, open_request, seal_reply,
    startup_key, strip_recorder_context, Anchor, AnchorComparison, Change, DeviceKind, DeviceLog,
    DeviceRecord, DeviceRole, DeviceTrustProof, FingerprintType, Freshness, ListId, ListedDevice,
    LogEntry, LogError, LogOrigin, OpResult, OpenContext, PairResult, PairingCodeState,
    PortalActor, Prepared, ReplayCache, ReplyOutcome, ReplyTo, SealingKey, SealingKeys,
    VerifiedRequest, LIST_ID_BYTES, PAIRING_REFUSED,
};
use super::{store_err, sync_dir, validate_private_file, CloudError, Result};
use crate::audit::{Action, AuditLog, Caller, NewEntry};
use crate::cloud::mcp_policy::{self, McpGuard, McpSource, Refusal};

/// The anchor file, beside `node.key`.
pub const ANCHOR_FILE: &str = "devices.anchor";
/// The sealing key file, beside `node.key`.
pub const SEALING_KEY_FILE: &str = "sealing.key";

pub const APPLY_METHOD: &str = "devices.apply";
pub const LIST_METHOD: &str = "devices.list";

/// How long a local operation (pairing, revoke, role change) is valid.
const LOCAL_OP_LIFETIME_SECS: u64 = 300;

/// Why remote devices are refused, as `cloud.status` reports it.
pub const ROLLED_BACK: &str = "rolled_back";
pub const DAMAGED: &str = "damaged";
pub const UNAVAILABLE: &str = "unavailable";

/// Plain (unsealed) error codes sent back to the portal.
const SEALED_REQUIRED: &str = "sealed_required";
const MALFORMED: &str = "malformed";
const STORE_FAILED: &str = "store_failed";
const NOT_ALLOWED: &str = "not_allowed";
const DEVICE_NOT_APPROVED: &str = "device_not_approved";
const DEVICE_EXPIRED: &str = mcp_policy::DEVICE_EXPIRED;
const NO_RANDOMNESS: &str = "no_randomness";

/// The plain error for a request refused because of `problem`.
fn problem_error(problem: &str) -> String {
    format!("device_list_{problem}")
}

/// The link a device list belongs to.
pub struct Link<'a> {
    pub dir: &'a Path,
    pub ik: &'a SigningKey,
    pub node_id: &'a str,
    pub tenant: &'a str,
}

impl Link<'_> {
    fn ik_pub(&self) -> [u8; 32] {
        self.ik.verifying_key().to_bytes()
    }
}

/// The recorder's fingerprint, as a browser shows it when pairing.
pub fn recorder_fingerprint(ik: &SigningKey) -> String {
    fingerprint(
        FingerprintType::RecorderEd25519,
        ik.verifying_key().as_bytes(),
    )
}

/// Where a sealed reply goes. `Debug` does not show the reply key.
pub struct PendingReply {
    method: String,
    request_id: String,
    reply_key: [u8; 32],
    /// An assistant device's request: an error from the handler that
    /// starts with an assistant refusal code keeps that code.
    assistant: bool,
}

impl std::fmt::Debug for PendingReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingReply")
            .field("method", &self.method)
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}

/// What routing a web-portal request gave.
#[derive(Debug)]
pub enum Routed {
    /// Run the portal handler for `actor` with `params` (already opened
    /// and checked, without any parameter only the recorder sets), then
    /// seal its answer to `reply`.
    Handle {
        actor: PortalActor,
        params: Value,
        reply: PendingReply,
    },
    /// The answer to send back as it is: a sealed reply (`{"sealed":..}`),
    /// the relay's result, or a plain error code.
    Done(std::result::Result<Value, String>),
}

/// What applying a pulled batch of queued operations gave.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QueueOutcome {
    /// The answers to send, in the order applied.
    pub results: Vec<OpResult>,
    /// Operations neither applied nor answered: the cloud sends them again.
    pub held: usize,
    /// Whether the list changed.
    pub changed: bool,
    /// The batch stopped because the list could not be used or stored just
    /// now: pulling again would only meet the same failure. Not set when
    /// the relay's operations were only held behind a full batch of signed
    /// ones, which the next pull continues.
    pub stopped: bool,
}

/// An outcome that says nothing about the operation itself (the list could
/// not be used or stored just now): not an answer for the cloud.
fn is_transient(result: &str) -> bool {
    matches!(result, STORE_FAILED | UNAVAILABLE | NO_RANDOMNESS)
}

// The database.

mod store {
    use rusqlite::{params, Connection, OptionalExtension as _};

    use super::{ListId, LogEntry, LogOrigin, LIST_ID_BYTES};

    fn int(value: u64) -> i64 {
        i64::try_from(value).unwrap_or(i64::MAX)
    }

    fn unsigned(value: i64) -> Option<u64> {
        u64::try_from(value).ok()
    }

    pub struct StoredList {
        pub list_id: ListId,
        pub highest_gen: u32,
    }

    /// The list of `node_id`, if it has one. `Ok(Err(()))` for a row that
    /// cannot be read.
    pub fn read_list(
        conn: &Connection,
        node_id: &str,
    ) -> rusqlite::Result<Option<std::result::Result<StoredList, ()>>> {
        let row = conn
            .query_row(
                "SELECT list_id, highest_sealing_gen FROM device_trust_state WHERE node_id = ?1",
                [node_id],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        Ok(
            row.map(|(list, gen)| -> std::result::Result<StoredList, ()> {
                Ok(StoredList {
                    list_id: <[u8; LIST_ID_BYTES]>::try_from(list.as_slice()).map_err(|_| ())?,
                    highest_gen: u32::try_from(gen).map_err(|_| ())?,
                })
            }),
        )
    }

    /// The entries of the list `list_id`, in order. `Ok(Err(()))` when one
    /// cannot be read.
    pub fn read_entries(
        conn: &Connection,
        node_id: &str,
        list_id: &ListId,
    ) -> rusqlite::Result<std::result::Result<Vec<LogEntry>, ()>> {
        let mut statement = conn.prepare(
            "SELECT seq, origin, o, sig, entry_hash, applied_at FROM device_log \
             WHERE node_id = ?1 AND list_id = ?2 ORDER BY seq",
        )?;
        let rows = statement.query_map(params![node_id, list_id.as_slice()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, Vec<u8>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        let mut entries = Vec::new();
        for row in rows {
            let (seq, origin, o, sig, hash, applied_at) = row?;
            let entry = (|| {
                Some(LogEntry {
                    seq: unsigned(seq)?,
                    origin: u8::try_from(origin).ok().and_then(LogOrigin::from_u8)?,
                    o,
                    sig,
                    entry_hash: <[u8; 32]>::try_from(hash.as_slice()).ok()?,
                    applied_at: unsigned(applied_at)?,
                })
            })();
            match entry {
                Some(entry) => entries.push(entry),
                None => return Ok(Err(())),
            }
        }
        Ok(Ok(entries))
    }

    /// A new, empty list for `node_id`: every other row goes.
    pub fn create_list(
        conn: &mut Connection,
        node_id: &str,
        list_id: &ListId,
        highest_gen: u32,
        now: u64,
    ) -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM device_log", [])?;
        tx.execute("DELETE FROM device_trust_state", [])?;
        tx.execute(
            "INSERT INTO device_trust_state \
             (node_id, list_id, highest_sealing_gen, highest_time, created_at) \
             VALUES (?1, ?2, ?3, 0, ?4)",
            params![node_id, list_id.as_slice(), highest_gen, int(now)],
        )?;
        tx.commit()
    }

    /// A local reset: the list's entries go and it gets `list_id`.
    pub fn reset_list(
        conn: &mut Connection,
        node_id: &str,
        list_id: &ListId,
    ) -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM device_log WHERE node_id = ?1", [node_id])?;
        let updated = tx.execute(
            "UPDATE device_trust_state SET list_id = ?2 WHERE node_id = ?1",
            params![node_id, list_id.as_slice()],
        )?;
        if updated != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.commit()
    }

    /// Store one entry of the list `list_id`.
    pub fn append(
        conn: &mut Connection,
        node_id: &str,
        list_id: &ListId,
        entry: &LogEntry,
    ) -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO device_log \
             (node_id, list_id, seq, origin, o, sig, entry_hash, applied_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                node_id,
                list_id.as_slice(),
                int(entry.seq),
                i64::from(entry.origin.as_u8()),
                entry.o,
                entry.sig,
                entry.entry_hash.as_slice(),
                int(entry.applied_at),
            ],
        )?;
        let updated = tx.execute(
            "UPDATE device_trust_state SET highest_time = MAX(highest_time, ?3) \
             WHERE node_id = ?1 AND list_id = ?2",
            params![node_id, list_id.as_slice(), int(entry.applied_at)],
        )?;
        if updated != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.commit()
    }

    /// Whether the list `list_id` holds an entry with exactly `o` and `sig`.
    pub fn has_entry(
        conn: &Connection,
        node_id: &str,
        list_id: &ListId,
        o: &str,
        sig: &[u8],
    ) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM device_log \
             WHERE node_id = ?1 AND list_id = ?2 AND o = ?3 AND sig = ?4)",
            params![node_id, list_id.as_slice(), o, sig],
            |row| row.get(0),
        )
    }

    /// Record `gen` as used (never lowers the stored value).
    pub fn raise_gen(conn: &Connection, node_id: &str, gen: u32) -> rusqlite::Result<()> {
        let updated = conn.execute(
            "UPDATE device_trust_state \
             SET highest_sealing_gen = MAX(highest_sealing_gen, ?2) WHERE node_id = ?1",
            params![node_id, gen],
        )?;
        if updated != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    /// The highest sealing-key generation stored for any link.
    pub fn highest_gen_any(conn: &Connection) -> rusqlite::Result<u32> {
        let gen: Option<i64> = conn.query_row(
            "SELECT MAX(highest_sealing_gen) FROM device_trust_state",
            [],
            |row| row.get(0),
        )?;
        Ok(gen.and_then(|gen| u32::try_from(gen).ok()).unwrap_or(0))
    }

    /// Remove every row but those of `keep`.
    pub fn wipe_except(conn: &mut Connection, keep: Option<&str>) -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        match keep {
            Some(node_id) => {
                tx.execute("DELETE FROM device_log WHERE node_id <> ?1", [node_id])?;
                tx.execute(
                    "DELETE FROM device_trust_state WHERE node_id <> ?1",
                    [node_id],
                )?;
            }
            None => {
                tx.execute("DELETE FROM device_log", [])?;
                tx.execute("DELETE FROM device_trust_state", [])?;
            }
        }
        tx.commit()
    }
}

// Files beside node.key (also `node.pub`, see `identity`).

pub(super) fn read_private(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    match options.open(path) {
        Ok(mut file) => {
            validate_private_file(&file, path)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(store_err)?;
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(store_err(error)),
    }
}

/// Replace `dir/name` with `bytes` atomically (a private file).
pub(super) fn write_private(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = dir.join(name);
    let tmp = dir.join(format!(".{name}-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let result = (|| {
        let mut file = options.open(&tmp).map_err(store_err)?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(store_err)?;
        validate_private_file(&file, &tmp)?;
        // Windows: the handle must be closed before the file is renamed.
        drop(file);
        fs::rename(&tmp, &path).map_err(store_err)?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The anchor file: `None` when there is none, `Err` when it cannot be read.
fn read_anchor(dir: &Path) -> std::result::Result<Option<Anchor>, ()> {
    match read_private(&dir.join(ANCHOR_FILE)) {
        Ok(None) => Ok(None),
        Ok(Some(bytes)) => std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| Anchor::parse_text(text).ok())
            .map(Some)
            .ok_or(()),
        Err(_) => Err(()),
    }
}

fn write_anchor(dir: &Path, anchor: &Anchor) -> Result<()> {
    let text = super::device_trust::wire::canonical_text(&anchor.to_json());
    write_private(dir, ANCHOR_FILE, text.as_bytes())
}

fn remove_anchor(dir: &Path) -> Result<()> {
    match fs::remove_file(dir.join(ANCHOR_FILE)) {
        Ok(()) => sync_dir(dir),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(store_err(error)),
    }
}

/// What the sealing key file gave.
enum KeyFile {
    Missing,
    Key(SealingKey),
    /// Damaged or unreadable: a new key is made.
    Unusable,
    /// This logon cannot open it (Windows DPAPI without the user's sign-in).
    Unavailable,
}

fn unprotect(stored: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    #[cfg(windows)]
    return super::dpapi::unprotect(stored)
        .map(Zeroizing::new)
        .map_err(CloudError::KeyUnavailable);
    #[cfg(not(windows))]
    Ok(Zeroizing::new(stored.to_vec()))
}

fn protect(plain: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    #[cfg(windows)]
    return super::dpapi::protect(plain)
        .map(Zeroizing::new)
        .map_err(CloudError::KeyUnavailable);
    #[cfg(not(windows))]
    Ok(Zeroizing::new(plain.to_vec()))
}

fn read_sealing_key(dir: &Path) -> KeyFile {
    match read_private(&dir.join(SEALING_KEY_FILE)) {
        Ok(None) => KeyFile::Missing,
        Ok(Some(stored)) => match unprotect(&stored) {
            Ok(plain) => SealingKey::from_file_bytes(&plain)
                .map(KeyFile::Key)
                .unwrap_or(KeyFile::Unusable),
            Err(CloudError::KeyUnavailable(_)) => KeyFile::Unavailable,
            Err(_) => KeyFile::Unusable,
        },
        Err(_) => KeyFile::Unusable,
    }
}

fn write_sealing_key(dir: &Path, key: &SealingKey) -> Result<()> {
    let stored = protect(&key.to_file_bytes())?;
    write_private(dir, SEALING_KEY_FILE, &stored)
}

fn random_op_id() -> std::result::Result<[u8; 16], &'static str> {
    let mut op_id = [0u8; 16];
    getrandom::getrandom(&mut op_id).map_err(|_| NO_RANDOMNESS)?;
    Ok(op_id)
}

/// Who a list change is audited as: the caller, and whether the change
/// came from the cloud's queue of operations kept while the recorder was
/// offline (`"queued": true` in the entry's details).
#[derive(Clone, Copy)]
struct AuditAs<'a> {
    caller: &'a Caller,
    queued: bool,
}

/// A list change for the audit log.
fn change_entries(audit: AuditAs<'_>, change: &Change, origin: LogOrigin) -> Vec<NewEntry> {
    let details = |mut details: Value| {
        if audit.queued {
            if let Some(map) = details.as_object_mut() {
                map.insert("queued".into(), Value::Bool(true));
            }
        }
        details
    };
    let by = origin.as_str();
    let caller = audit.caller;
    match change {
        Change::Added { public } => vec![NewEntry::new(
            caller,
            Action::DeviceAdded,
            super::device_trust::device_id(public),
            details(json!({"by": by})),
            true,
        )],
        Change::Revoked { publics } => publics
            .iter()
            .map(|public| {
                NewEntry::new(
                    caller,
                    Action::DeviceRevoked,
                    super::device_trust::device_id(public),
                    details(json!({"by": by})),
                    true,
                )
            })
            .collect(),
        Change::RoleChanged { public, from, to } => vec![NewEntry::new(
            caller,
            Action::DeviceRoleChanged,
            super::device_trust::device_id(public),
            details(json!({"by": by, "from": from.as_str(), "to": to.as_str()})),
            true,
        )],
        Change::PolicyChanged { public } => vec![NewEntry::new(
            caller,
            Action::DevicePolicyChanged,
            super::device_trust::device_id(public),
            details(json!({"by": by})),
            true,
        )],
        Change::Renewed { public, from, to } => vec![NewEntry::new(
            caller,
            Action::DeviceRenewed,
            super::device_trust::device_id(public),
            details(json!({"by": by, "from": from, "expires_at": to})),
            true,
        )],
    }
}

/// The device list of the current link, with what routes requests through
/// it.
#[derive(Default)]
pub struct DeviceTrust {
    db: Option<Arc<Mutex<Connection>>>,
    audit: Option<Arc<AuditLog>>,
    /// The link (node id) the state below was loaded for.
    loaded_for: Option<String>,
    log: Option<DeviceLog>,
    keys: Option<SealingKeys>,
    /// The sealing key is in memory only.
    ephemeral_key: bool,
    freshness: Option<Freshness>,
    replay: ReplayCache,
    codes: PairingCodeState,
    /// Why remote devices are refused ([`ROLLED_BACK`], [`DAMAGED`],
    /// [`UNAVAILABLE`]).
    problem: Option<&'static str>,
    /// Rate limits and used confirmations of assistant devices.
    mcp: McpGuard,
}

impl DeviceTrust {
    /// Use the recorder database `db` (and the audit log).
    pub fn attach(&mut self, db: Arc<Mutex<Connection>>, audit: Option<Arc<AuditLog>>) {
        self.db = Some(db);
        self.audit = audit;
        self.loaded_for = None;
    }

    pub fn is_attached(&self) -> bool {
        self.db.is_some()
    }

    fn record(&self, entry: NewEntry) {
        if let Some(audit) = &self.audit {
            audit.record(entry);
        }
    }

    fn clear(&mut self) {
        self.loaded_for = None;
        self.log = None;
        self.keys = None;
        self.ephemeral_key = false;
        self.freshness = None;
        self.replay = ReplayCache::default();
        self.codes.cancel();
        self.problem = None;
        self.mcp = McpGuard::default();
    }

    fn db(&self) -> Result<Arc<Mutex<Connection>>> {
        self.db
            .clone()
            .ok_or_else(|| CloudError::Store("the device list has no database".into()))
    }

    /// While not linked: remove what an earlier link left (the anchor, then
    /// the rows), as after an unlink.
    pub fn clean_up_unlinked(&mut self, dir: &Path) -> Result<()> {
        self.clear();
        remove_anchor(dir)?;
        if let Some(db) = &self.db {
            let mut conn = db
                .lock()
                .map_err(|_| CloudError::Store("database lock poisoned".into()))?;
            store::wipe_except(&mut conn, None).map_err(store_err)?;
        }
        Ok(())
    }

    /// The link was unlinked (its unlinked state is saved): remove the
    /// anchor, then the list.
    pub fn wipe(&mut self, dir: &Path) -> Result<()> {
        self.clean_up_unlinked(dir)
    }

    /// Load the list of `link` unless it is loaded already.
    pub fn ensure(&mut self, link: &Link<'_>, now: u64, at: Instant) {
        if self.loaded_for.as_deref() != Some(link.node_id) {
            self.load(link, now, at);
        }
    }

    /// Load (or, the first time, create) the list of `link`, check it
    /// against the anchor and start its sealing key.
    pub fn load(&mut self, link: &Link<'_>, now: u64, at: Instant) {
        self.clear();
        self.loaded_for = Some(link.node_id.to_owned());
        if self.db.is_none() {
            self.problem = Some(UNAVAILABLE);
            return;
        }
        if let Err(error) = self.try_load(link, now, at) {
            tracing::error!(%error, "The approved device list could not be loaded");
            self.log = None;
            self.problem.get_or_insert(UNAVAILABLE);
        }
    }

    fn try_load(&mut self, link: &Link<'_>, now: u64, at: Instant) -> Result<()> {
        let db = self.db()?;
        let (stored, entries) = {
            let mut conn = db
                .lock()
                .map_err(|_| CloudError::Store("database lock poisoned".into()))?;
            store::wipe_except(&mut conn, Some(link.node_id)).map_err(store_err)?;
            match store::read_list(&conn, link.node_id).map_err(store_err)? {
                None => (None, Vec::new()),
                Some(Err(())) => {
                    self.damaged(link, "its state cannot be read");
                    return Ok(());
                }
                Some(Ok(stored)) => {
                    match store::read_entries(&conn, link.node_id, &stored.list_id)
                        .map_err(store_err)?
                    {
                        Ok(entries) => (Some(stored), entries),
                        Err(()) => {
                            self.damaged(link, "an entry cannot be read");
                            return Ok(());
                        }
                    }
                }
            }
        };
        let anchor = read_anchor(link.dir);
        let Some(stored) = stored else {
            // No list yet: the first start of this link (or the first since
            // the update that added the list). An anchor naming this link
            // means the database lost it.
            if matches!(&anchor, Ok(Some(anchor)) if anchor.node_id == link.node_id) {
                self.rolled_back(link, None, anchor.ok().flatten().as_ref());
                return Ok(());
            }
            return self.create_list(link, now, at, false);
        };
        let log = match DeviceLog::rebuild(
            link.node_id,
            &link.ik_pub(),
            link.tenant,
            stored.list_id,
            &entries,
        ) {
            Ok(log) => log,
            Err(error) => {
                self.damaged(link, &error.to_string());
                return Ok(());
            }
        };
        let anchor = match anchor {
            Ok(anchor) => anchor,
            Err(()) => {
                self.rolled_back(link, Some(&log), None);
                return Ok(());
            }
        };
        match log.compare_anchor(anchor.as_ref()) {
            AnchorComparison::Match => {}
            AnchorComparison::DbAhead => {
                if let Err(error) = write_anchor(link.dir, &log.anchor()) {
                    tracing::warn!(%error, "Could not bring the device list's anchor up to date");
                }
            }
            AnchorComparison::RolledBack => {
                self.rolled_back(link, Some(&log), anchor.as_ref());
                return Ok(());
            }
        }
        self.log = Some(log);
        self.start_keys(link, stored.highest_gen, false, now, at)?;
        self.freshness = Some(Freshness::new(at).map_err(|e| CloudError::Store(e.to_string()))?);
        Ok(())
    }

    fn damaged(&mut self, link: &Link<'_>, why: &str) {
        tracing::error!(
            node_id = %link.node_id,
            why,
            "The approved device list is damaged: remote devices are refused until a local admin resets it"
        );
        self.log = None;
        self.problem = Some(DAMAGED);
    }

    fn rolled_back(&mut self, link: &Link<'_>, log: Option<&DeviceLog>, anchor: Option<&Anchor>) {
        tracing::error!(
            node_id = %link.node_id,
            stored_seq = log.map(DeviceLog::seq),
            anchor_seq = anchor.map(|anchor| anchor.seq),
            "The approved device list is older than its anchor (the database was put back): \
             remote devices are refused until a local admin resets it"
        );
        self.record(NewEntry::new(
            &Caller::system(),
            Action::DeviceListRolledBack,
            link.node_id,
            json!({
                "stored_seq": log.map(DeviceLog::seq),
                "anchor_seq": anchor.map(|anchor| anchor.seq),
            }),
            false,
        ));
        self.log = None;
        self.problem = Some(ROLLED_BACK);
    }

    /// A new, empty list for `link` (a new link, a link made again, or a
    /// reset without a usable stored state): a new list id, a new anchor,
    /// a new sealing key and a new freshness value. The list is taken into
    /// memory only once all of them are in place. With `anchor_required`
    /// (a reset), an anchor that cannot be written is an error; otherwise
    /// the next start finds the database ahead and writes it then.
    fn create_list(
        &mut self,
        link: &Link<'_>,
        now: u64,
        at: Instant,
        anchor_required: bool,
    ) -> Result<()> {
        let db = self.db()?;
        let list_id = generate_list_id().map_err(|e| CloudError::Store(e.to_string()))?;
        let file_gen = match read_sealing_key(link.dir) {
            KeyFile::Key(key) => key.gen(),
            _ => 0,
        };
        let highest = {
            let mut conn = db
                .lock()
                .map_err(|_| CloudError::Store("database lock poisoned".into()))?;
            let highest = store::highest_gen_any(&conn)
                .map_err(store_err)?
                .max(file_gen)
                .max(self.keys.as_ref().map_or(0, SealingKeys::highest_gen));
            store::create_list(&mut conn, link.node_id, &list_id, highest, now)
                .map_err(store_err)?;
            highest
        };
        let log = DeviceLog::new(link.node_id, &link.ik_pub(), link.tenant, list_id)
            .map_err(|e| CloudError::Store(e.to_string()))?;
        self.start_keys(link, highest, true, now, at)?;
        let freshness = Freshness::new(at).map_err(|e| CloudError::Store(e.to_string()))?;
        match write_anchor(link.dir, &log.anchor()) {
            Ok(()) => {}
            Err(error) if anchor_required => return Err(error),
            Err(error) => {
                // The next start finds the database ahead and writes it then.
                tracing::warn!(%error, "Could not write the device list's anchor");
            }
        }
        tracing::info!(node_id = %link.node_id, "A new approved device list was started");
        self.freshness = Some(freshness);
        self.log = Some(log);
        self.problem = None;
        Ok(())
    }

    /// Start the sealing key: the file's when it is current (and `fresh`
    /// is not asked for), otherwise a new one a generation above every one
    /// used, whose generation is stored before the key is written or shown.
    fn start_keys(
        &mut self,
        link: &Link<'_>,
        highest: u32,
        fresh: bool,
        now: u64,
        _at: Instant,
    ) -> Result<()> {
        let file = read_sealing_key(link.dir);
        let (file_key, unavailable) = match file {
            KeyFile::Key(key) => (Some(key), false),
            KeyFile::Missing => (None, false),
            KeyFile::Unusable => {
                tracing::warn!("The sealing key file is damaged; a new sealing key is made");
                (None, false)
            }
            KeyFile::Unavailable => (None, true),
        };
        let (file_key, highest) = if fresh {
            let file_gen = file_key.as_ref().map_or(0, SealingKey::gen);
            (None, highest.max(file_gen))
        } else {
            (file_key, highest)
        };
        let startup =
            startup_key(file_key, highest, now).map_err(|e| CloudError::Store(e.to_string()))?;
        let mut ephemeral = unavailable;
        if startup.is_new {
            self.raise_gen(link, startup.key.gen())?;
            if !unavailable {
                match write_sealing_key(link.dir, &startup.key) {
                    Ok(()) => {}
                    Err(error) => {
                        tracing::warn!(%error, "The sealing key is kept in memory only");
                        ephemeral = true;
                    }
                }
            }
        }
        if unavailable {
            tracing::info!(
                "The sealing key file cannot be opened in this logon; a new sealing key is \
                 used from memory until the recorder restarts"
            );
        }
        self.keys = Some(
            SealingKeys::new(startup.key, highest).map_err(|e| CloudError::Store(e.to_string()))?,
        );
        self.ephemeral_key = ephemeral;
        Ok(())
    }

    fn raise_gen(&self, link: &Link<'_>, gen: u32) -> Result<()> {
        let db = self.db()?;
        let conn = db
            .lock()
            .map_err(|_| CloudError::Store("database lock poisoned".into()))?;
        store::raise_gen(&conn, link.node_id, gen).map_err(store_err)
    }

    /// Replace the sealing key when it is 30 days old; the previous one
    /// still opens requests for 10 minutes.
    fn rotate_keys_if_due(&mut self, link: &Link<'_>, now: u64, at: Instant) {
        let Some(keys) = self.keys.as_mut() else {
            return;
        };
        keys.forget_expired(at);
        if !keys.needs_rotation(now) && now < keys.current().statement_not_after() {
            return;
        }
        let Some(gen) = keys.highest_gen().checked_add(1) else {
            return;
        };
        let next = match SealingKey::generate(gen, now) {
            Ok(next) => next,
            Err(error) => {
                tracing::warn!(%error, "Could not make a new sealing key");
                return;
            }
        };
        if let Err(error) = self.raise_gen(link, gen) {
            tracing::warn!(%error, "Could not store the new sealing key's generation");
            return;
        }
        if !self.ephemeral_key {
            if let Err(error) = write_sealing_key(link.dir, &next) {
                tracing::warn!(%error, "The new sealing key is kept in memory only");
                self.ephemeral_key = true;
            }
        }
        if let Some(keys) = self.keys.as_mut() {
            match keys.rotate_to(next, at) {
                Ok(_) => tracing::info!(gen, "The sealing key was replaced"),
                Err(error) => tracing::warn!(%error, "Could not replace the sealing key"),
            }
        }
    }

    /// The link was made (again): a new list, a new anchor and a new
    /// sealing key.
    pub fn start_new_link(&mut self, link: &Link<'_>, now: u64, at: Instant) -> Result<()> {
        let previous = self.keys.take();
        self.clear();
        self.keys = previous;
        self.loaded_for = Some(link.node_id.to_owned());
        let created = self.create_list(link, now, at, false);
        if created.is_err() {
            self.keys = None;
            self.log = None;
            self.problem = Some(UNAVAILABLE);
        }
        created
    }

    /// A local admin's reset: a new list id, an empty list, a new sealing
    /// key of a higher generation, a new freshness value and a new anchor
    /// at `seq` 0. Clears a rolled-back or damaged list.
    ///
    /// Once the database holds the new list, the old one is no longer
    /// served (see the module documentation). If anything after that step
    /// fails, remote devices and pairing stay refused and the error is
    /// returned, so the admin resets again.
    pub fn reset(&mut self, link: &Link<'_>, now: u64, at: Instant) -> Result<Value> {
        let db = self.db()?;
        let list_id = generate_list_id().map_err(|e| CloudError::Store(e.to_string()))?;
        let reset_existing = {
            let mut conn = db
                .lock()
                .map_err(|_| CloudError::Store("database lock poisoned".into()))?;
            match store::reset_list(&mut conn, link.node_id, &list_id) {
                Ok(()) => true,
                // No usable state row: start over completely.
                Err(_) => false,
            }
        };
        // From here on the old list must not be served, whatever happens.
        self.stop_serving(link);
        let finished = if reset_existing {
            self.finish_reset(link, list_id, now, at)
        } else {
            self.create_list(link, now, at, true)
        };
        if let Err(error) = finished {
            tracing::error!(
                %error,
                node_id = %link.node_id,
                "The approved device list could not be reset: remote devices are refused \
                 until the reset is made again"
            );
            self.log = None;
            self.problem = Some(UNAVAILABLE);
            return Err(error);
        }
        let log = self
            .log
            .as_ref()
            .ok_or_else(|| CloudError::Store("the device list was not reset".into()))?;
        tracing::warn!(node_id = %link.node_id, "The approved device list was reset");
        Ok(json!({
            "list": super::device_trust::wire::b64(log.list_id()),
            "seq": log.seq(),
        }))
    }

    /// Stop serving the list in memory: no list, remote devices refused,
    /// no pairing code, an empty replay cache and no freshness value.
    fn stop_serving(&mut self, link: &Link<'_>) {
        self.loaded_for = Some(link.node_id.to_owned());
        self.log = None;
        self.problem = Some(UNAVAILABLE);
        self.replay = ReplayCache::default();
        self.codes.cancel();
        self.freshness = None;
    }

    /// The rest of a reset whose database step stored the empty list
    /// `list_id`: a new sealing key (its generation stored first), a new
    /// freshness value, the new anchor, and only then the new list in
    /// memory.
    fn finish_reset(
        &mut self,
        link: &Link<'_>,
        list_id: ListId,
        now: u64,
        at: Instant,
    ) -> Result<()> {
        let db = self.db()?;
        let log = DeviceLog::new(link.node_id, &link.ik_pub(), link.tenant, list_id)
            .map_err(|e| CloudError::Store(e.to_string()))?;
        let stored_gen = {
            let conn = db
                .lock()
                .map_err(|_| CloudError::Store("database lock poisoned".into()))?;
            match store::read_list(&conn, link.node_id).map_err(store_err)? {
                Some(Ok(stored)) => stored.highest_gen,
                _ => 0,
            }
        };
        let highest = stored_gen.max(self.keys.as_ref().map_or(0, SealingKeys::highest_gen));
        // A new key, and the previous one dropped: a request sealed before
        // the reset cannot be opened after it.
        self.start_keys(link, highest, true, now, at)?;
        let freshness = Freshness::new(at).map_err(|e| CloudError::Store(e.to_string()))?;
        write_anchor(link.dir, &log.anchor())?;
        self.freshness = Some(freshness);
        self.log = Some(log);
        self.problem = None;
        Ok(())
    }

    /// `device_trust` for the signed configuration pull and the queued
    /// operations' pull and answers, or `None` while the list cannot be
    /// used (browsers then refuse to seal requests).
    pub fn proof(&mut self, link: &Link<'_>, now: u64, at: Instant) -> Option<Value> {
        self.ensure(link, now, at);
        if self.problem.is_some() {
            return None;
        }
        self.rotate_keys_if_due(link, now, at);
        let freshness = self.freshness.as_mut()?;
        freshness.refresh(at).ok()?;
        let rn = freshness.current();
        let keys = self.keys.as_ref()?;
        let log = self.log.as_ref()?;
        let proof = DeviceTrustProof {
            rn,
            sealing: keys.current().statement(link.ik, link.node_id).ok()?,
            head: log.head_statement(link.ik, log.state().clock(now)).ok()?,
        };
        Some(proof.to_json())
    }

    /// `devices` in `cloud.status`: `{"count","owners","problem"}`.
    pub fn summary(&self, now: u64) -> Value {
        let (count, owners) = self.log.as_ref().map_or((0, 0), |log| {
            let state = log.state();
            let now = state.clock(now);
            let active: Vec<&DeviceRecord> = state
                .devices()
                .filter(|record| !record.is_expired(now))
                .collect();
            let owners = active
                .iter()
                .filter(|record| {
                    record.kind.is_interactive() && record.role == Some(DeviceRole::Owner)
                })
                .count();
            (active.len(), owners)
        });
        json!({"count": count, "owners": owners, "problem": self.problem})
    }

    // Routing.

    /// Route one relayed web-portal request (see the module documentation).
    pub fn route(
        &mut self,
        link: &Link<'_>,
        method: &str,
        request_id: &str,
        params: &Value,
        now: u64,
        at: Instant,
    ) -> Routed {
        self.ensure(link, now, at);
        let Some(envelope) = params.get("sealed") else {
            return Routed::Done(if method == APPLY_METHOD {
                self.relay_apply(link, params, now, at)
            } else {
                Err(SEALED_REQUIRED.into())
            });
        };
        if params.as_object().is_none_or(|params| params.len() != 1) {
            return Routed::Done(Err(MALFORMED.into()));
        }
        if let Some(problem) = self.problem {
            return Routed::Done(Err(problem_error(problem)));
        }
        self.rotate_keys_if_due(link, now, at);
        let ik_pub = link.ik_pub();
        let ctx = OpenContext {
            node_id: link.node_id,
            ik_pub: &ik_pub,
            method,
            request_id,
        };
        let Some(keys) = self.keys.as_ref() else {
            return Routed::Done(Err(problem_error(UNAVAILABLE)));
        };
        let opened = match open_request(keys, at, &ctx, envelope) {
            Ok(opened) => opened,
            Err(error) if error.is_unopened() => {
                return Routed::Done(Err(error.plaintext_code().into()))
            }
            Err(error) => return Routed::Done(Err(error.code().into())),
        };
        let verified = match opened.verify_signature() {
            Ok(verified) => verified,
            Err(error) => return Routed::Done(Err(error.code().into())),
        };
        let reply = PendingReply {
            method: method.to_owned(),
            request_id: request_id.to_owned(),
            reply_key: *verified.reply_key(),
            assistant: false,
        };
        // The freshness value first, for every request.
        let Some(freshness) = self.freshness.as_mut() else {
            return Routed::Done(Err(problem_error(UNAVAILABLE)));
        };
        if freshness.refresh(at).is_err() {
            return Routed::Done(Err(NO_RANDOMNESS.into()));
        }
        if !freshness.accepts(verified.rn()) {
            let current = freshness.current();
            return self.sealed(
                link,
                &reply,
                ReplyOutcome::Err {
                    error: "The request is stale; send it again with the current value".into(),
                    code: "stale".into(),
                    rn: Some(current),
                },
                now,
            );
        }
        if method == PAIR_METHOD {
            return self.pair(link, &verified, &reply, now, at);
        }
        // Every other request: a device on the list, once, allowed its role.
        let record = self.log.as_ref().and_then(|log| {
            let state = log.state();
            state
                .lookup_listed_device(verified.device())
                .map(|record| (record.clone(), record.is_expired(state.clock(now))))
        });
        let record = match record {
            Some((record, false)) => record,
            Some((record, true)) if record.kind == DeviceKind::Mcp => {
                let refusal = Refusal::new(
                    DEVICE_EXPIRED,
                    "This assistant's approval has expired; renew it from a trusted browser or phone",
                );
                return self.assistant_refused(link, &reply, &record, method, &refusal, now);
            }
            _ => return self.refused(link, &reply, DEVICE_NOT_APPROVED, now),
        };
        let admitted = match self.freshness.as_mut() {
            Some(freshness) => self.replay.admit(&verified, &record, freshness, at),
            None => return Routed::Done(Err(problem_error(UNAVAILABLE))),
        };
        if let Err(error) = admitted {
            let rn = match &error {
                super::device_trust::FreshnessError::Stale { current } => Some(*current),
                _ => None,
            };
            return self.sealed(
                link,
                &reply,
                ReplyOutcome::Err {
                    error: error.to_string(),
                    code: error.code().into(),
                    rn,
                },
                now,
            );
        }
        let mut actor = PortalActor::from_record(&record, link.tenant);
        if record.kind == DeviceKind::Mcp {
            // An assistant: only the assistant methods, under its policy,
            // and every request audited (refusals here, the rest where
            // they run).
            let mut params = verified.into_params();
            params.remove("_portal_viewer");
            let Some(state) = self.log.as_ref().map(DeviceLog::state) else {
                return Routed::Done(Err(problem_error(UNAVAILABLE)));
            };
            let admitted = if allowed_for_actor(&actor, method) {
                self.mcp
                    .admit(state, &record, method, &params, McpSource::Cloud, now, at)
            } else {
                Err(Refusal::new(
                    NOT_ALLOWED,
                    "An assistant may not make this request",
                ))
            };
            match admitted {
                Ok(grant) => actor.mcp = Some(Box::new(grant)),
                Err(refusal) => {
                    return self.assistant_refused(link, &reply, &record, method, &refusal, now)
                }
            }
            let mut reply = reply;
            reply.assistant = true;
            return Routed::Handle {
                actor,
                params: Value::Object(params),
                reply,
            };
        }
        if !allowed_for_actor(&actor, method) {
            return self.refused(link, &reply, NOT_ALLOWED, now);
        }
        match method {
            APPLY_METHOD => {
                let caller = Caller::portal_device(&actor.user_id, &actor.device_id);
                let outcome = match ApplyParams::from_params(verified.params(), true) {
                    Ok(apply) => Ok(self.apply_all(link, apply, &caller, now, at)),
                    Err(error) => Err(error.code()),
                };
                match outcome {
                    Ok(result) => self.sealed(link, &reply, ReplyOutcome::Ok(result), now),
                    Err(code) => self.refused(link, &reply, code, now),
                }
            }
            LIST_METHOD => {
                if let Err(error) = check_list_params(verified.params()) {
                    return self.refused(link, &reply, error.code(), now);
                }
                match self.list_result(link, &actor, now) {
                    Some(result) => self.sealed(link, &reply, ReplyOutcome::Ok(result), now),
                    None => Routed::Done(Err(problem_error(UNAVAILABLE))),
                }
            }
            _ => {
                let mut params = verified.into_params();
                // Who asks is `actor`, from the list; never anything sent.
                // Every method alike: no parameter only the recorder sets
                // (`_portal_viewer`, `_nw_web_viewer`, ...) passes from here.
                strip_recorder_context(&mut params);
                Routed::Handle {
                    actor,
                    params: Value::Object(params),
                    reply,
                }
            }
        }
    }

    /// Seal the portal handler's answer to `reply`, with the head after it.
    pub fn seal_answer(
        &mut self,
        link: &Link<'_>,
        reply: &PendingReply,
        outcome: &std::result::Result<Value, String>,
        now: u64,
    ) -> std::result::Result<Value, String> {
        let outcome = match outcome {
            Ok(result) => ReplyOutcome::Ok(result.clone()),
            Err(error) => ReplyOutcome::Err {
                error: error.clone(),
                code: reply
                    .assistant
                    .then(|| mcp_policy::refusal_code(error))
                    .flatten()
                    .unwrap_or("refused")
                    .into(),
                rn: None,
            },
        };
        match self.sealed(link, reply, outcome, now) {
            Routed::Done(done) => done,
            Routed::Handle { .. } => Err(problem_error(UNAVAILABLE)),
        }
    }

    /// An assistant request refused before it ran: audited, and answered
    /// with the refusal's code and text.
    fn assistant_refused(
        &self,
        link: &Link<'_>,
        reply: &PendingReply,
        record: &DeviceRecord,
        method: &str,
        refusal: &Refusal,
        now: u64,
    ) -> Routed {
        self.record(mcp_policy::audit_entry(
            &record.device_id,
            &record.label,
            McpSource::Cloud,
            method,
            Some(refusal),
        ));
        self.sealed(
            link,
            reply,
            ReplyOutcome::Err {
                error: refusal.to_string(),
                code: refusal.code.into(),
                rn: None,
            },
            now,
        )
    }

    fn refused(&self, link: &Link<'_>, reply: &PendingReply, code: &str, now: u64) -> Routed {
        let error = match code {
            DEVICE_NOT_APPROVED => "This browser or phone is not approved on this recorder",
            NOT_ALLOWED => "This device's role does not allow this request",
            _ => "The request was refused",
        };
        self.sealed(
            link,
            reply,
            ReplyOutcome::Err {
                error: error.into(),
                code: code.into(),
                rn: None,
            },
            now,
        )
    }

    fn sealed(
        &self,
        link: &Link<'_>,
        reply: &PendingReply,
        outcome: ReplyOutcome,
        now: u64,
    ) -> Routed {
        let Some(log) = self.log.as_ref() else {
            return Routed::Done(Err(problem_error(self.problem.unwrap_or(UNAVAILABLE))));
        };
        let head = match log.head_statement(link.ik, log.state().clock(now)) {
            Ok(head) => head,
            Err(error) => return Routed::Done(Err(error.code().into())),
        };
        let to = ReplyTo {
            node_id: link.node_id,
            method: &reply.method,
            request_id: &reply.request_id,
            reply_key: &reply.reply_key,
        };
        Routed::Done(
            seal_reply(&to, &outcome, &head)
                .map(|envelope| json!({"sealed": envelope.to_json()}))
                .map_err(|error| error.code().to_owned()),
        )
    }

    fn list_result(&self, link: &Link<'_>, actor: &PortalActor, now: u64) -> Option<Value> {
        let log = self.log.as_ref()?;
        let head = log.head_statement(link.ik, log.state().clock(now)).ok()?;
        let devices = log
            .state()
            .list_for_actor(actor)
            .into_iter()
            .map(ListedDevice::from_record)
            .collect();
        Some(ListResult { devices, head }.to_json())
    }

    /// `devices.pair`: checked against the active code, added by the
    /// recorder with the code's role and kind.
    fn pair(
        &mut self,
        link: &Link<'_>,
        verified: &VerifiedRequest,
        reply: &PendingReply,
        now: u64,
        at: Instant,
    ) -> Routed {
        let ik_pub = link.ik_pub();
        let grant = match self
            .codes
            .check(verified, link.node_id, &ik_pub, link.tenant, at)
        {
            Ok(grant) => grant,
            Err(error) => {
                // The reason stays here: the device gets one answer for
                // every refusal, so a key that is not on the list cannot
                // tell whether a code is active.
                tracing::info!(reason = error.code(), "A pairing request was refused");
                return self.sealed(
                    link,
                    reply,
                    ReplyOutcome::Err {
                        error: "The pairing request was refused".into(),
                        code: PAIRING_REFUSED.into(),
                        rn: None,
                    },
                    now,
                );
            }
        };
        let public = grant.device.public;
        let target = Target::Add(AddTarget {
            public,
            kind: grant.kind,
            user_id: grant.device.user_id.clone(),
            role: Some(grant.role),
            label: grant.device.label.clone(),
            policy: Value::Null,
            expires_at: None,
        });
        let caller = Caller::portal_device(
            &grant.device.user_id,
            &super::device_trust::device_id(&public),
        );
        if let Err(code) = self.apply_local_target(link, target, Some(&caller), now, at) {
            return self.refused(link, reply, code, now);
        }
        let (Some(log), Some(keys)) = (self.log.as_ref(), self.keys.as_ref()) else {
            return Routed::Done(Err(problem_error(UNAVAILABLE)));
        };
        let Some(record) = log.state().lookup_active_device(&public, now) else {
            return self.refused(link, reply, STORE_FAILED, now);
        };
        let result = (|| {
            Some(PairResult {
                confirm: grant
                    .confirm(link.node_id, &ik_pub, &public, log.seq(), &log.head())
                    .ok()?,
                sealing: keys.current().statement(link.ik, link.node_id).ok()?,
                device: ListedDevice::from_record(record),
            })
        })();
        match result {
            Some(result) => {
                tracing::info!(
                    device_id = %record.device_id,
                    role = %grant.role,
                    kind = %grant.kind,
                    "A device was paired with this recorder"
                );
                self.sealed(link, reply, ReplyOutcome::Ok(result.to_json()), now)
            }
            None => self.refused(link, reply, STORE_FAILED, now),
        }
    }

    /// The unsealed `devices.apply` of the cloud's relay.
    fn relay_apply(
        &mut self,
        link: &Link<'_>,
        params: &Value,
        now: u64,
        at: Instant,
    ) -> std::result::Result<Value, String> {
        if let Some(problem) = self.problem {
            return Err(problem_error(problem));
        }
        let params = params.as_object().ok_or_else(|| MALFORMED.to_owned())?;
        let apply =
            ApplyParams::from_params(params, false).map_err(|error| error.code().to_owned())?;
        Ok(self.apply_all(link, apply, &Caller::portal(), now, at))
    }

    /// Apply each operation in order; one refused does not stop the rest.
    fn apply_all(
        &mut self,
        link: &Link<'_>,
        apply: ApplyParams,
        caller: &Caller,
        now: u64,
        at: Instant,
    ) -> Value {
        let results = apply
            .ops
            .iter()
            .map(|item| {
                let outcome = self.apply_item(link, item, caller, now, at);
                OpResult::for_op(item.o(), outcome)
            })
            .collect();
        ApplyResult { results }.to_json()
    }

    /// `accept`, `no_change` or an error code.
    fn apply_item(
        &mut self,
        link: &Link<'_>,
        item: &ApplyItem,
        caller: &Caller,
        now: u64,
        at: Instant,
    ) -> &'static str {
        let Some(log) = self.log.as_ref() else {
            return UNAVAILABLE;
        };
        let prepared = match item {
            ApplyItem::Signed(signed) => log.prepare_signed(signed, now),
            ApplyItem::Relay(o) => log.prepare_relay(o, now),
        };
        let audit = AuditAs {
            caller,
            queued: false,
        };
        self.store_prepared(link, prepared, Some(audit), now, at)
    }

    // Operations the cloud kept while the recorder was offline.

    /// The list to pull queued operations for, or `None` while remote
    /// devices are refused (rolled back, damaged, unavailable): nothing is
    /// pulled, applied or answered then.
    pub fn queue_list(&mut self, link: &Link<'_>, now: u64, at: Instant) -> Option<ListId> {
        self.ensure(link, now, at);
        if self.problem.is_some() {
            return None;
        }
        self.log.as_ref().map(|log| *log.list_id())
    }

    /// Apply operations pulled for the list `list`: the signed ones, then
    /// the relay's, each as `devices.apply` would (see
    /// [`super::device_trust::queue`]).
    ///
    /// Only answers that hold are returned: `accept`, `no_change` and the
    /// operation's own error code (`wrong_list` for one made for an
    /// earlier list). Nothing is applied or answered while the list cannot
    /// be used or is no longer `list` (a reset in between), and the batch
    /// stops at an operation that could not be stored: it and the ones
    /// after it are left for the cloud to send again, in order
    /// ([`QueueOutcome::stopped`]).
    ///
    /// When the signed operations fill their batch ([`MAX_PULLED_OPS`]),
    /// more signed ones may wait behind them, so the relay's are neither
    /// applied nor answered: a relay removal or lowered role never
    /// overtakes an older signed operation still waiting in the next pull.
    /// They come again with a later pull.
    ///
    /// An operation already in the log exactly as sent (its answer was
    /// lost, so the cloud sent it again) is answered `no_change`: it was
    /// applied when it first came, and nothing changes now.
    pub fn apply_queued(
        &mut self,
        link: &Link<'_>,
        list: &ListId,
        pulled: &PulledOps,
        now: u64,
        at: Instant,
    ) -> QueueOutcome {
        self.ensure(link, now, at);
        let mut outcome = QueueOutcome::default();
        let usable =
            self.problem.is_none() && self.log.as_ref().is_some_and(|log| log.list_id() == list);
        if !usable {
            outcome.held = pulled.len();
            outcome.stopped = true;
            return outcome;
        }
        let relay_waits = pulled.signed.len() >= MAX_PULLED_OPS;
        let ops: Vec<&QueuedOp> = if relay_waits {
            pulled.signed.iter().collect()
        } else {
            pulled.in_order().collect()
        };
        let mut refused = 0_usize;
        for (index, queued) in ops.iter().enumerate() {
            let result = self.apply_one_queued(link, queued, now, at);
            if is_transient(result) {
                outcome.held = pulled.len() - index;
                outcome.stopped = true;
                tracing::warn!(
                    code = result,
                    left = outcome.held,
                    "Queued device list changes were not applied; the cloud sends them again"
                );
                break;
            }
            if !matches!(result, "accept" | "no_change") {
                refused += 1;
            }
            outcome.changed |= result == "accept";
            outcome.results.push(OpResult {
                op_id: queued.op_id,
                result: result.to_owned(),
            });
        }
        if relay_waits && !outcome.stopped {
            outcome.held = pulled.relay.len();
        }
        if refused > 0 {
            tracing::info!(
                refused,
                "Queued device list changes were refused (each answered to the cloud)"
            );
        }
        outcome
    }

    /// `accept`, `no_change` or an error code for one queued operation.
    fn apply_one_queued(
        &mut self,
        link: &Link<'_>,
        queued: &QueuedOp,
        now: u64,
        at: Instant,
    ) -> &'static str {
        let item = match &queued.item {
            Ok(item) => item,
            Err(error) => return error.code(),
        };
        if self.problem.is_some() {
            return UNAVAILABLE;
        }
        if self.already_logged(link, item, queued.op_id) {
            return "no_change";
        }
        let Some(log) = self.log.as_ref() else {
            return UNAVAILABLE;
        };
        // Audited as who made it: the signing device or recovery key as
        // the list names it, or the portal for the relay's own.
        let (prepared, caller) = match item {
            ApplyItem::Signed(signed) => {
                let signer = Operation::parse(&signed.o)
                    .ok()
                    .and_then(|op| match op.signer {
                        OpSigner::Device(public) => {
                            log.state().lookup_active_device(&public, now).cloned()
                        }
                        OpSigner::Local | OpSigner::Relay => None,
                    });
                let caller = signer.map_or_else(Caller::portal, |record| {
                    Caller::portal_device(&record.user_id, &record.device_id)
                });
                (log.prepare_signed(signed, now), caller)
            }
            ApplyItem::Relay(o) => (log.prepare_relay(o, now), Caller::portal()),
        };
        let result = self.store_prepared(
            link,
            prepared,
            Some(AuditAs {
                caller: &caller,
                queued: true,
            }),
            now,
            at,
        );
        let origin = match item {
            ApplyItem::Signed(_) => "signed",
            ApplyItem::Relay(_) => "relay",
        };
        // Refusals are counted and logged once per batch by the caller.
        if result == "accept" {
            tracing::info!(origin, "A queued device list change was applied");
        }
        result
    }

    /// Whether the log already holds exactly `item` (the same `o`, and for
    /// a signed one the same signature). `op_id` is the one read from `o`
    /// when it was pulled, so `o` is not read again here.
    fn already_logged(&self, link: &Link<'_>, item: &ApplyItem, op_id: Option<[u8; 16]>) -> bool {
        let Some(log) = self.log.as_ref() else {
            return false;
        };
        let known = op_id.is_some_and(|op_id| log.state().knows_op_id(&op_id));
        if !known {
            return false;
        }
        let sig: &[u8] = match item {
            ApplyItem::Signed(signed) => &signed.sig,
            ApplyItem::Relay(_) => &[],
        };
        let Ok(db) = self.db() else {
            return false;
        };
        let Ok(conn) = db.lock() else {
            return false;
        };
        store::has_entry(&conn, link.node_id, log.list_id(), item.o(), sig).unwrap_or(false)
    }

    /// The list and how many entries it has, to notice a change.
    pub fn head_mark(&self) -> Option<(ListId, u64)> {
        self.log.as_ref().map(|log| (*log.list_id(), log.seq()))
    }

    /// Store a prepared change and take it in; audit what it changed as
    /// `audit` (`None`: the IPC router audits it, with the local caller).
    fn store_prepared(
        &mut self,
        link: &Link<'_>,
        prepared: std::result::Result<Prepared, LogError>,
        audit: Option<AuditAs<'_>>,
        now: u64,
        at: Instant,
    ) -> &'static str {
        let pending = match prepared {
            Ok(Prepared::NoChange) => return "no_change",
            Ok(Prepared::Append(pending)) => pending,
            Err(LogError::Op { error, .. }) => return error.code(),
            Err(error) => return error.code(),
        };
        let Ok(db) = self.db() else {
            return UNAVAILABLE;
        };
        let stored = db.lock().map_err(|_| ()).and_then(|mut conn| {
            store::append(
                &mut conn,
                link.node_id,
                pending.log().list_id(),
                pending.entry(),
            )
            .map_err(|error| {
                tracing::warn!(%error, "Could not store a device list change");
            })
        });
        if stored.is_err() {
            return STORE_FAILED;
        }
        let change = pending.change().clone();
        let origin = pending.entry().origin;
        let Some(log) = self.log.as_mut() else {
            return UNAVAILABLE;
        };
        if let Err(error) = log.commit(*pending) {
            // Stored, but the list in memory moved on: read it again.
            tracing::error!(%error, "The device list in memory is behind the database; reloading");
            self.load(link, now, at);
            return STORE_FAILED;
        }
        if let Err(error) = write_anchor(link.dir, &log.anchor()) {
            tracing::warn!(%error, "Could not write the device list's anchor");
        }
        if let Some(audit) = audit {
            for entry in change_entries(audit, &change, origin) {
                self.record(entry);
            }
        }
        "accept"
    }

    /// A local admin's change (or a pairing), made by the recorder.
    fn apply_local_target(
        &mut self,
        link: &Link<'_>,
        target: Target,
        caller: Option<&Caller>,
        now: u64,
        at: Instant,
    ) -> std::result::Result<&'static str, &'static str> {
        if let Some(problem) = self.problem {
            return Err(problem);
        }
        let Some(log) = self.log.as_ref() else {
            return Err(UNAVAILABLE);
        };
        let iat = log.state().clock(now);
        let operation = Operation {
            op_id: random_op_id()?,
            node: link.node_id.to_owned(),
            node_key: ops::node_key(&link.ik_pub()),
            tenant: link.tenant.to_owned(),
            list: *log.list_id(),
            iat,
            exp: iat.saturating_add(LOCAL_OP_LIFETIME_SECS),
            signer: OpSigner::Local,
            target,
        };
        let prepared = log.prepare_local(&operation.to_text(), now);
        let audit = caller.map(|caller| AuditAs {
            caller,
            queued: false,
        });
        match self.store_prepared(link, prepared, audit, now, at) {
            outcome @ ("accept" | "no_change") => Ok(outcome),
            code => Err(code),
        }
    }

    // A local admin's methods (`cloud.devices.*`).

    fn usable_log(&self) -> std::result::Result<&DeviceLog, CloudError> {
        if let Some(problem) = self.problem {
            return Err(CloudError::Invalid(format!(
                "the approved device list is {}; reset it first",
                problem.replace('_', " ")
            )));
        }
        self.log
            .as_ref()
            .ok_or_else(|| CloudError::Invalid("the approved device list is not available".into()))
    }

    /// `cloud.devices.list`: every device, the list and the pairing code's
    /// state.
    pub fn local_list(&mut self, link: &Link<'_>, now: u64, at: Instant) -> Value {
        self.ensure(link, now, at);
        let pairing = self.codes.active(at).map(|code| {
            json!({
                "role": code.role().as_str(),
                "kind": code.kind().as_str(),
                "failures": code.failures(),
            })
        });
        let (list, seq, devices) = match self.log.as_ref() {
            Some(log) => {
                let clock = log.state().clock(now);
                let devices: Vec<Value> = log
                    .state()
                    .devices()
                    .map(|record| {
                        let mut shown = ListedDevice::from_record(record).to_json();
                        if let Some(map) = shown.as_object_mut() {
                            map.insert("expired".into(), json!(record.is_expired(clock)));
                        }
                        shown
                    })
                    .collect();
                (
                    Some(super::device_trust::wire::b64(log.list_id())),
                    Some(log.seq()),
                    devices,
                )
            }
            None => (None, None, Vec::new()),
        };
        json!({
            "fingerprint": recorder_fingerprint(link.ik),
            "list": list,
            "seq": seq,
            "problem": self.problem,
            "devices": devices,
            "pairing": pairing,
        })
    }

    /// `cloud.devices.pair_code`: a new code (replacing any active one), with
    /// its QR code as SVG (`qr_svg`) and as Unicode text for a terminal
    /// (`qr_terminal`).
    pub fn pair_code(
        &mut self,
        link: &Link<'_>,
        role: Option<DeviceRole>,
        kind: DeviceKind,
        now: u64,
        at: Instant,
    ) -> Result<Value> {
        self.ensure(link, now, at);
        let has_owner = self.usable_log()?.state().has_active_owner(now);
        let code = self
            .codes
            .create(role, kind, has_owner, at)
            .map_err(|error| CloudError::Invalid(error.to_string()))?;
        let ik_pub = link.ik_pub();
        let url = code
            .secret()
            .qr_url(link.node_id, &ik_pub)
            .map_err(|error| CloudError::Invalid(error.to_string()))?;
        let qr_error =
            |error: super::device_trust::PairingError| CloudError::Invalid(error.to_string());
        let svg = qr_svg(url.as_str()).map_err(qr_error)?;
        let terminal = qr_unicode(url.as_str()).map_err(qr_error)?;
        Ok(json!({
            "code": code.secret().code().as_str(),
            "qr_url": url.as_str(),
            "qr_svg": svg,
            "qr_terminal": terminal,
            "role": code.role().as_str(),
            "kind": code.kind().as_str(),
            "expires_in_secs": PAIRING_CODE_LIFETIME.as_secs(),
            "fingerprint": recorder_fingerprint(link.ik),
        }))
    }

    /// `cloud.devices.pair_cancel`.
    pub fn pair_cancel(&mut self) -> Value {
        self.codes.cancel();
        json!({"cancelled": true})
    }

    /// The key of a device on the list by its id, or a key given as
    /// base64url (to revoke a key never on the list).
    fn find_key(&self, params: &Map<String, Value>) -> Result<[u8; 32]> {
        let log = self.usable_log()?;
        if let Some(device_id) = params.get("device_id").and_then(Value::as_str) {
            return log
                .state()
                .devices()
                .find(|record| record.device_id == device_id)
                .map(|record| record.public)
                .ok_or_else(|| CloudError::Invalid("no such device".into()));
        }
        let public = params
            .get("pub")
            .and_then(Value::as_str)
            .ok_or_else(|| CloudError::Invalid("name a device_id or a pub key".into()))?;
        super::device_trust::wire::unb64_array(public)
            .map_err(|_| CloudError::Invalid("pub must be a base64url Ed25519 key".into()))
    }

    fn local_change(
        &mut self,
        link: &Link<'_>,
        public: [u8; 32],
        target: Target,
        now: u64,
        at: Instant,
    ) -> Result<Value> {
        // The audit entry is written by the IPC router, with the local caller.
        let outcome = self
            .apply_local_target(link, target, None, now, at)
            .map_err(|code| CloudError::Invalid(format!("refused: {code}")))?;
        Ok(json!({
            "result": outcome,
            "device_id": super::device_trust::device_id(&public),
        }))
    }

    /// `cloud.devices.revoke` `{"device_id"}` or `{"pub"}`.
    pub fn revoke(
        &mut self,
        link: &Link<'_>,
        params: &Map<String, Value>,
        now: u64,
        at: Instant,
    ) -> Result<Value> {
        self.ensure(link, now, at);
        let public = self.find_key(params)?;
        self.local_change(link, public, Target::Revoke { public }, now, at)
    }

    /// `cloud.devices.set_role` `{"device_id","role"}`.
    pub fn set_role(
        &mut self,
        link: &Link<'_>,
        params: &Map<String, Value>,
        now: u64,
        at: Instant,
    ) -> Result<Value> {
        self.ensure(link, now, at);
        let role = params
            .get("role")
            .and_then(Value::as_str)
            .and_then(DeviceRole::parse)
            .ok_or_else(|| CloudError::Invalid("role must be viewer, admin or owner".into()))?;
        let public = self.find_key(params)?;
        let mut result =
            self.local_change(link, public, Target::SetRole { public, role }, now, at)?;
        if let Some(map) = result.as_object_mut() {
            map.insert("role".into(), json!(role.as_str()));
        }
        Ok(result)
    }

    /// `cloud.devices.add_assistant` `{"pub","label","policy","expires_at"
    /// | "expires_in_days","role"?,"user_id"?}`: a limited assistant added
    /// at the recorder (role `viewer` and user `local` unless named).
    pub fn add_assistant(
        &mut self,
        link: &Link<'_>,
        params: &Map<String, Value>,
        now: u64,
        at: Instant,
    ) -> Result<Value> {
        self.ensure(link, now, at);
        let invalid = |what: &str| CloudError::Invalid(what.to_owned());
        let public = params
            .get("pub")
            .and_then(Value::as_str)
            .and_then(|text| super::device_trust::wire::unb64_array(text).ok())
            .ok_or_else(|| invalid("pub must be a base64url Ed25519 key"))?;
        let label = params
            .get("label")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("name the assistant with a label"))?;
        let role = match params.get("role") {
            None | Some(Value::Null) => DeviceRole::Viewer,
            Some(role) => role
                .as_str()
                .and_then(DeviceRole::parse)
                .ok_or_else(|| invalid("role must be viewer, admin or owner"))?,
        };
        let user_id = match params.get("user_id") {
            None | Some(Value::Null) => "local",
            Some(user_id) => user_id
                .as_str()
                .filter(|user_id| !user_id.is_empty())
                .ok_or_else(|| invalid("user_id must be text"))?,
        };
        let policy = params
            .get("policy")
            .ok_or_else(|| invalid("give the assistant a policy"))?;
        mcp_policy::McpPolicy::from_value(policy)
            .map_err(|error| CloudError::Invalid(format!("policy: {error}")))?;
        let clock = self.usable_log()?.state().clock(now);
        let expires_at = match (params.get("expires_at"), params.get("expires_in_days")) {
            (Some(at), None) => at
                .as_u64()
                .ok_or_else(|| invalid("expires_at must be a Unix time"))?,
            (None, Some(days)) => days
                .as_u64()
                .filter(|days| (1..=30).contains(days))
                .map(|days| clock.saturating_add(days.saturating_mul(86_400)))
                .ok_or_else(|| invalid("expires_in_days must be 1 to 30"))?,
            _ => return Err(invalid("give expires_at or expires_in_days")),
        };
        let target = Target::Add(AddTarget {
            public,
            kind: DeviceKind::Mcp,
            user_id: user_id.to_owned(),
            role: Some(role),
            label: label.to_owned(),
            policy: policy.clone(),
            expires_at: Some(expires_at),
        });
        let mut result = self.local_change(link, public, target, now, at)?;
        if let Some(map) = result.as_object_mut() {
            map.insert("expires_at".into(), json!(expires_at));
        }
        Ok(result)
    }

    /// `cloud.devices.set_policy` `{"device_id","policy"}`: an assistant's
    /// new policy, wider or narrower.
    pub fn set_policy(
        &mut self,
        link: &Link<'_>,
        params: &Map<String, Value>,
        now: u64,
        at: Instant,
    ) -> Result<Value> {
        self.ensure(link, now, at);
        let policy = params
            .get("policy")
            .ok_or_else(|| CloudError::Invalid("give the assistant a policy".into()))?;
        mcp_policy::McpPolicy::from_value(policy)
            .map_err(|error| CloudError::Invalid(format!("policy: {error}")))?;
        let public = self.find_key(params)?;
        let target = Target::SetPolicy {
            public,
            policy: policy.clone(),
        };
        self.local_change(link, public, target, now, at)
    }

    /// Admit a request of the assistant `device_id` from a local assistant
    /// server (`mcp.call` over the protected local connection): the same
    /// checks as through the cloud, refusals audited, the actor to run it
    /// as returned.
    pub fn admit_local_assistant(
        &mut self,
        link: &Link<'_>,
        device_id: &str,
        method: &str,
        params: &Map<String, Value>,
        now: u64,
        at: Instant,
    ) -> std::result::Result<PortalActor, Refusal> {
        self.ensure(link, now, at);
        if self.problem.is_some() {
            return Err(Refusal::new(
                mcp_policy::REFUSED,
                "The approved device list is not available",
            ));
        }
        let Some(log) = self.log.as_ref() else {
            return Err(Refusal::new(
                mcp_policy::REFUSED,
                "The approved device list is not available",
            ));
        };
        let state = log.state();
        let Some(record) = state
            .devices()
            .find(|record| record.device_id == device_id && record.kind == DeviceKind::Mcp)
            .cloned()
        else {
            return Err(Refusal::new(
                mcp_policy::NOT_ALLOWED,
                "No assistant with this id is approved on this recorder",
            ));
        };
        let mut actor = PortalActor::from_record(&record, link.tenant);
        let admitted = if allowed_for_actor(&actor, method) || record.is_expired(state.clock(now)) {
            self.mcp
                .admit(state, &record, method, params, McpSource::Local, now, at)
        } else {
            Err(Refusal::new(
                mcp_policy::NOT_ALLOWED,
                "An assistant may not make this request",
            ))
        };
        match admitted {
            Ok(grant) => {
                actor.mcp = Some(Box::new(grant));
                Ok(actor)
            }
            Err(refusal) => {
                self.record(mcp_policy::audit_entry(
                    &record.device_id,
                    &record.label,
                    McpSource::Local,
                    method,
                    Some(&refusal),
                ));
                Err(refusal)
            }
        }
    }

    /// The current sealing key's public half and generation (tests).
    #[cfg(test)]
    pub fn sealing_public(&self) -> Option<([u8; 32], u32)> {
        self.keys
            .as_ref()
            .map(|keys| (keys.current().public(), keys.current().gen()))
    }

    /// The list in memory (tests).
    #[cfg(test)]
    pub fn log(&self) -> Option<&DeviceLog> {
        self.log.as_ref()
    }

    /// The pairing codes (tests).
    #[cfg(test)]
    pub fn codes_mut(&mut self) -> &mut PairingCodeState {
        &mut self.codes
    }

    /// Whether the sealing key is kept in memory only (tests).
    #[cfg(test)]
    pub fn key_in_memory_only(&self) -> bool {
        self.ephemeral_key
    }

    /// How many requests the replay cache holds (tests).
    #[cfg(test)]
    pub fn replay_len(&self) -> usize {
        self.replay.len()
    }

    /// Why remote devices are refused, if they are.
    pub fn problem(&self) -> Option<&'static str> {
        self.problem
    }

    /// A signed operation from a device (tests).
    #[cfg(test)]
    pub fn apply_signed_for_test(
        &mut self,
        link: &Link<'_>,
        signed: &super::device_trust::SignedOp,
        now: u64,
        at: Instant,
    ) -> &'static str {
        self.apply_item(
            link,
            &ApplyItem::Signed(signed.clone()),
            &Caller::system(),
            now,
            at,
        )
    }
}
