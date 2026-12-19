//! Byte layouts shared by every device-trust format: length prefixes,
//! domain-separation labels, Crockford base32, typed fingerprints, strict
//! JSON, and the small cryptographic helpers the formats are built from.
//!
//! Conventions: `LP(x) = u16be(len(x)) || x` for every variable-length
//! field; integers are big-endian; times are Unix seconds; JSON carries
//! bytes as base64url without padding.

use std::fmt;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use curve25519_dalek::edwards::CompressedEdwardsY;
use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::{Signature, VerifyingKey};
use hmac::{Hmac, Mac};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};

// Every signature, MAC and key derivation has its own NUL-terminated ASCII
// label, and no label is a prefix of another (checked by a test).

/// Typed fingerprint: `label || type || "\0" || public key`.
pub const FP_LABEL: &[u8] = b"nw-fp-v1\0";
/// Sealing-key statement, signed by the recorder's identity key.
pub const SEALING_KEY_LABEL: &[u8] = b"nw-sealing-key-v1\0";
/// HKDF info of a sealed request's key.
pub const REQUEST_KEY_LABEL: &[u8] = b"nw-sealed-request-key-v2\0";
/// Associated data of a sealed request.
pub const REQUEST_AAD_LABEL: &[u8] = b"nw-sealed-request-v2\0";
/// HKDF info of a sealed reply's key.
pub const REPLY_KEY_LABEL: &[u8] = b"nw-sealed-reply-key-v2\0";
/// Associated data of a sealed reply.
pub const REPLY_AAD_LABEL: &[u8] = b"nw-sealed-reply-v2\0";
/// A device's signature over a request.
pub const DEVICE_REQUEST_LABEL: &[u8] = b"nw-device-request-v2\0";
/// A device's signature over a device-list operation.
pub const DEVICE_OP_LABEL: &[u8] = b"nw-device-op-v1\0";
/// A device-list log entry hash.
pub const DEVICE_LOG_LABEL: &[u8] = b"nw-device-log-v1\0";
/// The hash a device list's log starts from.
pub const DEVICE_LOG_GENESIS_LABEL: &[u8] = b"nw-device-log-genesis-v1\0";
/// Head statement, signed by the recorder's identity key.
pub const DEVICE_HEAD_LABEL: &[u8] = b"nw-device-head-v1\0";
/// Pairing MAC sent by a new device.
pub const PAIR_LABEL: &[u8] = b"nw-pair-v1\0";
/// Confirmation MAC the recorder returns after pairing.
pub const PAIR_CONFIRM_LABEL: &[u8] = b"nw-pair-confirm-v1\0";
/// Reserved for approving a device from another device (not used yet).
pub const APPROVE_LABEL: &[u8] = b"nw-approve-v1\0";
/// Reserved for handing recorder keys to an approved device (not used yet).
pub const APPROVE_PINS_LABEL: &[u8] = b"nw-approve-pins-v1\0";
/// Reserved for a device's statement about a recorder key (not used yet).
pub const PIN_LABEL: &[u8] = b"nw-pin-v1\0";
/// A trusted device's one-time confirmation of one assistant request.
pub const ASSISTANT_CONFIRM_LABEL: &[u8] = b"nw-assistant-confirm-v1\0";
/// The hash of an assistant request that a confirmation names.
pub const ASSISTANT_REQUEST_LABEL: &[u8] = b"nw-assistant-request-v1\0";

/// Every label above, for the uniqueness test.
pub const ALL_LABELS: &[&[u8]] = &[
    FP_LABEL,
    SEALING_KEY_LABEL,
    REQUEST_KEY_LABEL,
    REQUEST_AAD_LABEL,
    REPLY_KEY_LABEL,
    REPLY_AAD_LABEL,
    DEVICE_REQUEST_LABEL,
    DEVICE_OP_LABEL,
    DEVICE_LOG_LABEL,
    DEVICE_LOG_GENESIS_LABEL,
    DEVICE_HEAD_LABEL,
    PAIR_LABEL,
    PAIR_CONFIRM_LABEL,
    APPROVE_LABEL,
    APPROVE_PINS_LABEL,
    PIN_LABEL,
    ASSISTANT_CONFIRM_LABEL,
    ASSISTANT_REQUEST_LABEL,
];

/// Crockford base32, most significant bit first.
pub const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Bits of a shown fingerprint (20 characters).
pub const FINGERPRINT_BITS: usize = 100;
/// Bits of a device id (26 characters, the last 2 bits zero).
pub const DEVICE_ID_BITS: usize = 128;

const DUPLICATE_KEY: &str = "duplicate JSON object key";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("a length-prefixed field is longer than 65535 bytes")]
    TooLong,
    #[error("malformed: {0}")]
    Malformed(&'static str),
    #[error("a JSON object has a duplicate key")]
    DuplicateKey,
    #[error("the public key is not usable")]
    BadKey,
    #[error("the signature does not verify")]
    BadSignature,
    #[error("the key exchange gave no shared secret")]
    LowOrderPoint,
    #[error("a cryptographic primitive failed")]
    Crypto,
}

/// `LP(field)`: its length as `u16be`, then the field.
pub fn lp(field: &[u8]) -> Result<Vec<u8>, WireError> {
    let mut out = Vec::with_capacity(field.len().saturating_add(2));
    put_lp(&mut out, field)?;
    Ok(out)
}

/// Append `LP(field)` to `out`.
pub fn put_lp(out: &mut Vec<u8>, field: &[u8]) -> Result<(), WireError> {
    let len = u16::try_from(field.len()).map_err(|_| WireError::TooLong)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(field);
    Ok(())
}

/// The first `bits` bits of `bytes` in Crockford base32 (the last
/// character is padded with zero bits).
pub fn crockford_encode_bits(bytes: &[u8], bits: usize) -> String {
    let bits = bits.min(bytes.len().saturating_mul(8));
    let chars = bits.div_ceil(5);
    let mut out = String::with_capacity(chars);
    for index in 0..chars {
        let mut value = 0usize;
        for offset in 0..5 {
            let bit = index * 5 + offset;
            let set = bit < bits
                && bytes
                    .get(bit / 8)
                    .is_some_and(|byte| ((*byte >> (7 - bit % 8)) & 1) == 1);
            value = (value << 1) | usize::from(set);
        }
        if let Some(c) = CROCKFORD_ALPHABET.get(value) {
            out.push(char::from(*c));
        }
    }
    out
}

/// All of `bytes` in Crockford base32.
pub fn crockford_encode(bytes: &[u8]) -> String {
    crockford_encode_bits(bytes, bytes.len().saturating_mul(8))
}

fn crockford_value(c: char) -> Option<u32> {
    let c = match c.to_ascii_uppercase() {
        'O' => '0',
        'I' | 'L' => '1',
        other => other,
    };
    CROCKFORD_ALPHABET
        .iter()
        .position(|a| char::from(*a) == c)
        .and_then(|p| u32::try_from(p).ok())
}

/// Decode Crockford base32, ignoring hyphens and case (`O` reads as `0`,
/// `I` and `L` as `1`). Leftover bits must be zero.
pub fn crockford_decode(text: &str) -> Result<Vec<u8>, WireError> {
    let mut acc: u32 = 0;
    let mut pending: u32 = 0;
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    for c in text.chars() {
        if c == '-' {
            continue;
        }
        let value = crockford_value(c).ok_or(WireError::Malformed("not Crockford base32"))?;
        acc = (acc << 5) | value;
        pending += 5;
        if pending >= 8 {
            pending -= 8;
            out.push(((acc >> pending) & 0xff) as u8);
            acc &= (1u32 << pending) - 1;
        }
    }
    if acc != 0 {
        return Err(WireError::Malformed("Crockford padding bits are not zero"));
    }
    Ok(out)
}

/// `text` in groups of `size` characters joined by hyphens.
pub fn grouped(text: &str, size: usize) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / size.max(1));
    for (index, c) in text.chars().enumerate() {
        if index > 0 && size > 0 && index % size == 0 {
            out.push('-');
        }
        out.push(c);
    }
    out
}

/// What a fingerprint is of: the type is hashed in, so one key never has
/// the same fingerprint in two roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FingerprintType {
    RecorderEd25519,
    DeviceEd25519,
    BackupX25519,
    RecoveryEd25519,
}

impl FingerprintType {
    pub const ALL: [Self; 4] = [
        Self::RecorderEd25519,
        Self::DeviceEd25519,
        Self::BackupX25519,
        Self::RecoveryEd25519,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RecorderEd25519 => "recorder-ed25519",
            Self::DeviceEd25519 => "device-ed25519",
            Self::BackupX25519 => "backup-x25519",
            Self::RecoveryEd25519 => "recovery-ed25519",
        }
    }
}

impl fmt::Display for FingerprintType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `SHA-256("nw-fp-v1\0" || type || "\0" || public)`.
pub fn fp_hash(ty: FingerprintType, public: &[u8]) -> [u8; 32] {
    sha256(&[FP_LABEL, ty.as_str().as_bytes(), b"\0", public])
}

/// The shown fingerprint: the first 100 bits of [`fp_hash`] as
/// `XXXXX-XXXXX-XXXXX-XXXXX`.
pub fn fingerprint(ty: FingerprintType, public: &[u8]) -> String {
    grouped(
        &crockford_encode_bits(&fp_hash(ty, public), FINGERPRINT_BITS),
        5,
    )
}

/// A device's id: the first 128 bits of its `device-ed25519` hash, 26
/// Crockford characters (the last 2 bits zero).
pub fn device_id(public: &[u8; 32]) -> String {
    crockford_encode_bits(
        &fp_hash(FingerprintType::DeviceEd25519, public),
        DEVICE_ID_BITS,
    )
}

/// Base64url without padding.
pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Strict base64url without padding (padding and non-zero trailing bits
/// are refused).
pub fn unb64(text: &str) -> Result<Vec<u8>, WireError> {
    URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| WireError::Malformed("not base64url"))
}

/// Exactly `N` bytes of base64url.
pub fn unb64_array<const N: usize>(text: &str) -> Result<[u8; N], WireError> {
    unb64(text)?
        .try_into()
        .map_err(|_| WireError::Malformed("wrong byte length"))
}

/// Lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Byte strings compared without an early exit.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// `SHA-256(parts[0] || parts[1] || ...)`.
pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        Digest::update(&mut hash, *part);
    }
    hash.finalize().into()
}

/// `HMAC-SHA256(key, parts[0] || parts[1] || ...)`.
pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> Result<[u8; 32], WireError> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).map_err(|_| WireError::Crypto)?;
    for part in parts {
        Mac::update(&mut mac, part);
    }
    Ok(mac.finalize().into_bytes().into())
}

/// HKDF-SHA256 (RFC 5869) with one 32-byte output block.
pub fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8]) -> Result<[u8; 32], WireError> {
    let prk = hmac_sha256(salt, &[ikm])?;
    let counter: &[u8] = &[1];
    hmac_sha256(&prk, &[info, counter])
}

/// An Ed25519 public key that is a valid point and not of small order.
pub fn ed25519_public(public: &[u8; 32]) -> Result<VerifyingKey, WireError> {
    let point = CompressedEdwardsY(*public)
        .decompress()
        .ok_or(WireError::BadKey)?;
    if point.is_small_order() {
        return Err(WireError::BadKey);
    }
    VerifyingKey::from_bytes(public).map_err(|_| WireError::BadKey)
}

/// Whether `public` is a usable Ed25519 public key.
pub fn is_usable_ed25519(public: &[u8; 32]) -> bool {
    ed25519_public(public).is_ok()
}

/// `verify_strict` of `signature` over `message` by `public` (small-order
/// keys refused).
pub fn verify_ed25519(
    public: &[u8; 32],
    message: &[u8],
    signature: &[u8; 64],
) -> Result<(), WireError> {
    ed25519_public(public)?
        .verify_strict(message, &Signature::from_bytes(signature))
        .map_err(|_| WireError::BadSignature)
}

/// X25519, refusing the all-zero shared secret a low-order point gives.
pub fn x25519(scalar: &[u8; 32], point: &[u8; 32]) -> Result<[u8; 32], WireError> {
    let shared = MontgomeryPoint(*point).mul_clamped(*scalar).to_bytes();
    if ct_eq(&shared, &[0u8; 32]) {
        return Err(WireError::LowOrderPoint);
    }
    Ok(shared)
}

/// The X25519 public key of `scalar`.
pub fn x25519_public(scalar: &[u8; 32]) -> [u8; 32] {
    MontgomeryPoint::mul_base_clamped(*scalar).to_bytes()
}

/// Whether `point` is a low-order X25519 key (any clamped scalar maps it
/// to zero).
pub fn is_low_order_x25519(point: &[u8; 32]) -> bool {
    x25519(&[0x5a; 32], point).is_err()
}

/// Whether `text` is safe to show as a plain-text label: at most
/// `max_chars` characters, no control characters, and nothing that draws
/// nothing or changes the direction of the text around it (see
/// [`is_invisible_or_format`]).
pub fn is_plain_text(text: &str, max_chars: usize) -> bool {
    text.chars().count() <= max_chars
        && !text
            .chars()
            .any(|c| c.is_control() || is_invisible_or_format(c))
}

/// Unicode format characters (general category `Cf`: soft hyphen, zero
/// width and joiner characters, direction marks, embeddings, overrides
/// and isolates, invisible operators, the byte order mark, interlinear
/// annotation characters and the like), the whole tag block
/// U+E0000-U+E007F, the line and paragraph separators, and the Hangul
/// fillers, which show as nothing.
pub fn is_invisible_or_format(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{115f}'..='\u{1160}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// Longest user, tenant or node id, in bytes.
pub const MAX_ID_BYTES: usize = 64;

/// A user, tenant or node id: 1 to 64 ASCII letters, digits, `-` or `_`
/// (a UUID fits). Ids go into event log actors, plugin principals and
/// the pairing QR code's fragment, so nothing else is allowed.
pub fn is_valid_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_ID_BYTES
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Parse JSON, refusing a duplicate key in any object at any depth and
/// anything after the value.
pub fn parse_strict_json(text: &str) -> Result<Value, WireError> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let Strict(value) = Strict::deserialize(&mut deserializer).map_err(|error| {
        if error.to_string().contains(DUPLICATE_KEY) {
            WireError::DuplicateKey
        } else {
            WireError::Malformed("not JSON")
        }
    })?;
    deserializer
        .end()
        .map_err(|_| WireError::Malformed("text after the JSON value"))?;
    Ok(value)
}

/// [`parse_strict_json`] of a JSON object.
pub fn parse_strict_object(text: &str) -> Result<Map<String, Value>, WireError> {
    match parse_strict_json(text)? {
        Value::Object(map) => Ok(map),
        _ => Err(WireError::Malformed("not a JSON object")),
    }
}

/// A [`Value`] whose objects had no duplicate keys.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Strict;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Strict, E> {
        Ok(Strict(Value::Bool(v)))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Strict, E> {
        Ok(Strict(Value::from(v)))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Strict, E> {
        Ok(Strict(Value::from(v)))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Strict, E> {
        Number::from_f64(v)
            .map(|n| Strict(Value::Number(n)))
            .ok_or_else(|| E::custom("not a finite number"))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Strict, E> {
        Ok(Strict(Value::String(v.to_owned())))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Strict, E> {
        Ok(Strict(Value::String(v)))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Strict, E> {
        Ok(Strict(Value::Null))
    }

    fn visit_none<E: de::Error>(self) -> Result<Strict, E> {
        Ok(Strict(Value::Null))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Strict, A::Error> {
        let mut items = Vec::new();
        while let Some(Strict(item)) = seq.next_element::<Strict>()? {
            items.push(item);
        }
        Ok(Strict(Value::Array(items)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Strict, A::Error> {
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom(DUPLICATE_KEY));
            }
            let Strict(value) = map.next_value::<Strict>()?;
            object.insert(key, value);
        }
        Ok(Strict(Value::Object(object)))
    }
}

/// JSON text with object keys in byte order and no spaces: the form every
/// signed or hashed JSON text here is written in.
pub fn canonical_text(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                if let Some(item) = map.get(key) {
                    write_canonical(item, out);
                }
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// `map` has exactly `keys` (it cannot have duplicates).
pub fn exact_keys(map: &Map<String, Value>, keys: &[&str]) -> Result<(), WireError> {
    if map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key)) {
        Ok(())
    } else {
        Err(WireError::Malformed("unexpected or missing keys"))
    }
}

pub fn get_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, WireError> {
    map.get(key)
        .and_then(Value::as_str)
        .ok_or(WireError::Malformed("expected a string"))
}

pub fn get_u64(map: &Map<String, Value>, key: &str) -> Result<u64, WireError> {
    map.get(key)
        .and_then(Value::as_u64)
        .ok_or(WireError::Malformed("expected an unsigned integer"))
}

pub fn get_b64<const N: usize>(map: &Map<String, Value>, key: &str) -> Result<[u8; N], WireError> {
    unb64_array(get_str(map, key)?)
}
