//! Signed license tokens: `NW1-<base64url(payload)>.<base64url(signature)>`.
//!
//! The payload is UTF-8 JSON:
//!
//! ```json
//! { "v": 1, "kid": "k1", "license_id": "...", "tier": 32, "max_cameras": 32,
//!   "machine_id": "...", "activation_id": "...", "serial": 1,
//!   "issued_at": "...", "mode": "online" }
//! ```
//!
//! The signature is Ed25519 over the payload bytes exactly as encoded in the
//! token (the decoded base64url, not re-serialized JSON), made with the key
//! the payload's `kid` names. Base64url is read with or without padding.
//!
//! The recorder carries the license service's public keys: [`CURRENT_KID`]
//! and, during a key rotation, [`NEXT_KID`] too. A token signed with any
//! other `kid` is refused.

use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

use super::machine_id::MachineId;

/// Prefix of a token (format version 1).
pub const TOKEN_PREFIX: &str = "NW1-";

/// The only payload schema version understood.
pub const SCHEMA_VERSION: u32 = 1;

/// The paid tiers: the most cameras each runs.
pub const PAID_TIERS: [u32; 5] = [32, 64, 96, 128, 256];

/// The key id of the current license signing key.
pub const CURRENT_KID: &str = "k1";

/// The key id of the next license signing key, embedded ahead of a rotation.
pub const NEXT_KID: &str = "k2";

/// PLACEHOLDER public key for [`CURRENT_KID`] (`k1`).
///
/// Its private half was discarded when it was made, so no token verifies
/// against it. Replace these bytes with the 32-byte Ed25519 public key of the
/// production `NEUROWATCH_LICENSE_SIGNING_KEY` before licenses are issued.
pub const K1_PUBLIC_KEY: [u8; 32] = [
    0x2c, 0x57, 0x75, 0x49, 0xd2, 0x4a, 0x2a, 0x3f, 0x15, 0x5a, 0x0e, 0xf7, 0xa0, 0x3c, 0xba, 0x34,
    0x07, 0x94, 0xbf, 0x62, 0xb4, 0xd1, 0x18, 0xda, 0x4d, 0x05, 0xd7, 0xc2, 0xd6, 0x3a, 0x8e, 0x98,
];

/// Public key for [`NEXT_KID`] (`k2`): `None` until a rotation is prepared.
pub const K2_PUBLIC_KEY: Option<[u8; 32]> = None;

/// Longest token accepted (a payload is a few hundred bytes).
pub const MAX_TOKEN_LEN: usize = 8 * 1024;

/// The signed contents of a license.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicensePayload {
    pub v: u32,
    pub kid: String,
    pub license_id: String,
    pub tier: u32,
    pub max_cameras: u32,
    pub machine_id: String,
    pub activation_id: String,
    pub serial: u64,
    pub issued_at: String,
    pub mode: Mode,
}

/// How a license was activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Online,
    Offline,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Online => "online",
            Mode::Offline => "offline",
        }
    }
}

/// A token whose signature and contents were checked for this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedLicense {
    /// The token as given (trimmed), to store and to show as proof.
    pub token: String,
    pub payload: LicensePayload,
}

impl VerifiedLicense {
    /// The most cameras this license runs.
    pub fn camera_limit(&self) -> usize {
        usize::try_from(self.payload.max_cameras).unwrap_or(usize::MAX)
    }
}

/// Why a token was refused. The texts are shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    #[error("This is not a NeuroWatch license (it should start with \"NW1-\").")]
    Format,
    #[error("The license is damaged: {0}.")]
    Damaged(String),
    #[error("The license was signed with a key this version does not know (\"{0}\"). Update NeuroWatch, or ask for a new license.")]
    UnknownKey(String),
    #[error("The license signature is not valid.")]
    BadSignature,
    #[error("This license format (version {0}) is not supported by this version of NeuroWatch.")]
    Version(u32),
    #[error("The license names an unknown tier ({tier} tier, {max_cameras} cameras).")]
    Tier { tier: u32, max_cameras: u32 },
    #[error("This license belongs to another machine (machine ID {0}).")]
    OtherMachine(String),
}

/// The public keys a token may be signed with, by `kid`.
#[derive(Clone)]
pub struct Verifier {
    keys: Vec<(String, VerifyingKey)>,
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kids: Vec<&str> = self.keys.iter().map(|(kid, _)| kid.as_str()).collect();
        f.debug_struct("Verifier").field("kids", &kids).finish()
    }
}

impl Default for Verifier {
    fn default() -> Self {
        Self::embedded()
    }
}

impl Verifier {
    /// The keys built into this version: `k1`, and `k2` when it is set.
    pub fn embedded() -> Self {
        let mut keys = Vec::new();
        let embedded = [
            (CURRENT_KID, Some(K1_PUBLIC_KEY)),
            (NEXT_KID, K2_PUBLIC_KEY),
        ];
        for (kid, bytes) in embedded {
            let Some(bytes) = bytes else { continue };
            match VerifyingKey::from_bytes(&bytes) {
                Ok(key) => keys.push((kid.to_owned(), key)),
                Err(error) => {
                    tracing::warn!(kid, %error, "An embedded license key is not valid")
                }
            }
        }
        Self { keys }
    }

    /// Exactly the keys given (tests, and a future key list).
    pub fn with_keys(keys: impl IntoIterator<Item = (String, VerifyingKey)>) -> Self {
        Self {
            keys: keys.into_iter().collect(),
        }
    }

    fn key(&self, kid: &str) -> Option<&VerifyingKey> {
        self.keys
            .iter()
            .find(|(known, _)| known == kid)
            .map(|(_, key)| key)
    }

    /// Check `token` and that it was issued for `machine`.
    pub fn verify(&self, token: &str, machine: &MachineId) -> Result<VerifiedLicense, TokenError> {
        let token = token.trim();
        if token.len() > MAX_TOKEN_LEN {
            return Err(TokenError::Damaged("it is too long".into()));
        }
        let body = token.strip_prefix(TOKEN_PREFIX).ok_or(TokenError::Format)?;
        let (payload_b64, signature_b64) = body
            .split_once('.')
            .ok_or_else(|| TokenError::Damaged("its signature is missing".into()))?;
        let payload_bytes = decode(payload_b64)?;
        let signature_bytes = decode(signature_b64)?;
        // The key id first (unverified, only to pick the key); everything
        // else is read only once the signature holds.
        let kid = serde_json::from_slice::<serde_json::Value>(&payload_bytes)
            .map_err(|error| TokenError::Damaged(format!("its contents are not JSON ({error})")))?
            .get("kid")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| TokenError::Damaged("it names no signing key".into()))?;
        let key = self
            .key(&kid)
            .ok_or_else(|| TokenError::UnknownKey(kid.clone()))?;
        let signature =
            Signature::from_slice(&signature_bytes).map_err(|_| TokenError::BadSignature)?;
        key.verify_strict(&payload_bytes, &signature)
            .map_err(|_| TokenError::BadSignature)?;
        let payload: LicensePayload = serde_json::from_slice(&payload_bytes).map_err(|error| {
            TokenError::Damaged(format!("its contents are incomplete ({error})"))
        })?;
        if payload.v != SCHEMA_VERSION {
            return Err(TokenError::Version(payload.v));
        }
        if !PAID_TIERS.contains(&payload.tier) || payload.max_cameras != payload.tier {
            return Err(TokenError::Tier {
                tier: payload.tier,
                max_cameras: payload.max_cameras,
            });
        }
        if !machine.matches(&payload.machine_id) {
            return Err(TokenError::OtherMachine(payload.machine_id.clone()));
        }
        Ok(VerifiedLicense {
            token: token.to_owned(),
            payload,
        })
    }
}

fn decode(part: &str) -> Result<Vec<u8>, TokenError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part.trim_end_matches('='))
        .map_err(|_| TokenError::Damaged("it is not valid base64url".into()))
}

/// Encode a token from `payload` bytes and their `signature` (the license
/// service's format; used by tests).
#[cfg(test)]
pub(crate) fn encode(payload: &[u8], signature: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{TOKEN_PREFIX}{}.{}",
        b64.encode(payload),
        b64.encode(signature)
    )
}

#[cfg(test)]
pub(crate) mod testing {
    //! Signing keys and tokens for tests.
    use super::*;
    use ed25519_dalek::{Signer as _, SigningKey};

    pub fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub fn verifier(keys: &[(&str, &SigningKey)]) -> Verifier {
        Verifier::with_keys(
            keys.iter()
                .map(|(kid, key)| ((*kid).to_owned(), key.verifying_key())),
        )
    }

    pub fn payload(machine: &MachineId, tier: u32) -> serde_json::Value {
        serde_json::json!({
            "v": 1,
            "kid": "k1",
            "license_id": "lic-test-1",
            "tier": tier,
            "max_cameras": tier,
            "machine_id": machine.display(),
            "activation_id": "act-test-1",
            "serial": 1,
            "issued_at": "2026-12-24T00:00:00Z",
            "mode": "offline",
        })
    }

    pub fn sign(key: &SigningKey, payload: &serde_json::Value) -> String {
        let bytes = serde_json::to_vec(payload).unwrap();
        encode(&bytes, &key.sign(&bytes).to_bytes())
    }

    pub fn token(key: &SigningKey, machine: &MachineId, tier: u32) -> String {
        sign(key, &payload(machine, tier))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use ed25519_dalek::Signer as _;

    fn machine() -> MachineId {
        super::super::machine_id::from_os_identifier("token-tests").unwrap()
    }

    #[test]
    fn a_valid_token_verifies_for_its_machine() {
        let key = signing_key(1);
        let verifier = verifier(&[("k1", &key)]);
        let token = token(&key, &machine(), 32);
        let license = verifier
            .verify(&format!("  {token}\n"), &machine())
            .unwrap();
        assert_eq!(license.payload.tier, 32);
        assert_eq!(license.camera_limit(), 32);
        assert_eq!(license.payload.license_id, "lic-test-1");
        assert_eq!(license.payload.mode, Mode::Offline);
        assert_eq!(license.token, token, "stored trimmed");
    }

    #[test]
    fn every_paid_tier_verifies_and_others_are_refused() {
        let key = signing_key(1);
        let verifier = verifier(&[("k1", &key)]);
        for tier in PAID_TIERS {
            let license = verifier.verify(&token(&key, &machine(), tier), &machine());
            assert_eq!(license.unwrap().camera_limit() as u32, tier);
        }
        for tier in [0, 16, 33, 100, 512] {
            assert!(matches!(
                verifier.verify(&token(&key, &machine(), tier), &machine()),
                Err(TokenError::Tier { .. })
            ));
        }
        let mut mismatched = payload(&machine(), 32);
        mismatched["max_cameras"] = 256.into();
        assert!(matches!(
            verifier.verify(&sign(&key, &mismatched), &machine()),
            Err(TokenError::Tier { .. })
        ));
    }

    #[test]
    fn a_tampered_payload_is_refused() {
        let key = signing_key(1);
        let verifier = verifier(&[("k1", &key)]);
        let token = token(&key, &machine(), 32);
        let (payload_b64, signature_b64) = token
            .strip_prefix(TOKEN_PREFIX)
            .unwrap()
            .split_once('.')
            .unwrap();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let mut payload: serde_json::Value =
            serde_json::from_slice(&b64.decode(payload_b64).unwrap()).unwrap();
        payload["tier"] = 256.into();
        payload["max_cameras"] = 256.into();
        let forged = format!(
            "{TOKEN_PREFIX}{}.{signature_b64}",
            b64.encode(serde_json::to_vec(&payload).unwrap())
        );
        assert_eq!(
            verifier.verify(&forged, &machine()),
            Err(TokenError::BadSignature)
        );
    }

    #[test]
    fn a_bad_signature_is_refused() {
        let key = signing_key(1);
        let other = signing_key(2);
        let verifier = verifier(&[("k1", &key)]);
        // Signed by a key that is not the license service's.
        assert_eq!(
            verifier.verify(&token(&other, &machine(), 32), &machine()),
            Err(TokenError::BadSignature)
        );
        // A signature of the wrong length, and none at all.
        let bytes = serde_json::to_vec(&payload(&machine(), 32)).unwrap();
        assert_eq!(
            verifier.verify(&encode(&bytes, &[0u8; 10]), &machine()),
            Err(TokenError::BadSignature)
        );
        assert!(matches!(
            verifier.verify("NW1-abc", &machine()),
            Err(TokenError::Damaged(_))
        ));
    }

    #[test]
    fn damaged_or_foreign_text_is_refused_without_panicking() {
        let verifier = verifier(&[("k1", &signing_key(1))]);
        for text in [
            "",
            "hello",
            "NW2-a.b",
            "NW1-",
            "NW1-.",
            "NW1-!!!.###",
            "NW1-e30.AAAA",
        ] {
            assert!(verifier.verify(text, &machine()).is_err(), "{text}");
        }
        let long = format!("NW1-{}", "A".repeat(MAX_TOKEN_LEN));
        assert!(matches!(
            verifier.verify(&long, &machine()),
            Err(TokenError::Damaged(_))
        ));
    }

    #[test]
    fn an_unknown_kid_is_refused() {
        let key = signing_key(1);
        let verifier = verifier(&[("k1", &key)]);
        let mut payload = payload(&machine(), 32);
        payload["kid"] = "k9".into();
        assert_eq!(
            verifier.verify(&sign(&key, &payload), &machine()),
            Err(TokenError::UnknownKey("k9".into()))
        );
    }

    #[test]
    fn during_a_key_rotation_tokens_of_both_keys_verify() {
        let k1 = signing_key(1);
        let k2 = signing_key(2);
        let verifier = verifier(&[("k1", &k1), ("k2", &k2)]);
        let old = token(&k1, &machine(), 64);
        let mut next = payload(&machine(), 128);
        next["kid"] = "k2".into();
        let new = sign(&k2, &next);
        assert_eq!(verifier.verify(&old, &machine()).unwrap().payload.tier, 64);
        assert_eq!(verifier.verify(&new, &machine()).unwrap().payload.tier, 128);
        // A token claiming k1 but signed with k2 does not verify.
        let mut confused = payload(&machine(), 32);
        confused["kid"] = "k1".into();
        assert_eq!(
            verifier.verify(&sign(&k2, &confused), &machine()),
            Err(TokenError::BadSignature)
        );
        // Once k1 is retired, its tokens are refused.
        let retired = super::testing::verifier(&[("k2", &k2)]);
        assert_eq!(
            retired.verify(&old, &machine()),
            Err(TokenError::UnknownKey("k1".into()))
        );
    }

    #[test]
    fn a_license_for_another_machine_is_refused() {
        let key = signing_key(1);
        let verifier = verifier(&[("k1", &key)]);
        let other = super::super::machine_id::from_os_identifier("another").unwrap();
        assert!(matches!(
            verifier.verify(&token(&key, &other, 32), &machine()),
            Err(TokenError::OtherMachine(_))
        ));
        // The machine ID may be written in any accepted form.
        let mut lower = payload(&machine(), 32);
        lower["machine_id"] = machine().canonical().to_lowercase().into();
        assert!(verifier.verify(&sign(&key, &lower), &machine()).is_ok());
    }

    #[test]
    fn another_schema_version_is_refused() {
        let key = signing_key(1);
        let verifier = verifier(&[("k1", &key)]);
        let mut payload = payload(&machine(), 32);
        payload["v"] = 2.into();
        assert_eq!(
            verifier.verify(&sign(&key, &payload), &machine()),
            Err(TokenError::Version(2))
        );
    }

    #[test]
    fn padded_base64_is_accepted() {
        let key = signing_key(1);
        let verifier = verifier(&[("k1", &key)]);
        let bytes = serde_json::to_vec(&payload(&machine(), 32)).unwrap();
        let signature = key.sign(&bytes).to_bytes();
        let b64 = base64::engine::general_purpose::URL_SAFE;
        let token = format!(
            "{TOKEN_PREFIX}{}.{}",
            b64.encode(&bytes),
            b64.encode(signature)
        );
        assert!(verifier.verify(&token, &machine()).is_ok());
    }

    #[test]
    fn the_embedded_placeholder_key_verifies_no_test_token() {
        let embedded = Verifier::embedded();
        assert!(embedded.key(CURRENT_KID).is_some(), "k1 is a valid key");
        assert_eq!(embedded.key(NEXT_KID).is_some(), K2_PUBLIC_KEY.is_some());
        let token = token(&signing_key(1), &machine(), 32);
        assert_eq!(
            embedded.verify(&token, &machine()),
            Err(TokenError::BadSignature)
        );
    }
}
