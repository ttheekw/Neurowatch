//! Sealed objects (NWSEAL2): content encrypted to the customer's X25519 key,
//! in the format the portal's browser opener reads.
//!
//! An object is a 128-byte header followed by AES-256-GCM chunks:
//!
//! ```text
//! "NWSEAL2\0" | chunk_bytes (u32 LE) | 4 zero bytes | seal public key (32)
//!   | ephemeral public key (32) | wrapped file key (48)
//! chunk i = AES-256-GCM(file key, nonce = 0^4 || u64 BE(i),
//!                       aad = object key || u64 BE(i) || u8(last), plain i)
//! ```
//!
//! The file key is random per object. It is wrapped with AES-256-GCM (nonce
//! 0, AAD = the object key) under a key derived by HKDF-SHA256 (salt =
//! ephemeral public || seal public, info [`WRAP_INFO`]) from the X25519
//! secret between a random ephemeral key and the customer's key. Every chunk
//! is `chunk_bytes` long except the last, which is shorter (possibly empty)
//! and is the only one sealed with the last flag. So:
//!
//! - reordered chunks fail (the index is in the nonce and the AAD);
//! - chunks or headers moved between objects fail (the object key is in
//!   every AAD, and each object has its own file key);
//! - changed bytes fail (the GCM tag);
//! - an object without its last chunk opens only as [`OpenError::CutShort`].
//!
//! [`ObjectSealer`] seals as data arrives: it never seals an index twice and
//! keeps its keys only in memory, wiped when it is dropped. Randomness is
//! passed in, so this module does no I/O and its output can be checked
//! against fixed vectors (`fixtures/sealed-object-v2.json`).
//!
//! The key to seal to is a [`CustomerSealKey`], which records where it came
//! from ([`KeyProvenance`]); [`SealKeyPolicy`] decides which sources are
//! accepted, and [`KeySource`] is how a recorder asks for a camera's key.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use curve25519_dalek::montgomery::MontgomeryPoint;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::ticket::{hex, unhex, CameraGrant, Ticket};

/// The first 8 bytes of a sealed object: format name and version.
pub const MAGIC: &[u8; 8] = b"NWSEAL2\0";
/// Length of the header before the first chunk.
pub const HEADER_BYTES: usize = 128;
/// The GCM tag each sealed chunk carries after its plaintext.
pub const TAG_BYTES: usize = 16;
/// HKDF info of the key that wraps the file key.
pub const WRAP_INFO: &[u8] = b"nw-backup/2 wrap";
/// Plaintext bytes per chunk unless the caller chooses otherwise.
pub const DEFAULT_CHUNK_BYTES: u32 = 16 * 1024;
/// Largest chunk size a sealer accepts.
pub const MAX_CHUNK_BYTES: u32 = 16 * 1024 * 1024;

const KEY_BYTES: usize = 32;
const WRAPPED_BYTES: usize = KEY_BYTES + TAG_BYTES;
const NONCE_BYTES: usize = 12;
/// A clamped scalar used only to test whether a point has a small order: any
/// clamped scalar maps exactly the low-order points to zero.
const LOW_ORDER_PROBE: [u8; 32] = [0x55; 32];

/// Fills a buffer with random bytes; an error stops the sealing.
pub type Random<'a> = &'a mut dyn FnMut(&mut [u8]) -> Result<(), SealError>;

/// Why an object could not be sealed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SealError {
    #[error("the chunk size must be between 1 and {MAX_CHUNK_BYTES} bytes")]
    ChunkSize,
    #[error("an object needs a name to be sealed under")]
    EmptyObjectKey,
    #[error("no random numbers were available")]
    NoRandomness,
    #[error("the key gives no shared secret (a low-order point)")]
    LowOrder,
    #[error("encryption failed")]
    Crypto,
    #[error("the object can take no more chunks")]
    Full,
    #[error("an earlier error stopped this object")]
    Stopped,
}

/// Why a sealed object did not open.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum OpenError {
    /// Too short for a header, or not this format and version.
    #[error("not a sealed object")]
    NotSealed,
    /// The header's chunk size or spare bytes are not valid.
    #[error("the sealed object's header is not valid")]
    BadHeader,
    /// The secret is not the one the object was sealed to, or the object is
    /// read under another name than it was sealed under.
    #[error("this key does not open this object")]
    WrongKey,
    /// A chunk did not authenticate: changed, reordered, from another object,
    /// or itself cut off.
    #[error("chunk {chunk} of the sealed object is damaged")]
    Damaged { chunk: u64 },
    /// Every chunk opened but the last one never came. `opened` is what the
    /// chunks hold: genuine, but not the whole object.
    #[error("the sealed object was cut short after {chunks} chunks")]
    CutShort { opened: Vec<u8>, chunks: u64 },
}

impl OpenError {
    /// A short stable name, as the shared fixtures write it.
    pub fn code(&self) -> &'static str {
        match self {
            OpenError::NotSealed => "not_sealed",
            OpenError::BadHeader => "bad_header",
            OpenError::WrongKey => "wrong_key",
            OpenError::Damaged { .. } => "damaged",
            OpenError::CutShort { .. } => "cut_short",
        }
    }
}

// ---------------------------------------------------------------------------
// The customer's key
// ---------------------------------------------------------------------------

/// Where a customer key came from.
///
/// The ticket only says which key to use. Whether the recorder accepts it is
/// [`SealKeyPolicy`]'s: an owner approves the key on the recorder itself.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyProvenance {
    /// The `seal_key` of a camera grant in a backup ticket the portal signed.
    PortalTicket { ticket_id: String },
}

/// Which key sources are accepted.
///
/// Made only by its named constructors. There is deliberately no `Default`:
/// whoever builds a policy names what it accepts, so a later change to the
/// accepted sources cannot slip in unnoticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SealKeyPolicy {
    accept: Accept,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Accept {
    /// Whatever key a verified ticket names.
    Ticket,
    /// A ticket's key only when it is this one (`None`: no key yet).
    Approved(Option<[u8; 32]>),
    Nothing,
}

impl SealKeyPolicy {
    /// Accepts any key carried by a camera grant in a verified portal ticket:
    /// for tests and development tools. A recorder uses
    /// [`SealKeyPolicy::approved`].
    pub const fn portal_ticket() -> Self {
        Self {
            accept: Accept::Ticket,
        }
    }

    /// Accepts a ticket's key only when it is `key`, the one an owner of the
    /// recorder approved; `None`: none was, so nothing is sealed.
    pub const fn approved(key: Option<[u8; 32]>) -> Self {
        Self {
            accept: Accept::Approved(key),
        }
    }

    /// Accepts no key from any source: nothing can be sealed under it.
    pub const fn refuse_all() -> Self {
        Self {
            accept: Accept::Nothing,
        }
    }

    /// Whether a key can come from a portal ticket at all.
    pub const fn accepts_portal_ticket(&self) -> bool {
        !matches!(self.accept, Accept::Nothing)
    }
}

/// Why there is no key to seal to.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SealKeyError {
    #[error("no backup key was given")]
    Missing,
    #[error("the backup key is not a valid X25519 public key")]
    Malformed,
    #[error("the backup key is a low-order point")]
    LowOrder,
    #[error("the backup key was not accepted: {0}")]
    NotAccepted(&'static str),
    #[error("no owner of this recorder approved the backup key")]
    NotApproved,
}

/// The customer's X25519 public key, checked, with where it came from. The
/// only key [`ObjectSealer`] seals to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomerSealKey {
    public: [u8; 32],
    provenance: KeyProvenance,
}

impl CustomerSealKey {
    /// The key a ticket's camera grant names. `ticket` must already be
    /// verified, and `grant` must be one of its cameras.
    pub fn from_ticket(
        ticket: &Ticket,
        grant: &CameraGrant,
        policy: &SealKeyPolicy,
    ) -> Result<Self, SealKeyError> {
        if !policy.accepts_portal_ticket() {
            return Err(SealKeyError::NotAccepted(
                "keys from portal tickets are not accepted",
            ));
        }
        if ticket.camera(&grant.camera_id) != Some(grant) {
            return Err(SealKeyError::NotAccepted(
                "the camera grant is not from this ticket",
            ));
        }
        let text = grant.seal_key.as_deref().map(str::trim).unwrap_or("");
        if text.is_empty() {
            return Err(SealKeyError::Missing);
        }
        let public = checked_public_key(text)?;
        if matches!(policy.accept, Accept::Approved(approved) if approved != Some(public)) {
            return Err(SealKeyError::NotApproved);
        }
        Ok(Self {
            public,
            provenance: KeyProvenance::PortalTicket {
                ticket_id: ticket.id.clone(),
            },
        })
    }

    /// The X25519 public key, as the sealed header carries it.
    pub fn public(&self) -> &[u8; 32] {
        &self.public
    }

    /// Where the key came from.
    pub fn provenance(&self) -> &KeyProvenance {
        &self.provenance
    }

    /// A short name for the key, as the portal shows it: the first 16 hex
    /// characters of the public key.
    pub fn fingerprint(&self) -> String {
        hex(self.public.get(..8).unwrap_or(&[]))
    }
}

/// Where a recorder gets each camera's key.
pub trait KeySource {
    fn key_for(&self, camera_id: &str) -> Result<CustomerSealKey, SealKeyError>;
}

/// Keys from a verified ticket's camera grants.
#[derive(Debug, Clone, Copy)]
pub struct TicketKeys<'a> {
    pub ticket: &'a Ticket,
    pub policy: SealKeyPolicy,
}

impl KeySource for TicketKeys<'_> {
    fn key_for(&self, camera_id: &str) -> Result<CustomerSealKey, SealKeyError> {
        let grant = self.ticket.camera(camera_id).ok_or(SealKeyError::Missing)?;
        CustomerSealKey::from_ticket(self.ticket, grant, &self.policy)
    }
}

/// A backup key as tickets write it (hex), checked.
pub fn checked_public_key(text: &str) -> Result<[u8; 32], SealKeyError> {
    if !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SealKeyError::Malformed);
    }
    let public: [u8; 32] = unhex(text).ok_or(SealKeyError::Malformed)?;
    if !is_canonical(&public) {
        return Err(SealKeyError::Malformed);
    }
    if is_low_order(public) {
        return Err(SealKeyError::LowOrder);
    }
    Ok(public)
}

/// Whether `u` (little endian) is below 2^255 - 19.
fn is_canonical(u: &[u8; 32]) -> bool {
    let top = u.last().copied().unwrap_or(0);
    if top & 0x80 != 0 {
        return false;
    }
    let low = u.first().copied().unwrap_or(0);
    let middle_all_ff = u.iter().skip(1).take(30).all(|b| *b == 0xff);
    !(top == 0x7f && middle_all_ff && low >= 0xed)
}

fn is_low_order(point: [u8; 32]) -> bool {
    MontgomeryPoint(point)
        .mul_clamped(LOW_ORDER_PROBE)
        .to_bytes()
        == [0u8; 32]
}

// ---------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------

/// HKDF-SHA256 (RFC 5869) into `out` (at most 255 blocks).
fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], out: &mut [u8]) -> Option<()> {
    if out.len() > 255 * 32 {
        return None;
    }
    let mut extract = <Hmac<Sha256> as Mac>::new_from_slice(salt).ok()?;
    extract.update(ikm);
    let prk = Zeroizing::new(<[u8; 32]>::from(extract.finalize().into_bytes()));
    let mut previous = Zeroizing::new([0u8; 32]);
    for (counter, block) in (1u8..=255).zip(out.chunks_mut(32)) {
        let mut expand = <Hmac<Sha256> as Mac>::new_from_slice(prk.as_slice()).ok()?;
        if counter > 1 {
            expand.update(previous.as_slice());
        }
        expand.update(info);
        expand.update(&[counter]);
        *previous = expand.finalize().into_bytes().into();
        block.copy_from_slice(previous.get(..block.len())?);
    }
    Some(())
}

/// X25519, refusing the all-zero secret a low-order point gives.
fn x25519(scalar: &[u8; 32], point: &[u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
    let shared = Zeroizing::new(MontgomeryPoint(*point).mul_clamped(*scalar).to_bytes());
    if shared.iter().all(|b| *b == 0) {
        return None;
    }
    Some(shared)
}

fn wrap_key(
    shared: &[u8; 32],
    ephemeral_public: &[u8; 32],
    seal_public: &[u8; 32],
) -> Option<Zeroizing<[u8; 32]>> {
    let salt = [ephemeral_public.as_slice(), seal_public.as_slice()].concat();
    let mut kek = Zeroizing::new([0u8; 32]);
    hkdf_sha256(&salt, shared, WRAP_INFO, kek.as_mut_slice())?;
    Some(kek)
}

fn chunk_nonce(index: u64) -> [u8; NONCE_BYTES] {
    let mut nonce = [0u8; NONCE_BYTES];
    for (slot, byte) in nonce.iter_mut().skip(4).zip(index.to_be_bytes()) {
        *slot = byte;
    }
    nonce
}

fn chunk_aad(object_key: &[u8], index: u64, last: bool) -> Vec<u8> {
    let mut aad = Vec::with_capacity(object_key.len() + 9);
    aad.extend_from_slice(object_key);
    aad.extend_from_slice(&index.to_be_bytes());
    aad.push(u8::from(last));
    aad
}

fn encrypt(key: &[u8; 32], nonce: &[u8; NONCE_BYTES], aad: &[u8], msg: &[u8]) -> Option<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    cipher
        .encrypt(Nonce::from_slice(nonce), Payload { msg, aad })
        .ok()
}

fn decrypt(key: &[u8; 32], nonce: &[u8; NONCE_BYTES], aad: &[u8], msg: &[u8]) -> Option<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg, aad })
        .ok()
}

// ---------------------------------------------------------------------------
// Sealing
// ---------------------------------------------------------------------------

/// One sealed chunk: it goes at byte `HEADER_BYTES + index * (chunk_bytes +
/// TAG_BYTES)` of the object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedChunk {
    pub index: u64,
    pub last: bool,
    pub bytes: Vec<u8>,
}

/// Seals one object as its plaintext arrives.
///
/// [`push`](Self::push) seals each chunk as soon as it is full;
/// [`finish`](Self::finish) seals what is left (possibly nothing) as the last
/// chunk. A sealer that is dropped without `finish` leaves an object that
/// opens as [`OpenError::CutShort`]. After any error it seals nothing more.
pub struct ObjectSealer {
    object_key: String,
    chunk_bytes: usize,
    file_key: Zeroizing<[u8; 32]>,
    header: [u8; HEADER_BYTES],
    next_index: u64,
    pending: Vec<u8>,
    stopped: bool,
}

impl std::fmt::Debug for ObjectSealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectSealer")
            .field("object_key", &self.object_key)
            .field("chunk_bytes", &self.chunk_bytes)
            .field("next_index", &self.next_index)
            .field("pending", &self.pending.len())
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl ObjectSealer {
    /// A new object named `object_key`, sealed to `key`. `random` is asked
    /// first for the 32-byte ephemeral secret, then for the 32-byte file key.
    pub fn new(
        key: &CustomerSealKey,
        object_key: &str,
        chunk_bytes: u32,
        random: Random<'_>,
    ) -> Result<Self, SealError> {
        if !(1..=MAX_CHUNK_BYTES).contains(&chunk_bytes) {
            return Err(SealError::ChunkSize);
        }
        if object_key.is_empty() {
            return Err(SealError::EmptyObjectKey);
        }
        let mut ephemeral = Zeroizing::new([0u8; 32]);
        random(ephemeral.as_mut_slice())?;
        let mut file_key = Zeroizing::new([0u8; 32]);
        random(file_key.as_mut_slice())?;
        // A source that repeats itself or gives nothing is not random.
        if *ephemeral == *file_key || file_key.iter().all(|b| *b == 0) {
            return Err(SealError::NoRandomness);
        }

        let seal_public = key.public();
        let ephemeral_public = MontgomeryPoint::mul_base_clamped(*ephemeral).to_bytes();
        let shared = x25519(&ephemeral, seal_public).ok_or(SealError::LowOrder)?;
        let kek = wrap_key(&shared, &ephemeral_public, seal_public).ok_or(SealError::Crypto)?;
        let wrapped = encrypt(
            &kek,
            &[0u8; NONCE_BYTES],
            object_key.as_bytes(),
            file_key.as_slice(),
        )
        .ok_or(SealError::Crypto)?;

        let mut header = Vec::with_capacity(HEADER_BYTES);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&chunk_bytes.to_le_bytes());
        header.extend_from_slice(&[0u8; 4]);
        header.extend_from_slice(seal_public);
        header.extend_from_slice(&ephemeral_public);
        header.extend_from_slice(&wrapped);
        let header: [u8; HEADER_BYTES] = header.try_into().map_err(|_| SealError::Crypto)?;

        Ok(Self {
            object_key: object_key.to_owned(),
            chunk_bytes: chunk_bytes as usize,
            file_key,
            header,
            next_index: 0,
            pending: Vec::new(),
            stopped: false,
        })
    }

    /// The object's first 128 bytes.
    pub fn header(&self) -> &[u8; HEADER_BYTES] {
        &self.header
    }

    pub fn object_key(&self) -> &str {
        &self.object_key
    }

    pub fn chunk_bytes(&self) -> u32 {
        // Checked against MAX_CHUNK_BYTES in `new`.
        u32::try_from(self.chunk_bytes).unwrap_or(MAX_CHUNK_BYTES)
    }

    /// The index the next sealed chunk gets.
    pub fn next_index(&self) -> u64 {
        self.next_index
    }

    /// Plaintext bytes waiting for their chunk to fill.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Adds plaintext; returns the chunks it filled, sealed.
    pub fn push(&mut self, mut data: &[u8]) -> Result<Vec<SealedChunk>, SealError> {
        if self.stopped {
            return Err(SealError::Stopped);
        }
        let mut sealed = Vec::new();
        while !data.is_empty() {
            let room = self.chunk_bytes.saturating_sub(self.pending.len());
            let (head, rest) = data
                .split_at_checked(room.min(data.len()))
                .ok_or(SealError::Crypto)?;
            self.pending.extend_from_slice(head);
            data = rest;
            if self.pending.len() >= self.chunk_bytes {
                sealed.push(self.seal_pending(false)?);
            }
        }
        Ok(sealed)
    }

    /// Seals what is left as the last chunk.
    pub fn finish(mut self) -> Result<SealedChunk, SealError> {
        if self.stopped {
            return Err(SealError::Stopped);
        }
        self.seal_pending(true)
    }

    fn seal_pending(&mut self, last: bool) -> Result<SealedChunk, SealError> {
        let index = self.next_index;
        let result = index
            .checked_add(1)
            .ok_or(SealError::Full)
            .and_then(|next| {
                let aad = chunk_aad(self.object_key.as_bytes(), index, last);
                let bytes = encrypt(&self.file_key, &chunk_nonce(index), &aad, &self.pending)
                    .ok_or(SealError::Crypto)?;
                Ok((next, bytes))
            });
        match result {
            Ok((next, bytes)) => {
                self.next_index = next;
                self.pending.clear();
                Ok(SealedChunk { index, last, bytes })
            }
            Err(error) => {
                self.stopped = true;
                Err(error)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------

struct Header {
    chunk_bytes: usize,
    seal_public: [u8; 32],
    ephemeral_public: [u8; 32],
    wrapped: [u8; WRAPPED_BYTES],
}

fn read_header(sealed: &[u8]) -> Result<(Header, &[u8]), OpenError> {
    let (head, body) = sealed
        .split_at_checked(HEADER_BYTES)
        .ok_or(OpenError::NotSealed)?;
    let (magic, rest) = head.split_first_chunk::<8>().ok_or(OpenError::NotSealed)?;
    if magic != MAGIC {
        return Err(OpenError::NotSealed);
    }
    let (chunk_bytes, rest) = rest.split_first_chunk::<4>().ok_or(OpenError::BadHeader)?;
    let (spare, rest) = rest.split_first_chunk::<4>().ok_or(OpenError::BadHeader)?;
    let (seal_public, rest) = rest.split_first_chunk::<32>().ok_or(OpenError::BadHeader)?;
    let (ephemeral_public, rest) = rest.split_first_chunk::<32>().ok_or(OpenError::BadHeader)?;
    let wrapped: [u8; WRAPPED_BYTES] = rest.try_into().map_err(|_| OpenError::BadHeader)?;
    let chunk_bytes = u32::from_le_bytes(*chunk_bytes) as usize;
    if chunk_bytes == 0 || *spare != [0u8; 4] {
        return Err(OpenError::BadHeader);
    }
    Ok((
        Header {
            chunk_bytes,
            seal_public: *seal_public,
            ephemeral_public: *ephemeral_public,
            wrapped,
        },
        body,
    ))
}

/// Opens a whole sealed object named `object_key` with the customer's X25519
/// `secret`, returning its plaintext.
pub fn open_object(
    secret: &[u8; 32],
    object_key: &str,
    sealed: &[u8],
) -> Result<Vec<u8>, OpenError> {
    let (header, body) = read_header(sealed)?;
    if MontgomeryPoint::mul_base_clamped(*secret).to_bytes() != header.seal_public {
        return Err(OpenError::WrongKey);
    }
    let shared = x25519(secret, &header.ephemeral_public).ok_or(OpenError::WrongKey)?;
    let kek = wrap_key(&shared, &header.ephemeral_public, &header.seal_public)
        .ok_or(OpenError::WrongKey)?;
    let file_key: Zeroizing<[u8; 32]> = Zeroizing::new(
        decrypt(
            &kek,
            &[0u8; NONCE_BYTES],
            object_key.as_bytes(),
            &header.wrapped,
        )
        .map(Zeroizing::new)
        .and_then(|key| <[u8; 32]>::try_from(key.as_slice()).ok())
        .ok_or(OpenError::WrongKey)?,
    );

    let name = object_key.as_bytes();
    let mut plain = Vec::with_capacity(body.len());
    let mut chunks = body
        .chunks(header.chunk_bytes.saturating_add(TAG_BYTES))
        .peekable();
    let mut index: u64 = 0;
    if chunks.peek().is_none() {
        return Err(OpenError::CutShort {
            opened: plain,
            chunks: 0,
        });
    }
    while let Some(chunk) = chunks.next() {
        let nonce = chunk_nonce(index);
        let damaged = OpenError::Damaged { chunk: index };
        if chunks.peek().is_some() {
            let opened =
                decrypt(&file_key, &nonce, &chunk_aad(name, index, false), chunk).ok_or(damaged)?;
            plain.extend_from_slice(&opened);
        } else if let Some(opened) =
            decrypt(&file_key, &nonce, &chunk_aad(name, index, true), chunk)
        {
            plain.extend_from_slice(&opened);
            return Ok(plain);
        } else {
            // Not the last chunk: whole, genuine, but nothing came after it.
            let opened =
                decrypt(&file_key, &nonce, &chunk_aad(name, index, false), chunk).ok_or(damaged)?;
            if opened.len() != header.chunk_bytes {
                return Err(OpenError::Damaged { chunk: index });
            }
            plain.extend_from_slice(&opened);
            return Err(OpenError::CutShort {
                opened: plain,
                chunks: index.saturating_add(1),
            });
        }
        index = index.saturating_add(1);
    }
    Err(OpenError::CutShort {
        opened: plain,
        chunks: index,
    })
}

#[cfg(test)]
mod tests;
