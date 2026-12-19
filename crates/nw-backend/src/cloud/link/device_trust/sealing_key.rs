//! The recorder's sealing key: an X25519 key separate from the identity
//! key, which only signs. Browsers seal requests to it after checking its
//! statement, signed by the identity key:
//!
//! `SK = "nw-sealing-key-v1\0" || LP(node_id) || seal_pub[32] || u32be(gen)
//!       || u64be(not_before) || u64be(not_after)`, `sig = Ed25519(IK, SK)`.
//!
//! `gen` starts at 1, never decreases and is never used for two keys: the
//! recorder stores the highest generation it has used before a statement
//! for a new one leaves it. The key is rotated when 30 days old (also at
//! start-up, which covers a statement that expired while the recorder was
//! off); the previous secret still opens requests for 10 minutes. The key
//! file holds `u32be(gen) || u64be(created_at) || secret[32]` (44 bytes),
//! so its statement is the same after a restart. When the file cannot be
//! read (a Windows recorder started before the user signed in), the
//! recorder uses a new key one generation above the highest it stored,
//! kept in memory only.

use std::fmt;
use std::time::{Duration, Instant};

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::wire::{self, WireError, SEALING_KEY_LABEL};

pub const STATEMENT_VERSION: u64 = 1;
pub const DAY_SECS: u64 = 86_400;
/// Longest a statement may be valid for.
pub const MAX_STATEMENT_LIFETIME_SECS: u64 = 90 * DAY_SECS;
/// How long the recorder's own statements are valid for.
pub const STATEMENT_LIFETIME_SECS: u64 = MAX_STATEMENT_LIFETIME_SECS;
/// Age at which the sealing key is replaced.
pub const ROTATE_AFTER_SECS: u64 = 30 * DAY_SECS;
/// How long the previous key still opens requests after a rotation.
pub const PREVIOUS_KEY_GRACE: Duration = Duration::from_secs(10 * 60);
/// Length of the key file: `u32be(gen) || u64be(created_at) || secret[32]`.
pub const SEALING_KEY_FILE_LEN: usize = 44;

const STATEMENT_KEYS: [&str; 7] = [
    "v",
    "node",
    "seal_pub",
    "gen",
    "not_before",
    "not_after",
    "sig",
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SealingKeyError {
    #[error("the sealing-key statement is malformed")]
    Malformed,
    #[error("the sealing-key statement has an unknown version")]
    Version,
    #[error("the sealing-key statement names another recorder")]
    WrongNode,
    #[error("the sealing-key statement's lifetime is invalid")]
    Lifetime,
    #[error("the sealing-key statement has expired")]
    Expired,
    #[error("the sealing-key statement is older than one already seen")]
    GenTooLow,
    #[error("the sealing-key statement's signature is invalid")]
    BadSignature,
    #[error("the sealing key file is damaged")]
    BadFile,
    #[error("the sealing key would go back to an older generation")]
    GenWentBack,
    #[error("no sealing key generation is left")]
    GenExhausted,
    #[error("the system's random numbers are not available")]
    NoRandomness,
    #[error("a statement field is too long")]
    TooLong,
}

impl SealingKeyError {
    /// A stable code for fixtures and logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Version => "version",
            Self::WrongNode => "wrong_node",
            Self::Lifetime => "lifetime",
            Self::Expired => "expired",
            Self::GenTooLow => "gen_too_low",
            Self::BadSignature => "bad_signature",
            Self::BadFile => "bad_file",
            Self::GenWentBack => "gen_went_back",
            Self::GenExhausted => "gen_exhausted",
            Self::NoRandomness => "no_randomness",
            Self::TooLong => "too_long",
        }
    }
}

impl From<WireError> for SealingKeyError {
    fn from(error: WireError) -> Self {
        match error {
            WireError::TooLong => Self::TooLong,
            WireError::BadKey | WireError::BadSignature => Self::BadSignature,
            _ => Self::Malformed,
        }
    }
}

/// The bytes the identity key signs for a sealing key.
pub fn statement_bytes(
    node_id: &str,
    seal_pub: &[u8; 32],
    gen: u32,
    not_before: u64,
    not_after: u64,
) -> Result<Vec<u8>, WireError> {
    let mut out = SEALING_KEY_LABEL.to_vec();
    wire::put_lp(&mut out, node_id.as_bytes())?;
    out.extend_from_slice(seal_pub);
    out.extend_from_slice(&gen.to_be_bytes());
    out.extend_from_slice(&not_before.to_be_bytes());
    out.extend_from_slice(&not_after.to_be_bytes());
    Ok(out)
}

/// A sealing key vouched for by the recorder's identity key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealingKeyStatement {
    pub node: String,
    pub seal_pub: [u8; 32],
    pub gen: u32,
    pub not_before: u64,
    pub not_after: u64,
    pub sig: [u8; 64],
}

impl SealingKeyStatement {
    pub fn sign(
        ik: &SigningKey,
        node_id: &str,
        seal_pub: &[u8; 32],
        gen: u32,
        not_before: u64,
        not_after: u64,
    ) -> Result<Self, SealingKeyError> {
        if gen == 0 {
            return Err(SealingKeyError::Malformed);
        }
        let bytes = statement_bytes(node_id, seal_pub, gen, not_before, not_after)?;
        Ok(Self {
            node: node_id.to_owned(),
            seal_pub: *seal_pub,
            gen,
            not_before,
            not_after,
            sig: ik.sign(&bytes).to_bytes(),
        })
    }

    /// The bytes [`Self::sig`] covers.
    pub fn signed_bytes(&self) -> Result<Vec<u8>, WireError> {
        statement_bytes(
            &self.node,
            &self.seal_pub,
            self.gen,
            self.not_before,
            self.not_after,
        )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "v": STATEMENT_VERSION,
            "node": self.node,
            "seal_pub": wire::b64(&self.seal_pub),
            "gen": self.gen,
            "not_before": self.not_before,
            "not_after": self.not_after,
            "sig": wire::b64(&self.sig),
        })
    }

    /// Strict: exactly the statement's keys, `v` 1.
    pub fn from_json(value: &Value) -> Result<Self, SealingKeyError> {
        let map = value.as_object().ok_or(SealingKeyError::Malformed)?;
        wire::exact_keys(map, &STATEMENT_KEYS)?;
        if wire::get_u64(map, "v")? != STATEMENT_VERSION {
            return Err(SealingKeyError::Version);
        }
        let gen =
            u32::try_from(wire::get_u64(map, "gen")?).map_err(|_| SealingKeyError::Malformed)?;
        if gen == 0 {
            return Err(SealingKeyError::Malformed);
        }
        Ok(Self {
            node: wire::get_str(map, "node")?.to_owned(),
            seal_pub: wire::get_b64(map, "seal_pub")?,
            gen,
            not_before: wire::get_u64(map, "not_before")?,
            not_after: wire::get_u64(map, "not_after")?,
            sig: wire::get_b64(map, "sig")?,
        })
    }

    /// Check the statement as a browser does: for `node_id`, within its
    /// lifetime at `now`, not older than `min_gen`, signed by `ik_pub`.
    pub fn verify(
        &self,
        ik_pub: &[u8; 32],
        node_id: &str,
        now: u64,
        min_gen: u32,
    ) -> Result<(), SealingKeyError> {
        if self.node != node_id {
            return Err(SealingKeyError::WrongNode);
        }
        if self.not_after <= self.not_before
            || self.not_after - self.not_before > MAX_STATEMENT_LIFETIME_SECS
        {
            return Err(SealingKeyError::Lifetime);
        }
        if now >= self.not_after {
            return Err(SealingKeyError::Expired);
        }
        if self.gen < min_gen {
            return Err(SealingKeyError::GenTooLow);
        }
        wire::verify_ed25519(ik_pub, &self.signed_bytes()?, &self.sig)
            .map_err(|_| SealingKeyError::BadSignature)
    }
}

/// One generation of the sealing key.
pub struct SealingKey {
    gen: u32,
    secret: Zeroizing<[u8; 32]>,
    public: [u8; 32],
    created_at: u64,
}

impl fmt::Debug for SealingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealingKey")
            .field("gen", &self.gen)
            .field("public", &wire::b64(&self.public))
            .field("created_at", &self.created_at)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl SealingKey {
    fn from_zeroizing(
        gen: u32,
        secret: Zeroizing<[u8; 32]>,
        created_at: u64,
    ) -> Result<Self, SealingKeyError> {
        if gen == 0 {
            return Err(SealingKeyError::BadFile);
        }
        let public = wire::x25519_public(&secret);
        Ok(Self {
            gen,
            secret,
            public,
            created_at,
        })
    }

    /// A key from a known secret (tests, vectors, and the key file).
    pub fn from_secret(
        gen: u32,
        secret: [u8; 32],
        created_at: u64,
    ) -> Result<Self, SealingKeyError> {
        Self::from_zeroizing(gen, Zeroizing::new(secret), created_at)
    }

    /// A new random key.
    pub fn generate(gen: u32, created_at: u64) -> Result<Self, SealingKeyError> {
        let mut secret = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(secret.as_mut_slice()).map_err(|_| SealingKeyError::NoRandomness)?;
        Self::from_zeroizing(gen, secret, created_at)
    }

    pub fn gen(&self) -> u32 {
        self.gen
    }

    pub fn public(&self) -> [u8; 32] {
        self.public
    }

    /// When the key was made (Unix seconds); the statement's `not_before`.
    pub fn created_at(&self) -> u64 {
        self.created_at
    }

    pub(crate) fn secret(&self) -> &[u8; 32] {
        &self.secret
    }

    /// The key file's plain contents:
    /// `u32be(gen) || u64be(created_at) || secret[32]`.
    pub fn to_file_bytes(&self) -> Zeroizing<Vec<u8>> {
        let mut out = Zeroizing::new(Vec::with_capacity(SEALING_KEY_FILE_LEN));
        out.extend_from_slice(&self.gen.to_be_bytes());
        out.extend_from_slice(&self.created_at.to_be_bytes());
        out.extend_from_slice(self.secret.as_slice());
        out
    }

    /// Read the key file's plain contents.
    pub fn from_file_bytes(bytes: &[u8]) -> Result<Self, SealingKeyError> {
        if bytes.len() != SEALING_KEY_FILE_LEN {
            return Err(SealingKeyError::BadFile);
        }
        let gen: [u8; 4] = bytes
            .get(..4)
            .and_then(|gen| gen.try_into().ok())
            .ok_or(SealingKeyError::BadFile)?;
        let created_at: [u8; 8] = bytes
            .get(4..12)
            .and_then(|created| created.try_into().ok())
            .ok_or(SealingKeyError::BadFile)?;
        let stored = bytes.get(12..).ok_or(SealingKeyError::BadFile)?;
        let mut secret = Zeroizing::new([0u8; 32]);
        secret.copy_from_slice(stored);
        Self::from_zeroizing(
            u32::from_be_bytes(gen),
            secret,
            u64::from_be_bytes(created_at),
        )
    }

    /// When this key's statement stops being valid (Unix seconds).
    pub fn statement_not_after(&self) -> u64 {
        self.created_at.saturating_add(STATEMENT_LIFETIME_SECS)
    }

    /// This key's statement, valid from its creation for
    /// [`STATEMENT_LIFETIME_SECS`].
    pub fn statement(
        &self,
        ik: &SigningKey,
        node_id: &str,
    ) -> Result<SealingKeyStatement, SealingKeyError> {
        SealingKeyStatement::sign(
            ik,
            node_id,
            &self.public,
            self.gen,
            self.created_at,
            self.statement_not_after(),
        )
    }
}

/// The key a recorder starts with.
#[derive(Debug)]
pub struct StartupKey {
    pub key: SealingKey,
    /// A new key: store its generation as the highest used, then write its
    /// file, before its statement is shown to anyone.
    pub is_new: bool,
}

/// Choose the key to start with from the key file's key (`None` when there
/// is no file) and the highest generation stored. The file's key is kept
/// unless its generation is below the stored one (the file was put back
/// from an older copy), it is due for rotation, or its statement has
/// expired; otherwise a new key one generation above both is made.
pub fn startup_key(
    file: Option<SealingKey>,
    highest_persisted_gen: u32,
    now_unix: u64,
) -> Result<StartupKey, SealingKeyError> {
    let highest = match file {
        Some(key) => {
            let usable = key.gen >= highest_persisted_gen
                && now_unix.saturating_sub(key.created_at) < ROTATE_AFTER_SECS
                && now_unix < key.statement_not_after();
            if usable {
                return Ok(StartupKey { key, is_new: false });
            }
            key.gen.max(highest_persisted_gen)
        }
        None => highest_persisted_gen,
    };
    let gen = highest
        .checked_add(1)
        .ok_or(SealingKeyError::GenExhausted)?;
    Ok(StartupKey {
        key: SealingKey::generate(gen, now_unix)?,
        is_new: true,
    })
}

/// The current sealing key, and the previous one during its grace window.
#[derive(Debug)]
pub struct SealingKeys {
    current: SealingKey,
    previous: Option<(SealingKey, Instant)>,
}

impl SealingKeys {
    /// Keys starting from `current`, refused if its generation is below the
    /// highest one this link has used (`gen` never decreases).
    pub fn new(current: SealingKey, highest_persisted_gen: u32) -> Result<Self, SealingKeyError> {
        if current.gen < highest_persisted_gen {
            return Err(SealingKeyError::GenWentBack);
        }
        Ok(Self {
            current,
            previous: None,
        })
    }

    /// A fresh in-memory key one generation above the highest used, for a
    /// start where the key file cannot be read yet (written once it can).
    pub fn ephemeral(highest_persisted_gen: u32, now_unix: u64) -> Result<Self, SealingKeyError> {
        let gen = highest_persisted_gen
            .checked_add(1)
            .ok_or(SealingKeyError::GenExhausted)?;
        Self::new(SealingKey::generate(gen, now_unix)?, highest_persisted_gen)
    }

    pub fn current(&self) -> &SealingKey {
        &self.current
    }

    /// The highest generation in use (to persist beside the link state).
    pub fn highest_gen(&self) -> u32 {
        self.current.gen
    }

    /// Whether the current key is old enough to be replaced.
    pub fn needs_rotation(&self, now_unix: u64) -> bool {
        now_unix.saturating_sub(self.current.created_at) >= ROTATE_AFTER_SECS
    }

    /// Replace the current key with a new random one, one generation up;
    /// the old one stays usable for [`PREVIOUS_KEY_GRACE`] from `at`.
    pub fn rotate(&mut self, now_unix: u64, at: Instant) -> Result<&SealingKey, SealingKeyError> {
        let gen = self
            .current
            .gen
            .checked_add(1)
            .ok_or(SealingKeyError::GenExhausted)?;
        self.rotate_to(SealingKey::generate(gen, now_unix)?, at)
    }

    /// [`Self::rotate`] to a given key (it must be of a higher generation).
    pub fn rotate_to(
        &mut self,
        key: SealingKey,
        at: Instant,
    ) -> Result<&SealingKey, SealingKeyError> {
        if key.gen <= self.current.gen {
            return Err(SealingKeyError::GenWentBack);
        }
        let old = std::mem::replace(&mut self.current, key);
        self.previous = Some((old, at));
        Ok(&self.current)
    }

    /// The key of generation `gen`: the current one, or the previous one
    /// within its grace window.
    pub fn key_for_gen(&self, gen: u32, at: Instant) -> Option<&SealingKey> {
        if gen == self.current.gen {
            return Some(&self.current);
        }
        let (key, rotated) = self.previous.as_ref()?;
        let in_grace = at.saturating_duration_since(*rotated) < PREVIOUS_KEY_GRACE;
        (key.gen == gen && in_grace).then_some(key)
    }

    /// Drop the previous key once its grace window is over.
    pub fn forget_expired(&mut self, at: Instant) {
        if let Some((_, rotated)) = &self.previous {
            if at.saturating_duration_since(*rotated) >= PREVIOUS_KEY_GRACE {
                self.previous = None;
            }
        }
    }
}
