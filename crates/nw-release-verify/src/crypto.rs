//! Public keys and signature checks: ECDSA P-256 and P-384, and Ed25519.

use p256::ecdsa::signature::hazmat::PrehashVerifier;
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::der::{self, oid, tag, DerError, DerResult};

/// A digest algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HashAlg {
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlg {
    pub fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => Sha256::digest(data).to_vec(),
            Self::Sha384 => Sha384::digest(data).to_vec(),
            Self::Sha512 => Sha512::digest(data).to_vec(),
        }
    }

    fn from_oid(value: &[u8]) -> Option<Self> {
        match value {
            oid::SHA256 => Some(Self::Sha256),
            oid::SHA384 => Some(Self::Sha384),
            oid::SHA512 => Some(Self::Sha512),
            _ => None,
        }
    }

    /// A digest `AlgorithmIdentifier` (parameters absent or NULL).
    pub fn from_algorithm_identifier(alg: &der::Tlv<'_>) -> DerResult<Self> {
        let mut reader = alg.reader();
        let id = reader.read(tag::OID)?;
        reader.optional(tag::NULL)?;
        reader.finish()?;
        Self::from_oid(id.value).ok_or(DerError("unsupported digest algorithm"))
    }
}

/// SHA-256 of `data`.
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// How a signature was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SigAlg {
    /// ECDSA over the digest, with a DER-encoded signature.
    Ecdsa(HashAlg),
    /// Ed25519 over the message itself.
    Ed25519,
}

impl SigAlg {
    /// A signature `AlgorithmIdentifier` as certificates and CMS use them.
    /// `id-ecPublicKey` (which some timestamp authorities write) means ECDSA
    /// with `digest`, the digest named next to it.
    pub fn from_algorithm_identifier(
        alg: &der::Tlv<'_>,
        digest: Option<HashAlg>,
    ) -> DerResult<Self> {
        let mut reader = alg.reader();
        let id = reader.read(tag::OID)?;
        let found = match id.value {
            oid::ECDSA_WITH_SHA256 => Self::Ecdsa(HashAlg::Sha256),
            oid::ECDSA_WITH_SHA384 => Self::Ecdsa(HashAlg::Sha384),
            oid::ECDSA_WITH_SHA512 => Self::Ecdsa(HashAlg::Sha512),
            oid::ED25519 => Self::Ed25519,
            oid::EC_PUBLIC_KEY => match digest {
                Some(hash) => {
                    // Its parameters, if any, name a curve; the key decides.
                    reader.optional(tag::OID)?;
                    Self::Ecdsa(hash)
                }
                None => return Err(DerError("unsupported signature algorithm")),
            },
            _ => return Err(DerError("unsupported signature algorithm")),
        };
        reader.finish()?;
        Ok(found)
    }
}

/// A public key this crate can verify with.
#[derive(Debug, Clone)]
pub(crate) enum PublicKey {
    P256(p256::ecdsa::VerifyingKey),
    P384(p384::ecdsa::VerifyingKey),
    Ed25519(ed25519_dalek::VerifyingKey),
}

impl PublicKey {
    /// A DER `SubjectPublicKeyInfo`.
    pub fn from_spki(spki: &[u8]) -> DerResult<Self> {
        let spki = der::single(spki, tag::SEQUENCE)?;
        let mut reader = spki.reader();
        let alg = reader.read(tag::SEQUENCE)?;
        let bits = reader.read(tag::BIT_STRING)?;
        reader.finish()?;
        let key = bits.bit_string()?;

        let mut alg = alg.reader();
        let id = alg.read(tag::OID)?;
        match id.value {
            oid::EC_PUBLIC_KEY => {
                let curve = alg.read(tag::OID)?;
                alg.finish()?;
                match curve.value {
                    oid::PRIME256V1 => p256::ecdsa::VerifyingKey::from_sec1_bytes(key)
                        .map(Self::P256)
                        .map_err(|_| DerError("invalid P-256 key")),
                    oid::SECP384R1 => p384::ecdsa::VerifyingKey::from_sec1_bytes(key)
                        .map(Self::P384)
                        .map_err(|_| DerError("invalid P-384 key")),
                    _ => Err(DerError("unsupported elliptic curve")),
                }
            }
            oid::ED25519 => {
                alg.finish()?;
                let Ok(key) = <[u8; 32]>::try_from(key) else {
                    return Err(DerError("invalid Ed25519 key"));
                };
                ed25519_dalek::VerifyingKey::from_bytes(&key)
                    .map(Self::Ed25519)
                    .map_err(|_| DerError("invalid Ed25519 key"))
            }
            _ => Err(DerError("unsupported key algorithm")),
        }
    }

    /// Checks `signature` over `message`, made the way `alg` says.
    pub fn verify(&self, alg: SigAlg, message: &[u8], signature: &[u8]) -> bool {
        match (self, alg) {
            (Self::P256(key), SigAlg::Ecdsa(hash)) => {
                let Ok(signature) = p256::ecdsa::Signature::from_der(signature) else {
                    return false;
                };
                let digest = hash.digest(message);
                key.verify_prehash(&digest, &signature).is_ok()
            }
            (Self::P384(key), SigAlg::Ecdsa(hash)) => {
                let Ok(signature) = p384::ecdsa::Signature::from_der(signature) else {
                    return false;
                };
                let digest = hash.digest(message);
                key.verify_prehash(&digest, &signature).is_ok()
            }
            (Self::Ed25519(key), SigAlg::Ed25519) => {
                let Ok(bytes) = <[u8; 64]>::try_from(signature) else {
                    return false;
                };
                let signature = ed25519_dalek::Signature::from_bytes(&bytes);
                key.verify_strict(message, &signature).is_ok()
            }
            _ => false,
        }
    }

    /// The way this key signs a message on its own (Sigstore's key details):
    /// ECDSA P-256 with SHA-256, P-384 with SHA-384, or Ed25519.
    pub fn natural_alg(&self) -> SigAlg {
        match self {
            Self::P256(_) => SigAlg::Ecdsa(HashAlg::Sha256),
            Self::P384(_) => SigAlg::Ecdsa(HashAlg::Sha384),
            Self::Ed25519(_) => SigAlg::Ed25519,
        }
    }
}

/// Lowercase hexadecimal.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        for nibble in [b >> 4, b & 0x0f] {
            if let Some(&c) = DIGITS.get(usize::from(nibble)) {
                out.push(char::from(c));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Signer;

    fn p256_spki(key: &p256::ecdsa::VerifyingKey) -> Vec<u8> {
        let point = key.to_encoded_point(false);
        let mut spki = vec![
            0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
            0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
        ];
        spki.extend_from_slice(point.as_bytes());
        spki
    }

    #[test]
    fn ecdsa_p256_with_any_digest() {
        let signer = p256::ecdsa::SigningKey::from_bytes(&[7u8; 32].into()).unwrap();
        let key = PublicKey::from_spki(&p256_spki(signer.verifying_key())).unwrap();
        let signature: p256::ecdsa::Signature = signer.sign(b"message");
        let der = signature.to_der();
        assert!(key.verify(key.natural_alg(), b"message", der.as_bytes()));
        assert!(!key.verify(key.natural_alg(), b"other", der.as_bytes()));
        assert!(!key.verify(SigAlg::Ecdsa(HashAlg::Sha384), b"message", der.as_bytes()));
        assert!(!key.verify(SigAlg::Ed25519, b"message", der.as_bytes()));
        assert!(!key.verify(key.natural_alg(), b"message", b"not der"));
    }

    #[test]
    fn ed25519_keys() {
        let signer = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let mut spki = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        spki.extend_from_slice(signer.verifying_key().as_bytes());
        let key = PublicKey::from_spki(&spki).unwrap();
        assert_eq!(key.natural_alg(), SigAlg::Ed25519);
        let signature = ed25519_dalek::Signer::sign(&signer, b"note").to_bytes();
        assert!(key.verify(SigAlg::Ed25519, b"note", &signature));
        assert!(!key.verify(SigAlg::Ed25519, b"other", &signature));
        assert!(!key.verify(SigAlg::Ed25519, b"note", &signature[..63]));
    }

    #[test]
    fn refuses_unknown_keys() {
        // An RSA key's algorithm identifier.
        let rsa = [
            0x30, 0x12, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01,
            0x01, 0x05, 0x00, 0x03, 0x01, 0x00,
        ];
        assert!(PublicKey::from_spki(&rsa).is_err());
        assert!(PublicKey::from_spki(&[]).is_err());
    }

    #[test]
    fn hex_is_lowercase() {
        assert_eq!(hex(&[0x00, 0xab, 0x7f]), "00ab7f");
    }
}
