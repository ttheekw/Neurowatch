//! Two-step sign-in: a code from an authenticator app (TOTP, RFC 6238) after
//! the password, or a single-use recovery code.
//!
//! - Codes: HMAC-SHA1, 6 digits, a 30-second step, one step either side
//!   accepted (the `totp-rs` crate does the HMAC, truncation and the
//!   constant-time compare). A step is accepted once per user: the last one
//!   used is stored ([`TwoStep::last_step`]) and anything at or before it is
//!   refused.
//! - The 160-bit secret is stored in the configuration sealed with
//!   AES-256-GCM under a separate key file, `accounts/two-step.key` next to
//!   `config.json` ([`key_path`]). The key file is owner-only (0600 in a 0700
//!   folder) on Unix and protected with DPAPI for the current user on Windows
//!   (`nw_analytics_sdk::secrets`). A copy of the configuration without the
//!   key file cannot produce codes. Each sealed secret names its user in the
//!   AEAD's associated data, so it opens for that user only.
//! - Recovery codes: ten codes of 80 random bits each, stored only as salted
//!   PBKDF2-HMAC-SHA256 hashes and checked in constant time, all ten every
//!   time.

use std::fmt;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::random_bytes;

/// The issuer authenticator apps show next to the user name.
pub const ISSUER: &str = "NeuroWatch";
/// Seconds per code.
pub const STEP_SECS: u64 = 30;
pub const DIGITS: usize = 6;
/// 160 bits, as RFC 4226 recommends.
pub const SECRET_BYTES: usize = 20;
pub const RECOVERY_CODES: usize = 10;
/// 80 bits: 16 base32 characters.
const RECOVERY_BYTES: usize = 10;
const RECOVERY_CHARS: usize = 16;
/// Enough for 80-bit random inputs; ten checks take a few milliseconds.
const RECOVERY_ITERATIONS: u32 = 10_000;
const SALT_BYTES: usize = 16;
const HASH_BYTES: usize = 32;
const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;
const SEALED_VERSION: u8 = 1;
/// Binds the key file's contents to this use (DPAPI's entropy on Windows).
const KEY_PURPOSE: &[u8] = b"NeuroWatch two-step sign-in key v1";
const AAD_PREFIX: &[u8] = b"neurowatch two-step v1\0";

/// A user's two-step sign-in, as stored in the configuration.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwoStep {
    pub secret: SealedSecret,
    /// The last time step accepted (replay guard).
    #[serde(default)]
    pub last_step: u64,
    /// Hashes of the unused recovery codes.
    #[serde(default)]
    pub recovery: Vec<RecoveryHash>,
}

impl fmt::Debug for TwoStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoStep")
            .field("recovery_codes_left", &self.recovery.len())
            .finish_non_exhaustive()
    }
}

/// The TOTP secret, encrypted (AES-256-GCM) under the key file's key.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedSecret {
    pub v: u8,
    /// Which key sealed it: hex of the first 8 bytes of SHA-256(key).
    pub key_id: String,
    pub nonce: String,
    pub data: String,
}

impl fmt::Debug for SealedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SealedSecret { .. }")
    }
}

/// One recovery code's salted hash.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryHash {
    pub salt: String,
    pub hash: String,
}

impl fmt::Debug for RecoveryHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryHash { .. }")
    }
}

/// The key that seals every user's secret on this recorder.
pub struct Key(Zeroizing<[u8; KEY_BYTES]>);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key { .. }")
    }
}

impl Key {
    fn id(&self) -> String {
        Sha256::digest(self.0.as_slice())
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// Why a sealed secret did not open.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    /// Sealed under another key (the key file was replaced or is not this
    /// recorder's).
    OtherKey,
    /// Damaged, or not sealed for this user.
    Damaged,
}

/// A code as typed, sorted by its form.
#[derive(Debug, PartialEq, Eq)]
pub enum Code {
    /// Six digits from an authenticator app.
    Totp(String),
    /// A recovery code (upper case, no dashes).
    Recovery(String),
    Invalid,
}

/// The key file of the configuration at `config_path`.
pub fn key_path(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("accounts")
        .join("two-step.key")
}

fn key_from(bytes: &[u8]) -> io::Result<Key> {
    let array: [u8; KEY_BYTES] = bytes
        .try_into()
        .map_err(|_| io::Error::other("the two-step sign-in key file is damaged"))?;
    Ok(Key(Zeroizing::new(array)))
}

/// The key, if its file is there and private.
pub fn load_key(path: &Path) -> io::Result<Key> {
    load_key_for(path, KEY_PURPOSE)
}

/// The key, created (owner-only) when there is none yet. An existing key is
/// never replaced.
pub fn load_or_create_key(path: &Path) -> io::Result<Key> {
    load_or_create_key_for(path, KEY_PURPOSE)
}

/// A key file of another use (`purpose`), e.g. the directory service
/// account's password key.
pub(crate) fn load_key_for(path: &Path, purpose: &[u8]) -> io::Result<Key> {
    let bytes = Zeroizing::new(nw_analytics_sdk::secrets::read(path, purpose)?);
    key_from(&bytes)
}

pub(crate) fn load_or_create_key_for(path: &Path, purpose: &[u8]) -> io::Result<Key> {
    match load_key_for(path, purpose) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let bytes = Zeroizing::new(
                random_bytes::<KEY_BYTES>()
                    .ok_or_else(|| io::Error::other("no random numbers from the system"))?,
            );
            match nw_analytics_sdk::secrets::write(path, purpose, bytes.as_slice(), false) {
                Ok(()) => key_from(bytes.as_slice()),
                // Another request created it first: use theirs.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    load_key_for(path, purpose)
                }
                Err(error) => Err(error),
            }
        }
        other => other,
    }
}

/// A new random secret.
pub fn new_secret() -> Option<Zeroizing<Vec<u8>>> {
    random_bytes::<SECRET_BYTES>().map(|bytes| Zeroizing::new(bytes.to_vec()))
}

/// The secret as authenticator apps take it typed in (base32, no padding).
pub fn secret_base32(secret: &[u8]) -> Zeroizing<String> {
    Zeroizing::new(base32::encode(
        base32::Alphabet::Rfc4648 { padding: false },
        secret,
    ))
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes)
}

fn unb64(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(text)
        .ok()
}

fn aad(username: &str) -> Vec<u8> {
    [AAD_PREFIX, username.to_ascii_lowercase().as_bytes()].concat()
}

/// `secret` encrypted for `username` under `key`.
pub fn seal(key: &Key, username: &str, secret: &[u8]) -> Option<SealedSecret> {
    seal_with(key, &aad(username), secret)
}

/// `secret` encrypted under `key`, bound to `aad` (what it is for).
pub(crate) fn seal_with(key: &Key, aad: &[u8], secret: &[u8]) -> Option<SealedSecret> {
    let cipher = Aes256Gcm::new_from_slice(key.0.as_slice()).ok()?;
    let nonce: [u8; NONCE_BYTES] = random_bytes()?;
    let data = cipher
        .encrypt(&Nonce::from(nonce), Payload { msg: secret, aad })
        .ok()?;
    Some(SealedSecret {
        v: SEALED_VERSION,
        key_id: key.id(),
        nonce: b64(&nonce),
        data: b64(&data),
    })
}

/// The secret sealed for `username`.
pub fn open(
    key: &Key,
    username: &str,
    sealed: &SealedSecret,
) -> Result<Zeroizing<Vec<u8>>, OpenError> {
    open_with(key, &aad(username), sealed)
}

/// The secret sealed under `key` for `aad`.
pub(crate) fn open_with(
    key: &Key,
    aad: &[u8],
    sealed: &SealedSecret,
) -> Result<Zeroizing<Vec<u8>>, OpenError> {
    if sealed.v != SEALED_VERSION {
        return Err(OpenError::Damaged);
    }
    if sealed.key_id != key.id() {
        return Err(OpenError::OtherKey);
    }
    let nonce: [u8; NONCE_BYTES] = unb64(&sealed.nonce)
        .and_then(|n| n.try_into().ok())
        .ok_or(OpenError::Damaged)?;
    let data = unb64(&sealed.data).ok_or(OpenError::Damaged)?;
    let cipher = Aes256Gcm::new_from_slice(key.0.as_slice()).map_err(|_| OpenError::Damaged)?;
    cipher
        .decrypt(&Nonce::from(nonce), Payload { msg: &data, aad })
        .map(Zeroizing::new)
        .map_err(|_| OpenError::Damaged)
}

/// The time step of the code `code` for `secret` at `now_secs`, if it is
/// valid (this step or one either side) and later than `last_step`.
pub fn match_step(secret: &[u8], code: &str, now_secs: u64, last_step: u64) -> Option<u64> {
    if code.len() != DIGITS || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let totp = totp_rs::TOTP::new(
        totp_rs::Algorithm::SHA1,
        DIGITS,
        0,
        STEP_SECS,
        secret.to_vec(),
    )
    .ok()?;
    let now = now_secs / STEP_SECS;
    let mut found = None;
    // Every candidate is checked, so the time taken does not say which matched.
    for step in [now.saturating_sub(1), now, now.saturating_add(1)] {
        let valid = totp.check(code, step.saturating_mul(STEP_SECS));
        if valid && step > last_step {
            found = Some(step);
        }
    }
    found
}

/// The address authenticator apps read from the QR code. User names are
/// letters, digits and `. _ -` ([`super::valid_username`]), so nothing in it
/// needs escaping.
pub fn otpauth_uri(username: &str, secret_base32: &str) -> String {
    format!(
        "otpauth://totp/{ISSUER}:{username}?secret={secret_base32}&issuer={ISSUER}\
         &algorithm=SHA1&digits={DIGITS}&period={STEP_SECS}"
    )
}

/// The QR code of `uri` as an SVG picture (black on white).
pub fn qr_svg(uri: &str) -> Option<String> {
    use qrcode::render::svg;
    let code = qrcode::QrCode::with_error_correction_level(uri, qrcode::EcLevel::M).ok()?;
    Some(
        code.render::<svg::Color<'_>>()
            .min_dimensions(240, 240)
            .dark_color(svg::Color("#000000"))
            .light_color(svg::Color("#ffffff"))
            .build(),
    )
}

fn recovery_hash(code: &str, salt: &[u8]) -> [u8; HASH_BYTES] {
    let mut out = [0u8; HASH_BYTES];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(RECOVERY_ITERATIONS).unwrap_or(NonZeroU32::MIN),
        salt,
        code.as_bytes(),
        &mut out,
    );
    out
}

/// Ten new recovery codes to show (`ABCD-EFGH-JKLM-NPQR`) and their hashes
/// to store. Slow: call off the async workers.
pub fn new_recovery_codes() -> Option<(Vec<String>, Vec<RecoveryHash>)> {
    let mut shown = Vec::with_capacity(RECOVERY_CODES);
    let mut stored = Vec::with_capacity(RECOVERY_CODES);
    for _ in 0..RECOVERY_CODES {
        let bytes: [u8; RECOVERY_BYTES] = random_bytes()?;
        let code = base32::encode(base32::Alphabet::Rfc4648 { padding: false }, &bytes);
        let salt: [u8; SALT_BYTES] = random_bytes()?;
        stored.push(RecoveryHash {
            salt: b64(&salt),
            hash: b64(&recovery_hash(&code, &salt)),
        });
        let groups: Vec<String> = code
            .as_bytes()
            .chunks(4)
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .collect();
        shown.push(groups.join("-"));
    }
    Some((shown, stored))
}

/// Which stored hash `code` (normalised by [`classify`]) matches. Checks
/// every hash in constant time, whatever matched. Slow: call off the async
/// workers.
pub fn match_recovery(code: &str, hashes: &[RecoveryHash]) -> Option<usize> {
    let mut found = None;
    for (index, stored) in hashes.iter().enumerate() {
        let (Some(salt), Some(hash)) = (unb64(&stored.salt), unb64(&stored.hash)) else {
            continue;
        };
        let matches = ring::pbkdf2::verify(
            ring::pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(RECOVERY_ITERATIONS).unwrap_or(NonZeroU32::MIN),
            &salt,
            code.as_bytes(),
            &hash,
        )
        .is_ok();
        if matches && found.is_none() {
            found = Some(index);
        }
    }
    found
}

/// What kind of code was typed. Spaces and dashes are ignored, and letters
/// may be in either case.
pub fn classify(typed: &str) -> Code {
    if typed.len() > 64 {
        return Code::Invalid;
    }
    let code: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if code.len() == DIGITS && code.bytes().all(|b| b.is_ascii_digit()) {
        Code::Totp(code)
    } else if code.len() == RECOVERY_CHARS
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
    {
        Code::Recovery(code)
    } else {
        Code::Invalid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rfc_totp(digits: usize) -> totp_rs::TOTP {
        totp_rs::TOTP::new(
            totp_rs::Algorithm::SHA1,
            digits,
            0,
            STEP_SECS,
            b"12345678901234567890".to_vec(),
        )
        .unwrap()
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-two-step-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rfc6238_sha1_vectors_match() {
        // RFC 6238, Appendix B (SHA-1 rows).
        let totp = rfc_totp(8);
        for (time, code) in [
            (59, "94287082"),
            (1_111_111_109, "07081804"),
            (1_111_111_111, "14050471"),
            (1_234_567_890, "89005924"),
            (2_000_000_000, "69279037"),
            (20_000_000_000, "65353130"),
        ] {
            assert_eq!(totp.generate(time), code, "T = {time}");
        }
    }

    #[test]
    fn six_digit_codes_accept_one_step_either_side_only() {
        let secret = b"12345678901234567890";
        let totp = rfc_totp(6);
        for time in [1_111_111_111_u64, 1_234_567_890, 2_000_000_000] {
            let code = totp.generate(time);
            let step = time / STEP_SECS;
            // The last six digits of the RFC's eight-digit code.
            assert_eq!(code, rfc_totp(8).generate(time)[2..]);
            assert_eq!(match_step(secret, &code, time, 0), Some(step));
            assert_eq!(match_step(secret, &code, time + 30, 0), Some(step));
            assert_eq!(match_step(secret, &code, time - 30, 0), Some(step));
            assert_eq!(match_step(secret, &code, time + 60, 0), None);
            assert_eq!(match_step(secret, &code, time - 60, 0), None);
            // A step at or before the last one used is refused.
            assert_eq!(match_step(secret, &code, time, step), None);
            assert_eq!(match_step(secret, &code, time, step - 1), Some(step));
            assert_eq!(match_step(secret, &code[1..], time, 0), None, "5 digits");
            assert_eq!(
                match_step(secret, &format!("{code}0"), time, 0),
                None,
                "7 digits"
            );
            assert_eq!(match_step(secret, "12345a", time, 0), None);
        }
        // Near the epoch the window does not underflow.
        let code = totp.generate(0);
        assert_eq!(match_step(secret, &code, 0, 0), None, "step 0 is never > 0");
        assert_eq!(match_step(secret, &totp.generate(30), 0, 0), Some(1));
    }

    #[test]
    fn otpauth_uri_names_neurowatch_and_the_user() {
        assert_eq!(
            otpauth_uri("ann.lee", "JBSWY3DPEHPK3PXP"),
            "otpauth://totp/NeuroWatch:ann.lee?secret=JBSWY3DPEHPK3PXP&issuer=NeuroWatch\
             &algorithm=SHA1&digits=6&period=30"
        );
        let svg = qr_svg(&otpauth_uri("ann", "JBSWY3DPEHPK3PXP")).unwrap();
        assert!(svg.starts_with("<?xml") && svg.contains("<svg") && svg.contains("#000000"));
    }

    #[test]
    fn secrets_are_160_bit_and_sealed_to_one_user() {
        let dir = temp_dir();
        let key = load_or_create_key(&dir.join("accounts").join("two-step.key")).unwrap();
        let secret = new_secret().unwrap();
        assert_eq!(secret.len(), 20);
        assert_ne!(*secret, *new_secret().unwrap());
        assert_eq!(secret_base32(&secret).len(), 32);
        let sealed = seal(&key, "Ann", &secret).unwrap();
        assert_eq!(
            *open(&key, "ann", &sealed).unwrap(),
            *secret,
            "names are case-insensitive"
        );
        assert_eq!(open(&key, "bob", &sealed), Err(OpenError::Damaged));
        let mut tampered = sealed.clone();
        tampered.data = b64(&[0_u8; 36]);
        assert_eq!(open(&key, "ann", &tampered), Err(OpenError::Damaged));
        let other = Key(Zeroizing::new([9_u8; 32]));
        assert_eq!(open(&other, "ann", &sealed), Err(OpenError::OtherKey));
        let mut forged = sealed.clone();
        forged.key_id = other.id();
        assert_eq!(open(&other, "ann", &forged), Err(OpenError::Damaged));
        let text = serde_json::to_string(&sealed).unwrap();
        assert!(!text.contains(secret_base32(&secret).as_str()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_key_file_is_owner_only_and_created_once() {
        let dir = temp_dir();
        let path = key_path(&dir.join("config.json"));
        assert_eq!(path, dir.join("accounts").join("two-step.key"));
        assert_eq!(
            load_key(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "nothing is created until the first use"
        );
        let first = load_or_create_key(&path).unwrap();
        let again = load_or_create_key(&path).unwrap();
        assert_eq!(first.id(), again.id(), "an existing key is kept");
        assert_eq!(load_key(&path).unwrap().id(), first.id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&dir.join("accounts")), 0o700);
            // A key others can read is refused, not used.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_key(&path).is_err());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn debug_output_hides_the_secret() {
        let key = Key(Zeroizing::new([1_u8; 32]));
        let sealed = seal(&key, "ann", &[7_u8; 20]).unwrap();
        let (_, recovery) = new_recovery_codes().unwrap();
        let two_step = TwoStep {
            secret: sealed.clone(),
            last_step: 5,
            recovery: recovery.clone(),
        };
        let shown = format!("{two_step:?} {sealed:?} {:?} {key:?}", recovery[0]);
        for hidden in [
            &sealed.data,
            &sealed.nonce,
            &recovery[0].hash,
            &recovery[0].salt,
        ] {
            assert!(!shown.contains(hidden.as_str()), "{shown}");
        }
        assert!(shown.contains("recovery_codes_left: 10"));
    }

    #[test]
    fn recovery_codes_are_ten_80_bit_salted_hashes() {
        let (codes, hashes) = new_recovery_codes().unwrap();
        assert_eq!((codes.len(), hashes.len()), (10, 10));
        let salts: std::collections::HashSet<_> = hashes.iter().map(|h| &h.salt).collect();
        assert_eq!(salts.len(), 10, "a salt each");
        let unique: std::collections::HashSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), 10);
        let stored = serde_json::to_string(&hashes).unwrap();
        for (index, code) in codes.iter().enumerate() {
            assert_eq!(code.len(), 19, "{code}");
            assert_eq!(code.matches('-').count(), 3);
            let Code::Recovery(plain) = classify(code) else {
                panic!("{code} is not a recovery code");
            };
            assert_eq!(plain.len(), 16, "16 base32 characters: 80 bits");
            assert!(!stored.contains(&plain));
            assert_eq!(match_recovery(&plain, &hashes), Some(index));
            assert_eq!(
                classify(&code.to_lowercase().replace('-', " ")),
                Code::Recovery(plain)
            );
        }
        assert_eq!(match_recovery("AAAAAAAAAAAAAAAA", &hashes), None);
    }

    #[test]
    fn codes_are_sorted_by_form() {
        assert_eq!(classify(" 123 456 "), Code::Totp("123456".into()));
        assert_eq!(classify("123-456"), Code::Totp("123456".into()));
        assert_eq!(classify("12345"), Code::Invalid);
        assert_eq!(classify("1234567"), Code::Invalid);
        assert_eq!(
            classify("ABCD-EFGH-JKLM-NPQ1"),
            Code::Invalid,
            "1 is not base32"
        );
        assert_eq!(classify(&"A".repeat(100)), Code::Invalid);
        assert_eq!(classify(""), Code::Invalid);
    }
}
