//! Offline verification of a release's `SHA256SUMS` signature.
//!
//! A release signed keylessly with Sigstore publishes `SHA256SUMS` and, beside
//! it, `SHA256SUMS.sigstore.json`: a Sigstore bundle with the signature, the
//! short-lived Fulcio certificate of the GitHub Actions workflow that signed,
//! the Rekor transparency log entry and, often, an RFC 3161 timestamp.
//! [`verify_sums`] checks all of it against a pinned trust root, with no
//! network access, and returns the list of checksums only when the signature
//! was made by the expected repository's release workflow for the expected
//! tag.
//!
//! ```no_run
//! use nw_release_verify::{verify_sums, ReleaseIdentity, TrustRoot};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let sums = std::fs::read("SHA256SUMS")?;
//! let bundle = std::fs::read("SHA256SUMS.sigstore.json")?;
//! let identity = ReleaseIdentity::release("owner/repository", "v1.2.3")?;
//! let signed = verify_sums(&sums, &bundle, &identity, &TrustRoot::embedded()?)?;
//! let digest = signed.digest("asset.tar.gz");
//! # let _ = digest;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod bundle;
mod crypto;
mod der;
mod identity;
mod rekor;
mod sums;
mod time;
mod trust_root;
mod tsa;
mod x509;

pub use bundle::BUNDLE_LIMIT;
pub use identity::{ReleaseIdentity, DEFAULT_WORKFLOW, GITHUB_ACTIONS_ISSUER};
pub use sums::{SignedSums, SUMS_LIMIT};
pub use trust_root::TrustRoot;

use bundle::Bundle;
use crypto::sha256;
use der::oid;
use x509::{chains_to, Certificate};

/// Why a release's checksum list was not accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum VerifyError {
    /// The repository, workflow or tag asked for is not well formed.
    #[error("invalid release identity: {0}")]
    InvalidIdentity(String),
    /// `SHA256SUMS` is larger than [`SUMS_LIMIT`].
    #[error("SHA256SUMS is larger than 64 KiB")]
    SumsTooLarge,
    /// `SHA256SUMS` is not a strict `sha256sum` list.
    #[error("SHA256SUMS is malformed: {0}")]
    SumsFormat(String),
    /// The bundle is missing, unreadable or of a kind not supported.
    #[error("the Sigstore bundle is unusable: {0}")]
    BundleFormat(String),
    /// The trust root is unreadable or empty.
    #[error("the trust root is unusable: {0}")]
    TrustRoot(String),
    /// The signing certificate is malformed or not issued by a trusted
    /// authority, or was not valid when the signature was made.
    #[error("the signing certificate is not trusted: {0}")]
    Certificate(String),
    /// The signature is not over this `SHA256SUMS` by the certificate's key.
    #[error("the signature does not match SHA256SUMS")]
    Signature,
    /// The certificate belongs to another repository, workflow, tag or issuer.
    #[error("the signature is not from the expected release: {0}")]
    IdentityMismatch(String),
    /// The transparency log entry is missing, does not match, or is not
    /// signed by a trusted log.
    #[error("the transparency log entry is not valid: {0}")]
    TransparencyLog(String),
    /// An RFC 3161 timestamp is invalid, or no signing time was verified.
    #[error("the signing time is not proven: {0}")]
    Timestamp(String),
}

/// Extensions a Fulcio signing certificate may mark critical.
const KNOWN_CRITICAL: &[&[u8]] = &[
    oid::KEY_USAGE,
    oid::SUBJECT_ALT_NAME,
    oid::BASIC_CONSTRAINTS,
    oid::EXT_KEY_USAGE,
];

fn certificate_error(message: impl Into<String>) -> VerifyError {
    VerifyError::Certificate(message.into())
}

/// The signing certificate must be a code-signing leaf.
fn check_leaf(leaf: &Certificate<'_>) -> Result<(), VerifyError> {
    let unreadable = |_| certificate_error("unreadable extensions");
    if let Some(ext) = leaf
        .extensions
        .iter()
        .find(|ext| ext.critical && !KNOWN_CRITICAL.contains(&ext.oid))
    {
        return Err(certificate_error(format!(
            "an unknown critical extension ({})",
            crypto::hex(ext.oid)
        )));
    }
    if leaf.is_ca().map_err(unreadable)? {
        return Err(certificate_error("a CA certificate signed the release"));
    }
    if !leaf.allows_digital_signature().map_err(unreadable)? {
        return Err(certificate_error("the key may not make signatures"));
    }
    if !leaf
        .has_extended_key_usage(oid::CODE_SIGNING)
        .map_err(unreadable)?
    {
        return Err(certificate_error("not a code-signing certificate"));
    }
    Ok(())
}

/// The leaf must chain to one of the trust root's certificate authorities
/// that was valid at `at`, through certificates valid at `at`.
fn check_chain(leaf: &Certificate<'_>, root: &TrustRoot, at: i64) -> Result<(), VerifyError> {
    let mut reason = "no certificate authority was valid at the signing time";
    for authority in &root.certificate_authorities {
        if !authority.valid.contains(at) {
            continue;
        }
        match chains_to(leaf, &authority.certificates(), at) {
            Ok(()) => return Ok(()),
            Err(why) => reason = why,
        }
    }
    Err(certificate_error(reason))
}

/// Verifies that `sums` (a release's `SHA256SUMS`) was signed by `identity`,
/// using `bundle` (its `SHA256SUMS.sigstore.json`) and the keys of `root`.
///
/// Checked, all offline:
/// - the bundle is a Sigstore bundle (v0.1 to v0.3) with a message signature
///   and one Fulcio certificate;
/// - the signature is over exactly these bytes, by the certificate's key;
/// - the certificate is a code-signing leaf that chains to a certificate
///   authority of `root`, every certificate valid at each verified signing
///   time;
/// - every transparency log entry records this file, signature and
///   certificate, is from a log in `root`, and carries the log's signed entry
///   timestamp and/or an inclusion proof up to a checkpoint the log signed;
/// - every RFC 3161 timestamp (when `root` has a timestamp authority) is over
///   this signature and signed by a trusted authority;
/// - at least one signing time is proven, by a signed entry timestamp or a
///   timestamp authority, and each log's key was valid at its entry's signed
///   time or, for an entry without one, at every proven time;
/// - the certificate names `identity`: workflow, tag, issuer and source
///   repository;
/// - `sums` is a strict `sha256sum` list (see [`SignedSums`]).
pub fn verify_sums(
    sums: &[u8],
    bundle: &[u8],
    identity: &ReleaseIdentity,
    root: &TrustRoot,
) -> Result<SignedSums, VerifyError> {
    if sums.len() > SUMS_LIMIT {
        return Err(VerifyError::SumsTooLarge);
    }
    let bundle = Bundle::parse(bundle)?;
    let digest = sha256(sums);
    if bundle
        .digest
        .as_ref()
        .is_some_and(|signed| signed.as_slice() != digest)
    {
        return Err(VerifyError::Signature);
    }

    let leaf = Certificate::parse(&bundle.certificate)
        .map_err(|e| certificate_error(format!("unreadable certificate: {e}")))?;
    let key = leaf
        .public_key()
        .map_err(|e| certificate_error(format!("unusable key: {e}")))?;
    if !key.verify(key.natural_alg(), sums, &bundle.signature) {
        return Err(VerifyError::Signature);
    }
    check_leaf(&leaf)?;

    let signed = rekor::Signed {
        digest: &digest,
        signature: &bundle.signature,
        certificate: &bundle.certificate,
    };
    let entries = bundle
        .entries
        .iter()
        .map(|entry| rekor::verify_entry(entry, &signed, root, bundle.version))
        .collect::<Result<Vec<_>, _>>()?;

    let mut timestamps = Vec::new();
    if root.has_timestamp_authority() {
        for token in &bundle.timestamps {
            timestamps.push(tsa::verify(token, &bundle.signature, root)?);
        }
    }

    let times: Vec<i64> = entries
        .iter()
        .filter_map(|entry| entry.integrated_time)
        .chain(timestamps.iter().copied())
        .collect();
    let Some(&signed_at) = times.iter().min() else {
        return Err(VerifyError::Timestamp(
            "neither a signed log entry timestamp nor a trusted timestamp".into(),
        ));
    };

    // Each log key must have been valid when its entry was made: at the time
    // it signed or, for an entry without a signed entry timestamp, at every
    // proven signing time (so an entry from a retired key never passes
    // unchecked beside a good one).
    for entry in &entries {
        let at_times: &[i64] = match &entry.integrated_time {
            Some(at) => std::slice::from_ref(at),
            None => &times,
        };
        if let Some(at) = at_times.iter().find(|at| !entry.log_valid.contains(**at)) {
            return Err(VerifyError::TransparencyLog(format!(
                "the log's key was not valid at {}",
                time::format_utc(*at)
            )));
        }
    }
    for &at in &times {
        if !leaf.is_valid_at(at) {
            return Err(certificate_error(format!(
                "the certificate was not valid at {}",
                time::format_utc(at)
            )));
        }
        check_chain(&leaf, root, at)?;
    }

    identity.check(&leaf)?;
    SignedSums::parse(sums, signed_at)
}
