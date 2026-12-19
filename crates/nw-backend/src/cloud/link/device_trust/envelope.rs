//! Sealed portal requests and replies, version 2.
//!
//! Request envelope `{"v":2,"gen","epk","nonce","ct"}`:
//! `k = HKDF-SHA256(salt = epk || seal_pub, ikm = X25519(e, seal_pub),
//! info = "nw-sealed-request-key-v2\0")`, AES-256-GCM with
//! `AAD = "nw-sealed-request-v2\0" || LP(node_id) || LP(method) || u32be(gen)`.
//!
//! The plaintext is a strict JSON object with exactly
//! `id, rn, iat, exp, reply_key, p, dev, sig`, where `sig` is the device's
//! Ed25519 signature over
//! `M = "nw-device-request-v2\0" || LP(node_id) || IK[32] || seal_pub[32]
//!      || LP(method) || LP(id) || rn[16] || u64be(iat) || u64be(exp)
//!      || reply_key[32] || SHA-256(p)[32]`.
//! The recorder fills in its own identity key and sealing key, so a body
//! signed for another recipient does not verify.
//!
//! Reply envelope `{"v":2,"epk","nonce","ct"}`, sealed to `reply_key` with
//! info `"nw-sealed-reply-key-v2\0"` and
//! `AAD = "nw-sealed-reply-v2\0" || LP(node_id) || LP(method) || LP(id)`.
//!
//! `Debug` of the request and reply types never shows `p`, `reply_key`,
//! the signed message or a reply's result.

use std::fmt;
use std::time::Instant;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Map, Value};
use zeroize::Zeroizing;

use super::freshness::RN_BYTES;
use super::log::HeadStatement;
use super::sealing_key::{SealingKey, SealingKeys};
use super::wire::{
    self, WireError, DEVICE_REQUEST_LABEL, REPLY_AAD_LABEL, REPLY_KEY_LABEL, REQUEST_AAD_LABEL,
    REQUEST_KEY_LABEL,
};

pub const ENVELOPE_VERSION: u64 = 2;
/// Largest sealed envelope accepted, as JSON text.
pub const MAX_ENVELOPE_BYTES: usize = 512 * 1024;
/// Largest `p` (the parameters' JSON text).
pub const MAX_PARAMS_BYTES: usize = 32 * 1024;
/// Longest `exp - iat` a request may claim.
pub const MAX_REQUEST_LIFETIME_SECS: u64 = 300;
/// AES-GCM tag length.
const TAG_BYTES: usize = 16;

const REQUEST_KEYS: [&str; 5] = ["v", "gen", "epk", "nonce", "ct"];
const REPLY_KEYS: [&str; 4] = ["v", "epk", "nonce", "ct"];
const INNER_KEYS: [&str; 8] = ["id", "rn", "iat", "exp", "reply_key", "p", "dev", "sig"];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    #[error("the sealed envelope is malformed")]
    Malformed,
    #[error("the sealed envelope is too large")]
    TooLarge,
    #[error("the request was sealed to a sealing key this recorder no longer has")]
    SealingKeyChanged,
    #[error("the sealed envelope could not be opened")]
    Unopenable,
    #[error("the sealed request's contents are malformed")]
    InnerMalformed,
    #[error("the sealed request has a duplicate JSON key")]
    DuplicateKey,
    #[error("the sealed request's id is not the relayed request's id")]
    IdMismatch,
    #[error("the sealed request's lifetime is invalid")]
    Lifetime,
    #[error("the sealed request's parameters are too large")]
    ParamsTooLarge,
    #[error("the sealed request's device key is not usable")]
    BadDeviceKey,
    #[error("the sealed request's reply key is not usable")]
    BadReplyKey,
    #[error("the sealed request's signature does not verify")]
    BadSignature,
    #[error("the system's random numbers are not available")]
    NoRandomness,
}

impl EnvelopeError {
    /// A stable code for fixtures and logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::TooLarge => "too_large",
            Self::SealingKeyChanged => "sealing_key_changed",
            Self::Unopenable => "unopenable",
            Self::InnerMalformed => "inner_malformed",
            Self::DuplicateKey => "duplicate_key",
            Self::IdMismatch => "id_mismatch",
            Self::Lifetime => "lifetime",
            Self::ParamsTooLarge => "params_too_large",
            Self::BadDeviceKey => "bad_device_key",
            Self::BadReplyKey => "bad_reply_key",
            Self::BadSignature => "bad_signature",
            Self::NoRandomness => "no_randomness",
        }
    }

    /// Whether the request could not be opened at all, so the answer can
    /// only be a plaintext error (`sealing_key_changed` or `unopenable`).
    pub fn is_unopened(&self) -> bool {
        matches!(
            self,
            Self::Malformed | Self::TooLarge | Self::SealingKeyChanged | Self::Unopenable
        )
    }

    /// The code of the plaintext error for a request that was not opened.
    pub fn plaintext_code(&self) -> &'static str {
        match self {
            Self::SealingKeyChanged => "sealing_key_changed",
            _ => "unopenable",
        }
    }
}

fn inner_error(error: WireError) -> EnvelopeError {
    match error {
        WireError::DuplicateKey => EnvelopeError::DuplicateKey,
        _ => EnvelopeError::InnerMalformed,
    }
}

/// A relayed request id: 32 lowercase hex characters.
pub fn is_request_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A sealed request as relayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestEnvelope {
    pub gen: u32,
    pub epk: [u8; 32],
    pub nonce: [u8; 12],
    pub ct: Vec<u8>,
}

impl RequestEnvelope {
    /// Strict: exactly `v`, `gen`, `epk`, `nonce`, `ct`, with `v` 2.
    pub fn from_json(value: &Value) -> Result<Self, EnvelopeError> {
        if value.to_string().len() > MAX_ENVELOPE_BYTES {
            return Err(EnvelopeError::TooLarge);
        }
        let map = value.as_object().ok_or(EnvelopeError::Malformed)?;
        wire::exact_keys(map, &REQUEST_KEYS).map_err(|_| EnvelopeError::Malformed)?;
        if wire::get_u64(map, "v").ok() != Some(ENVELOPE_VERSION) {
            return Err(EnvelopeError::Malformed);
        }
        let gen = wire::get_u64(map, "gen")
            .ok()
            .and_then(|gen| u32::try_from(gen).ok())
            .filter(|gen| *gen > 0)
            .ok_or(EnvelopeError::Malformed)?;
        let (epk, nonce, ct) = sealed_parts(map)?;
        Ok(Self {
            gen,
            epk,
            nonce,
            ct,
        })
    }

    /// [`Self::from_json`] of JSON text, refusing duplicate keys.
    pub fn parse_text(text: &str) -> Result<Self, EnvelopeError> {
        if text.len() > MAX_ENVELOPE_BYTES {
            return Err(EnvelopeError::TooLarge);
        }
        Self::from_json(&wire::parse_strict_json(text).map_err(|_| EnvelopeError::Malformed)?)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "v": ENVELOPE_VERSION,
            "gen": self.gen,
            "epk": wire::b64(&self.epk),
            "nonce": wire::b64(&self.nonce),
            "ct": wire::b64(&self.ct),
        })
    }
}

/// A sealed reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyEnvelope {
    pub epk: [u8; 32],
    pub nonce: [u8; 12],
    pub ct: Vec<u8>,
}

impl ReplyEnvelope {
    /// Strict: exactly `v`, `epk`, `nonce`, `ct`, with `v` 2.
    pub fn from_json(value: &Value) -> Result<Self, EnvelopeError> {
        if value.to_string().len() > MAX_ENVELOPE_BYTES {
            return Err(EnvelopeError::TooLarge);
        }
        let map = value.as_object().ok_or(EnvelopeError::Malformed)?;
        wire::exact_keys(map, &REPLY_KEYS).map_err(|_| EnvelopeError::Malformed)?;
        if wire::get_u64(map, "v").ok() != Some(ENVELOPE_VERSION) {
            return Err(EnvelopeError::Malformed);
        }
        let (epk, nonce, ct) = sealed_parts(map)?;
        Ok(Self { epk, nonce, ct })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "v": ENVELOPE_VERSION,
            "epk": wire::b64(&self.epk),
            "nonce": wire::b64(&self.nonce),
            "ct": wire::b64(&self.ct),
        })
    }
}

type SealedParts = ([u8; 32], [u8; 12], Vec<u8>);

fn sealed_parts(map: &Map<String, Value>) -> Result<SealedParts, EnvelopeError> {
    let epk = wire::get_b64(map, "epk").map_err(|_| EnvelopeError::Malformed)?;
    let nonce = wire::get_b64(map, "nonce").map_err(|_| EnvelopeError::Malformed)?;
    let ct = wire::get_str(map, "ct")
        .and_then(wire::unb64)
        .map_err(|_| EnvelopeError::Malformed)?;
    if ct.len() < TAG_BYTES {
        return Err(EnvelopeError::Malformed);
    }
    Ok((epk, nonce, ct))
}

/// `"nw-sealed-request-v2\0" || LP(node_id) || LP(method) || u32be(gen)`.
pub fn request_aad(node_id: &str, method: &str, gen: u32) -> Result<Vec<u8>, WireError> {
    let mut out = REQUEST_AAD_LABEL.to_vec();
    wire::put_lp(&mut out, node_id.as_bytes())?;
    wire::put_lp(&mut out, method.as_bytes())?;
    out.extend_from_slice(&gen.to_be_bytes());
    Ok(out)
}

/// `"nw-sealed-reply-v2\0" || LP(node_id) || LP(method) || LP(request_id)`.
pub fn reply_aad(node_id: &str, method: &str, request_id: &str) -> Result<Vec<u8>, WireError> {
    let mut out = REPLY_AAD_LABEL.to_vec();
    wire::put_lp(&mut out, node_id.as_bytes())?;
    wire::put_lp(&mut out, method.as_bytes())?;
    wire::put_lp(&mut out, request_id.as_bytes())?;
    Ok(out)
}

/// `HKDF-SHA256(salt = epk || recipient, ikm = shared, info)`.
pub fn derive_key(
    shared: &[u8; 32],
    epk: &[u8; 32],
    recipient: &[u8; 32],
    info: &[u8],
) -> Result<Zeroizing<[u8; 32]>, EnvelopeError> {
    let salt = [epk.as_slice(), recipient.as_slice()].concat();
    wire::hkdf_sha256(&salt, shared, info)
        .map(Zeroizing::new)
        .map_err(|_| EnvelopeError::Unopenable)
}

/// What is sealed and how, for one direction.
struct Sealing<'a> {
    info: &'a [u8],
    aad: &'a [u8],
}

fn seal_to(
    ephemeral: &[u8; 32],
    nonce: &[u8; 12],
    recipient: &[u8; 32],
    how: &Sealing<'_>,
    plaintext: &[u8],
) -> Result<([u8; 32], Vec<u8>), EnvelopeError> {
    let epk = wire::x25519_public(ephemeral);
    let shared =
        Zeroizing::new(wire::x25519(ephemeral, recipient).map_err(|_| EnvelopeError::Unopenable)?);
    let key = derive_key(&shared, &epk, recipient, how.info)?;
    let cipher =
        Aes256Gcm::new_from_slice(key.as_slice()).map_err(|_| EnvelopeError::Unopenable)?;
    let ct = cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad: how.aad,
            },
        )
        .map_err(|_| EnvelopeError::Unopenable)?;
    Ok((epk, ct))
}

fn open_from(
    scalar: &[u8; 32],
    own_public: &[u8; 32],
    sealed: (&[u8; 32], &[u8; 12], &[u8]),
    how: &Sealing<'_>,
) -> Result<Zeroizing<Vec<u8>>, EnvelopeError> {
    let (epk, nonce, ct) = sealed;
    let shared = Zeroizing::new(wire::x25519(scalar, epk).map_err(|_| EnvelopeError::Unopenable)?);
    let key = derive_key(&shared, epk, own_public, how.info)?;
    let cipher =
        Aes256Gcm::new_from_slice(key.as_slice()).map_err(|_| EnvelopeError::Unopenable)?;
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ct,
                aad: how.aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| EnvelopeError::Unopenable)
}

/// The recorder a request is for: its node id and its own keys.
#[derive(Debug, Clone, Copy)]
pub struct Recipient<'a> {
    pub node_id: &'a str,
    pub ik_pub: &'a [u8; 32],
    pub seal_pub: &'a [u8; 32],
}

/// Shown by `Debug` in place of a field that must not reach a log.
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// The signed fields of an inner request.
#[derive(Clone, Copy)]
pub struct SignedFields<'a> {
    pub id: &'a str,
    pub rn: [u8; RN_BYTES],
    pub iat: u64,
    pub exp: u64,
    pub reply_key: [u8; 32],
    /// The parameters' JSON text, exactly as sent.
    pub p: &'a str,
}

impl fmt::Debug for SignedFields<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedFields")
            .field("id", &self.id)
            .field("iat", &self.iat)
            .field("exp", &self.exp)
            .field("reply_key", &Redacted)
            .field("p", &Redacted)
            .finish_non_exhaustive()
    }
}

/// The bytes `M` a device signs for a request.
pub fn request_signing_bytes(
    to: &Recipient<'_>,
    method: &str,
    fields: &SignedFields<'_>,
) -> Result<Vec<u8>, WireError> {
    let mut out = DEVICE_REQUEST_LABEL.to_vec();
    wire::put_lp(&mut out, to.node_id.as_bytes())?;
    out.extend_from_slice(to.ik_pub);
    out.extend_from_slice(to.seal_pub);
    wire::put_lp(&mut out, method.as_bytes())?;
    wire::put_lp(&mut out, fields.id.as_bytes())?;
    out.extend_from_slice(&fields.rn);
    out.extend_from_slice(&fields.iat.to_be_bytes());
    out.extend_from_slice(&fields.exp.to_be_bytes());
    out.extend_from_slice(&fields.reply_key);
    out.extend_from_slice(&wire::sha256(&[fields.p.as_bytes()]));
    Ok(out)
}

/// The plaintext of a sealed request. `Debug` shows the id, times and
/// device id only.
#[derive(Clone, PartialEq, Eq)]
pub struct InnerRequest {
    pub id: String,
    pub rn: [u8; RN_BYTES],
    pub iat: u64,
    pub exp: u64,
    pub reply_key: [u8; 32],
    /// The parameters as JSON text (signed as these exact bytes).
    pub p: String,
    pub dev: [u8; 32],
    pub sig: [u8; 64],
}

impl fmt::Debug for InnerRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InnerRequest")
            .field("id", &self.id)
            .field("iat", &self.iat)
            .field("exp", &self.exp)
            .field("dev", &wire::device_id(&self.dev))
            .field("reply_key", &Redacted)
            .field("p", &Redacted)
            .finish_non_exhaustive()
    }
}

impl InnerRequest {
    /// Sign `fields` for `method` to `to` with the device key `device`.
    pub fn sign(
        device: &SigningKey,
        to: &Recipient<'_>,
        method: &str,
        fields: &SignedFields<'_>,
    ) -> Result<Self, EnvelopeError> {
        let message =
            request_signing_bytes(to, method, fields).map_err(|_| EnvelopeError::InnerMalformed)?;
        Ok(Self {
            id: fields.id.to_owned(),
            rn: fields.rn,
            iat: fields.iat,
            exp: fields.exp,
            reply_key: fields.reply_key,
            p: fields.p.to_owned(),
            dev: device.verifying_key().to_bytes(),
            sig: device.sign(&message).to_bytes(),
        })
    }

    pub fn signed_fields(&self) -> SignedFields<'_> {
        SignedFields {
            id: &self.id,
            rn: self.rn,
            iat: self.iat,
            exp: self.exp,
            reply_key: self.reply_key,
            p: &self.p,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "rn": wire::b64(&self.rn),
            "iat": self.iat,
            "exp": self.exp,
            "reply_key": wire::b64(&self.reply_key),
            "p": self.p,
            "dev": wire::b64(&self.dev),
            "sig": wire::b64(&self.sig),
        })
    }

    /// The plaintext as sealed (keys in byte order).
    pub fn to_text(&self) -> String {
        wire::canonical_text(&self.to_json())
    }

    /// Strict parse of a plaintext: exactly the eight keys, no duplicate
    /// key anywhere, `p` parsed once into an object.
    pub fn parse(plaintext: &[u8]) -> Result<(Self, Map<String, Value>), EnvelopeError> {
        let text = std::str::from_utf8(plaintext).map_err(|_| EnvelopeError::InnerMalformed)?;
        let map = wire::parse_strict_object(text).map_err(inner_error)?;
        wire::exact_keys(&map, &INNER_KEYS).map_err(|_| EnvelopeError::InnerMalformed)?;
        let id = wire::get_str(&map, "id").map_err(inner_error)?;
        if !is_request_id(id) {
            return Err(EnvelopeError::InnerMalformed);
        }
        let rn = wire::get_b64(&map, "rn").map_err(inner_error)?;
        let iat = wire::get_u64(&map, "iat").map_err(inner_error)?;
        let exp = wire::get_u64(&map, "exp").map_err(inner_error)?;
        if exp <= iat || exp - iat > MAX_REQUEST_LIFETIME_SECS {
            return Err(EnvelopeError::Lifetime);
        }
        let reply_key: [u8; 32] = wire::get_b64(&map, "reply_key").map_err(inner_error)?;
        if wire::is_low_order_x25519(&reply_key) {
            return Err(EnvelopeError::BadReplyKey);
        }
        let p = wire::get_str(&map, "p").map_err(inner_error)?;
        if p.len() > MAX_PARAMS_BYTES {
            return Err(EnvelopeError::ParamsTooLarge);
        }
        let params = wire::parse_strict_object(p).map_err(inner_error)?;
        let dev: [u8; 32] = wire::get_b64(&map, "dev").map_err(inner_error)?;
        if !wire::is_usable_ed25519(&dev) {
            return Err(EnvelopeError::BadDeviceKey);
        }
        let sig = wire::get_b64(&map, "sig").map_err(inner_error)?;
        let inner = Self {
            id: id.to_owned(),
            rn,
            iat,
            exp,
            reply_key,
            p: p.to_owned(),
            dev,
            sig,
        };
        Ok((inner, params))
    }
}

/// Seal an inner request as a browser does. Deterministic: `ephemeral`
/// and `nonce` must be fresh random values outside tests and vectors.
pub fn seal_request_with(
    ephemeral: &[u8; 32],
    nonce: &[u8; 12],
    seal_pub: &[u8; 32],
    gen: u32,
    node_id: &str,
    method: &str,
    inner_text: &str,
) -> Result<RequestEnvelope, EnvelopeError> {
    let aad = request_aad(node_id, method, gen).map_err(|_| EnvelopeError::Malformed)?;
    let how = Sealing {
        info: REQUEST_KEY_LABEL,
        aad: &aad,
    };
    let (epk, ct) = seal_to(ephemeral, nonce, seal_pub, &how, inner_text.as_bytes())?;
    Ok(RequestEnvelope {
        gen,
        epk,
        nonce: *nonce,
        ct,
    })
}

/// Where a relayed request came in: this recorder, the method and request
/// id the relay named.
#[derive(Debug, Clone, Copy)]
pub struct OpenContext<'a> {
    pub node_id: &'a str,
    pub ik_pub: &'a [u8; 32],
    pub method: &'a str,
    pub request_id: &'a str,
}

/// A request that was opened and parsed; its signature is not checked yet.
#[derive(Clone)]
pub struct OpenedRequest {
    gen: u32,
    method: String,
    inner: InnerRequest,
    params: Map<String, Value>,
    message: Vec<u8>,
}

impl fmt::Debug for OpenedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedRequest")
            .field("gen", &self.gen)
            .field("method", &self.method)
            .field("inner", &self.inner)
            .field("params", &Redacted)
            .finish_non_exhaustive()
    }
}

impl OpenedRequest {
    pub fn gen(&self) -> u32 {
        self.gen
    }

    /// The method the relay named (bound by the AAD and the signature).
    pub fn method(&self) -> &str {
        &self.method
    }

    pub fn request_id(&self) -> &str {
        &self.inner.id
    }

    /// The device key the request claims to come from.
    pub fn device(&self) -> &[u8; 32] {
        &self.inner.dev
    }

    pub fn inner(&self) -> &InnerRequest {
        &self.inner
    }

    /// The bytes the device's signature must cover.
    pub fn signed_message(&self) -> &[u8] {
        &self.message
    }

    /// Check the device's signature (`verify_strict`).
    pub fn verify_signature(self) -> Result<VerifiedRequest, EnvelopeError> {
        wire::verify_ed25519(&self.inner.dev, &self.message, &self.inner.sig)
            .map_err(|_| EnvelopeError::BadSignature)?;
        Ok(VerifiedRequest { opened: self })
    }
}

/// A request whose device signature verified. Only
/// [`OpenedRequest::verify_signature`] makes one.
#[derive(Clone)]
pub struct VerifiedRequest {
    opened: OpenedRequest,
}

impl fmt::Debug for VerifiedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedRequest")
            .field("opened", &self.opened)
            .finish()
    }
}

impl VerifiedRequest {
    pub fn gen(&self) -> u32 {
        self.opened.gen
    }

    /// The method the relay named (bound by the AAD and the signature).
    pub fn method(&self) -> &str {
        &self.opened.method
    }

    pub fn request_id(&self) -> &str {
        &self.opened.inner.id
    }

    pub fn device(&self) -> &[u8; 32] {
        &self.opened.inner.dev
    }

    pub fn rn(&self) -> &[u8; RN_BYTES] {
        &self.opened.inner.rn
    }

    pub fn iat(&self) -> u64 {
        self.opened.inner.iat
    }

    pub fn exp(&self) -> u64 {
        self.opened.inner.exp
    }

    pub fn reply_key(&self) -> &[u8; 32] {
        &self.opened.inner.reply_key
    }

    pub fn params(&self) -> &Map<String, Value> {
        &self.opened.params
    }

    pub fn into_params(self) -> Map<String, Value> {
        self.opened.params
    }
}

/// Open a relayed request with the sealing key of its `gen` (the current
/// one, or the previous one within its grace window).
pub fn open_request(
    keys: &SealingKeys,
    at: Instant,
    ctx: &OpenContext<'_>,
    envelope: &Value,
) -> Result<OpenedRequest, EnvelopeError> {
    let envelope = RequestEnvelope::from_json(envelope)?;
    let key = keys
        .key_for_gen(envelope.gen, at)
        .ok_or(EnvelopeError::SealingKeyChanged)?;
    open_request_with_key(key, ctx, &envelope)
}

/// [`open_request`] with a given key, in the check order: generation,
/// AEAD, strict inner request, `id` equal to the relayed request id.
pub fn open_request_with_key(
    key: &SealingKey,
    ctx: &OpenContext<'_>,
    envelope: &RequestEnvelope,
) -> Result<OpenedRequest, EnvelopeError> {
    if envelope.gen != key.gen() {
        return Err(EnvelopeError::SealingKeyChanged);
    }
    if !is_request_id(ctx.request_id) {
        return Err(EnvelopeError::Malformed);
    }
    let aad =
        request_aad(ctx.node_id, ctx.method, envelope.gen).map_err(|_| EnvelopeError::Malformed)?;
    let how = Sealing {
        info: REQUEST_KEY_LABEL,
        aad: &aad,
    };
    let seal_pub = key.public();
    let plaintext = open_from(
        key.secret(),
        &seal_pub,
        (&envelope.epk, &envelope.nonce, envelope.ct.as_slice()),
        &how,
    )?;
    let (inner, params) = InnerRequest::parse(&plaintext)?;
    if !wire::ct_eq(inner.id.as_bytes(), ctx.request_id.as_bytes()) {
        return Err(EnvelopeError::IdMismatch);
    }
    let to = Recipient {
        node_id: ctx.node_id,
        ik_pub: ctx.ik_pub,
        seal_pub: &seal_pub,
    };
    let message = request_signing_bytes(&to, ctx.method, &inner.signed_fields())
        .map_err(|_| EnvelopeError::InnerMalformed)?;
    Ok(OpenedRequest {
        gen: envelope.gen,
        method: ctx.method.to_owned(),
        inner,
        params,
        message,
    })
}

/// What a sealed reply says. `Debug` does not show a result.
#[derive(Clone, PartialEq)]
pub enum ReplyOutcome {
    Ok(Value),
    Err {
        error: String,
        code: String,
        /// The current `rn`, sent with `code = "stale"`.
        rn: Option<[u8; RN_BYTES]>,
    },
}

impl fmt::Debug for ReplyOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok(_) => f.debug_tuple("Ok").field(&Redacted).finish(),
            Self::Err { error, code, rn } => f
                .debug_struct("Err")
                .field("error", error)
                .field("code", code)
                .field("rn", rn)
                .finish(),
        }
    }
}

/// The reply plaintext: `{"ok":true,"result","head"}` or
/// `{"ok":false,"error","code","head"}` (+ `"rn"`), keys in byte order.
pub fn reply_plaintext(outcome: &ReplyOutcome, head: &HeadStatement) -> String {
    let body = match outcome {
        ReplyOutcome::Ok(result) => json!({"ok": true, "result": result, "head": head.to_json()}),
        ReplyOutcome::Err { error, code, rn } => {
            let mut body = json!({
                "ok": false,
                "error": error,
                "code": code,
                "head": head.to_json(),
            });
            if let (Some(rn), Some(map)) = (rn, body.as_object_mut()) {
                map.insert("rn".into(), Value::String(wire::b64(rn)));
            }
            body
        }
    };
    wire::canonical_text(&body)
}

/// Who a reply is for.
#[derive(Clone, Copy)]
pub struct ReplyTo<'a> {
    pub node_id: &'a str,
    pub method: &'a str,
    pub request_id: &'a str,
    pub reply_key: &'a [u8; 32],
}

impl fmt::Debug for ReplyTo<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyTo")
            .field("node_id", &self.node_id)
            .field("method", &self.method)
            .field("request_id", &self.request_id)
            .field("reply_key", &Redacted)
            .finish()
    }
}

/// Seal a reply with fresh random values.
pub fn seal_reply(
    to: &ReplyTo<'_>,
    outcome: &ReplyOutcome,
    head: &HeadStatement,
) -> Result<ReplyEnvelope, EnvelopeError> {
    let mut ephemeral = Zeroizing::new([0u8; 32]);
    let mut nonce = [0u8; 12];
    getrandom::getrandom(ephemeral.as_mut_slice()).map_err(|_| EnvelopeError::NoRandomness)?;
    getrandom::getrandom(&mut nonce).map_err(|_| EnvelopeError::NoRandomness)?;
    seal_reply_with(&ephemeral, &nonce, to, outcome, head)
}

/// [`seal_reply`] with given values (deterministic, for vectors).
pub fn seal_reply_with(
    ephemeral: &[u8; 32],
    nonce: &[u8; 12],
    to: &ReplyTo<'_>,
    outcome: &ReplyOutcome,
    head: &HeadStatement,
) -> Result<ReplyEnvelope, EnvelopeError> {
    let aad =
        reply_aad(to.node_id, to.method, to.request_id).map_err(|_| EnvelopeError::Malformed)?;
    let how = Sealing {
        info: REPLY_KEY_LABEL,
        aad: &aad,
    };
    let plaintext = reply_plaintext(outcome, head);
    let (epk, ct) = seal_to(ephemeral, nonce, to.reply_key, &how, plaintext.as_bytes())?;
    Ok(ReplyEnvelope {
        epk,
        nonce: *nonce,
        ct,
    })
}

/// Open a reply as the browser does, with the scalar of its `reply_key`.
pub fn open_reply(
    reply_scalar: &[u8; 32],
    node_id: &str,
    method: &str,
    request_id: &str,
    envelope: &Value,
) -> Result<Map<String, Value>, EnvelopeError> {
    let envelope = ReplyEnvelope::from_json(envelope)?;
    let aad = reply_aad(node_id, method, request_id).map_err(|_| EnvelopeError::Malformed)?;
    let how = Sealing {
        info: REPLY_KEY_LABEL,
        aad: &aad,
    };
    let own_public = wire::x25519_public(reply_scalar);
    let plaintext = open_from(
        reply_scalar,
        &own_public,
        (&envelope.epk, &envelope.nonce, envelope.ct.as_slice()),
        &how,
    )?;
    let text = std::str::from_utf8(&plaintext).map_err(|_| EnvelopeError::InnerMalformed)?;
    wire::parse_strict_object(text).map_err(inner_error)
}
