//! Transparency log (Rekor) entries: that the entry records this signature,
//! the log's signed entry timestamp, and the inclusion proof up to a signed
//! checkpoint. Rekor v1 (`hashedrekord` 0.0.1) and Rekor v2 (0.0.2) entries.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::Deserialize;

use crate::bundle::{InclusionProof, LogEntry, Version};
use crate::crypto::{hex, sha256, HashAlg, PublicKey, SigAlg};
use crate::trust_root::{TrustRoot, Validity};
use crate::x509::pem_to_der;
use crate::VerifyError;

fn log_error(message: impl Into<String>) -> VerifyError {
    VerifyError::TransparencyLog(message.into())
}

/// What the bundle signs, for comparing with the log entry.
pub(crate) struct Signed<'a> {
    pub digest: &'a [u8; 32],
    pub signature: &'a [u8],
    pub certificate: &'a [u8],
}

/// What a verified entry tells about time.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Verified {
    /// The time the log recorded the entry, when its signed entry timestamp
    /// vouches for it.
    pub integrated_time: Option<i64>,
    /// When the log's key may be used.
    pub log_valid: Validity,
}

// hashedrekord 0.0.1 (Rekor v1).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RekordV1 {
    api_version: String,
    kind: String,
    spec: RekordV1Spec,
}

#[derive(Deserialize)]
struct RekordV1Spec {
    data: RekordV1Data,
    signature: RekordV1Signature,
}

#[derive(Deserialize)]
struct RekordV1Data {
    hash: RekordV1Hash,
}

#[derive(Deserialize)]
struct RekordV1Hash {
    algorithm: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RekordV1Signature {
    content: String,
    public_key: RekordV1Key,
}

#[derive(Deserialize)]
struct RekordV1Key {
    content: String,
}

// hashedrekord 0.0.2 (Rekor v2).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RekordV2 {
    api_version: String,
    kind: String,
    spec: RekordV2Spec,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RekordV2Spec {
    hashed_rekord_v002: RekordV2Body,
}

#[derive(Deserialize)]
struct RekordV2Body {
    data: RekordV2Data,
    signature: RekordV2Signature,
}

#[derive(Deserialize)]
struct RekordV2Data {
    algorithm: String,
    digest: String,
}

#[derive(Deserialize)]
struct RekordV2Signature {
    content: String,
    verifier: RekordV2Verifier,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RekordV2Verifier {
    x509_certificate: RekordV2Certificate,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RekordV2Certificate {
    raw_bytes: String,
}

fn b64(field: &str, text: &str) -> Result<Vec<u8>, VerifyError> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| log_error(format!("{field} in the log entry is not base64")))
}

/// Checks that the entry's body records exactly this signature.
fn check_body(entry: &LogEntry, signed: &Signed<'_>) -> Result<(), VerifyError> {
    let mismatch = |what: &str| log_error(format!("the log entry records another {what}"));
    match (entry.kind.as_str(), entry.version.as_str()) {
        ("hashedrekord", "0.0.1") => {
            let body: RekordV1 = serde_json::from_slice(&entry.body)
                .map_err(|e| log_error(format!("unreadable log entry: {e}")))?;
            if body.api_version != "0.0.1" || body.kind != "hashedrekord" {
                return Err(log_error("the entry's kind does not match its body"));
            }
            if body.spec.data.hash.algorithm != "sha256"
                || body.spec.data.hash.value != hex(signed.digest)
            {
                return Err(mismatch("file"));
            }
            if b64("the signature", &body.spec.signature.content)? != signed.signature {
                return Err(mismatch("signature"));
            }
            let pem = b64("the certificate", &body.spec.signature.public_key.content)?;
            let cert = std::str::from_utf8(&pem)
                .ok()
                .and_then(pem_to_der)
                .ok_or_else(|| log_error("the log entry's certificate is unreadable"))?;
            if cert != signed.certificate {
                return Err(mismatch("certificate"));
            }
            Ok(())
        }
        ("hashedrekord", "0.0.2") => {
            let body: RekordV2 = serde_json::from_slice(&entry.body)
                .map_err(|e| log_error(format!("unreadable log entry: {e}")))?;
            if body.api_version != "0.0.2" || body.kind != "hashedrekord" {
                return Err(log_error("the entry's kind does not match its body"));
            }
            let spec = body.spec.hashed_rekord_v002;
            if spec.data.algorithm != "SHA2_256"
                || b64("the digest", &spec.data.digest)? != signed.digest
            {
                return Err(mismatch("file"));
            }
            if b64("the signature", &spec.signature.content)? != signed.signature {
                return Err(mismatch("signature"));
            }
            let cert = b64(
                "the certificate",
                &spec.signature.verifier.x509_certificate.raw_bytes,
            )?;
            if cert != signed.certificate {
                return Err(mismatch("certificate"));
            }
            Ok(())
        }
        (kind, version) => Err(log_error(format!(
            "unsupported log entry kind {kind} {version}"
        ))),
    }
}

/// How a log signs: ECDSA keys over SHA-256, Ed25519 over the message.
fn log_alg(key: &PublicKey) -> SigAlg {
    match key {
        PublicKey::Ed25519(_) => SigAlg::Ed25519,
        _ => SigAlg::Ecdsa(HashAlg::Sha256),
    }
}

/// Rekor's signed entry timestamp signs this canonical JSON.
fn signed_entry_payload(entry: &LogEntry) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(&entry.body);
    format!(
        r#"{{"body":"{body}","integratedTime":{},"logID":"{}","logIndex":{}}}"#,
        entry.integrated_time,
        hex(&entry.log_id),
        entry.log_index
    )
}

/// RFC 6962 / RFC 9162 inclusion proof check.
pub(crate) fn verify_inclusion(
    index: u64,
    size: u64,
    leaf: [u8; 32],
    proof: &[Vec<u8>],
    root: &[u8],
) -> bool {
    if index >= size {
        return false;
    }
    let node = |left: &[u8], right: &[u8]| {
        let mut data = Vec::with_capacity(65);
        data.push(1u8);
        data.extend_from_slice(left);
        data.extend_from_slice(right);
        sha256(&data)
    };
    let mut fnum = index;
    let mut snum = size - 1;
    let mut hash = leaf;
    for sibling in proof {
        if sibling.len() != 32 || snum == 0 {
            return false;
        }
        if fnum & 1 == 1 || fnum == snum {
            hash = node(sibling, &hash);
            if fnum & 1 == 0 {
                while fnum & 1 == 0 && fnum != 0 {
                    fnum >>= 1;
                    snum >>= 1;
                }
            }
        } else {
            hash = node(&hash, sibling);
        }
        fnum >>= 1;
        snum >>= 1;
    }
    snum == 0 && hash.as_slice() == root
}

/// Checks a signed-note checkpoint: a signature by `key` over its text, and
/// that it names the proof's tree size and root hash.
pub(crate) fn verify_checkpoint(
    envelope: &str,
    key: &PublicKey,
    proof: &InclusionProof,
) -> Result<(), VerifyError> {
    let (text, signatures) = envelope
        .split_once("\n\n")
        .ok_or_else(|| log_error("the checkpoint is not a signed note"))?;
    let signed_text = format!("{text}\n");
    let mut lines = text.split('\n');
    let origin = lines.next().unwrap_or_default();
    let size = lines.next().and_then(|line| line.parse::<u64>().ok());
    let root = lines.next().and_then(|line| STANDARD.decode(line).ok());
    let consistent = !origin.is_empty()
        && size == Some(proof.tree_size)
        && root.as_deref() == Some(proof.root_hash.as_slice());
    if !consistent {
        return Err(log_error(
            "the checkpoint does not match the inclusion proof",
        ));
    }
    let alg = log_alg(key);
    // Signature lines: "— <name> <base64 of a 4-byte key hint and the signature>".
    let signed = signatures.lines().any(|line| {
        let Some(rest) = line.strip_prefix("\u{2014} ") else {
            return false;
        };
        let Some((_name, encoded)) = rest.rsplit_once(' ') else {
            return false;
        };
        let Ok(bytes) = STANDARD.decode(encoded) else {
            return false;
        };
        bytes
            .get(4..)
            .is_some_and(|signature| key.verify(alg, signed_text.as_bytes(), signature))
    });
    if signed {
        Ok(())
    } else {
        Err(log_error("the checkpoint is not signed by the log"))
    }
}

/// Verifies one log entry against the trust root.
pub(crate) fn verify_entry(
    entry: &LogEntry,
    signed: &Signed<'_>,
    root: &TrustRoot,
    version: Version,
) -> Result<Verified, VerifyError> {
    let log = root
        .log(&entry.log_id)
        .ok_or_else(|| log_error("the entry is from a log the trust root does not know"))?;
    check_body(entry, signed)?;

    let integrated_time = match &entry.signed_entry_timestamp {
        Some(set) => {
            let payload = signed_entry_payload(entry);
            if !log.key.verify(log_alg(&log.key), payload.as_bytes(), set) {
                return Err(log_error(format!(
                    "the signed entry timestamp is not from {}",
                    log.base_url
                )));
            }
            Some(entry.integrated_time)
        }
        None if version == Version::V01 => {
            return Err(log_error("no signed entry timestamp"));
        }
        None => None,
    };

    match &entry.proof {
        Some(proof) => {
            let mut leaf_input = Vec::with_capacity(entry.body.len() + 1);
            leaf_input.push(0u8);
            leaf_input.extend_from_slice(&entry.body);
            if !verify_inclusion(
                proof.log_index,
                proof.tree_size,
                sha256(&leaf_input),
                &proof.hashes,
                &proof.root_hash,
            ) {
                return Err(log_error("the inclusion proof does not hold"));
            }
            let checkpoint = proof
                .checkpoint
                .as_deref()
                .ok_or_else(|| log_error("the inclusion proof has no checkpoint"))?;
            verify_checkpoint(checkpoint, &log.key, proof)?;
        }
        None if version >= Version::V02 => {
            return Err(log_error("no inclusion proof"));
        }
        None => {}
    }

    Ok(Verified {
        integrated_time,
        log_valid: log.valid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(data: &[u8]) -> [u8; 32] {
        let mut input = vec![0u8];
        input.extend_from_slice(data);
        sha256(&input)
    }

    fn node(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
        let mut input = vec![1u8];
        input.extend_from_slice(left);
        input.extend_from_slice(right);
        sha256(&input)
    }

    #[test]
    fn inclusion_proofs_in_small_trees() {
        let leaves: Vec<[u8; 32]> = (0u8..5).map(|i| leaf(&[i])).collect();
        let ab = node(&leaves[0], &leaves[1]);
        let cd = node(&leaves[2], &leaves[3]);
        let abcd = node(&ab, &cd);
        let root5 = node(&abcd, &leaves[4]);
        let root3 = node(&ab, &leaves[2]);

        assert!(verify_inclusion(0, 1, leaves[0], &[], &leaves[0]));
        assert!(verify_inclusion(2, 3, leaves[2], &[ab.to_vec()], &root3));
        assert!(verify_inclusion(
            1,
            3,
            leaves[1],
            &[leaves[0].to_vec(), leaves[2].to_vec()],
            &root3
        ));
        assert!(verify_inclusion(4, 5, leaves[4], &[abcd.to_vec()], &root5));
        assert!(verify_inclusion(
            2,
            5,
            leaves[2],
            &[leaves[3].to_vec(), ab.to_vec(), leaves[4].to_vec()],
            &root5
        ));

        // Wrong index, size, leaf, proof or root.
        assert!(!verify_inclusion(
            3,
            5,
            leaves[2],
            &[leaves[3].to_vec(), ab.to_vec(), leaves[4].to_vec()],
            &root5
        ));
        assert!(!verify_inclusion(2, 4, leaves[2], &[ab.to_vec()], &root3));
        assert!(!verify_inclusion(2, 3, leaves[1], &[ab.to_vec()], &root3));
        assert!(!verify_inclusion(2, 3, leaves[2], &[cd.to_vec()], &root3));
        assert!(!verify_inclusion(
            2,
            3,
            leaves[2],
            &[ab.to_vec(), ab.to_vec()],
            &root3
        ));
        assert!(!verify_inclusion(2, 3, leaves[2], &[], &root3));
        assert!(!verify_inclusion(
            2,
            3,
            leaves[2],
            &[ab[..31].to_vec()],
            &root3
        ));
        assert!(!verify_inclusion(5, 5, leaves[4], &[abcd.to_vec()], &root5));
        assert!(!verify_inclusion(0, 0, leaves[0], &[], &leaves[0]));
    }
}
