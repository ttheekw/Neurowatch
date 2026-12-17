//! The Sigstore trust root: Fulcio certificate authorities, Rekor log keys and
//! timestamp authorities, read from a `trusted_root.json`.

use base64::Engine;
use serde::Deserialize;

use crate::crypto::PublicKey;
use crate::x509::Certificate;
use crate::{time, VerifyError};

/// The pinned Sigstore public-good trust root (`scripts/update_sigstore_trust_root.py`).
const EMBEDDED: &str = include_str!("../trust/trusted_root.json");

const MEDIA_TYPES: &[&str] = &[
    "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
    "application/vnd.dev.sigstore.trustedroot+json;version=0.2",
    "application/vnd.dev.sigstore.trustedroot.v0.2+json",
];

/// The largest trust root accepted.
const TRUST_ROOT_LIMIT: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RootJson {
    media_type: String,
    #[serde(default)]
    tlogs: Vec<LogJson>,
    #[serde(default)]
    certificate_authorities: Vec<AuthorityJson>,
    #[serde(default)]
    timestamp_authorities: Vec<AuthorityJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogJson {
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    hash_algorithm: String,
    public_key: PublicKeyJson,
    log_id: LogIdJson,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublicKeyJson {
    #[serde(default)]
    raw_bytes: String,
    #[serde(default)]
    valid_for: Option<ValidForJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogIdJson {
    key_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthorityJson {
    #[serde(default)]
    uri: String,
    cert_chain: CertChainJson,
    #[serde(default)]
    valid_for: Option<ValidForJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CertChainJson {
    #[serde(default)]
    pub certificates: Vec<RawBytesJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawBytesJson {
    pub raw_bytes: String,
}

#[derive(Deserialize)]
struct ValidForJson {
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    end: Option<String>,
}

/// When a key or authority may be used (Unix seconds, both ends included).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Validity {
    pub start: Option<i64>,
    pub end: Option<i64>,
}

impl Validity {
    pub fn contains(&self, at: i64) -> bool {
        self.start.is_none_or(|start| start <= at) && self.end.is_none_or(|end| at <= end)
    }

    fn from_json(json: Option<&ValidForJson>) -> Result<Self, VerifyError> {
        let parse = |text: Option<&String>| -> Result<Option<i64>, VerifyError> {
            text.map(|text| {
                time::from_rfc3339(text)
                    .ok_or_else(|| VerifyError::TrustRoot(format!("invalid time {text:?}")))
            })
            .transpose()
        };
        Ok(Self {
            start: parse(json.and_then(|v| v.start.as_ref()))?,
            end: parse(json.and_then(|v| v.end.as_ref()))?,
        })
    }
}

/// A transparency log's key.
#[derive(Debug, Clone)]
pub(crate) struct LogKey {
    pub base_url: String,
    pub key_id: Vec<u8>,
    pub key: PublicKey,
    pub valid: Validity,
}

/// A certificate or timestamp authority: its chain (DER) and validity.
#[derive(Debug, Clone)]
pub(crate) struct Authority {
    pub chain: Vec<Vec<u8>>,
    pub valid: Validity,
}

impl Authority {
    pub fn certificates(&self) -> Vec<Certificate<'_>> {
        // Every certificate was parsed when the root was loaded.
        self.chain
            .iter()
            .filter_map(|der| Certificate::parse(der).ok())
            .collect()
    }
}

/// The keys and certificates that verification trusts.
///
/// [`TrustRoot::embedded`] is the Sigstore public-good root pinned in this
/// crate; [`TrustRoot::from_json`] reads another `trusted_root.json`.
#[derive(Debug, Clone)]
pub struct TrustRoot {
    pub(crate) logs: Vec<LogKey>,
    pub(crate) certificate_authorities: Vec<Authority>,
    pub(crate) timestamp_authorities: Vec<Authority>,
}

fn decode(field: &str, text: &str) -> Result<Vec<u8>, VerifyError> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| VerifyError::TrustRoot(format!("{field} is not base64")))
}

fn authority(json: &AuthorityJson) -> Result<Authority, VerifyError> {
    let chain = json
        .cert_chain
        .certificates
        .iter()
        .map(|cert| {
            let der = decode("a certificate", &cert.raw_bytes)?;
            Certificate::parse(&der).map_err(|e| {
                VerifyError::TrustRoot(format!("a certificate of {} is invalid: {e}", json.uri))
            })?;
            Ok(der)
        })
        .collect::<Result<Vec<_>, VerifyError>>()?;
    if chain.is_empty() {
        return Err(VerifyError::TrustRoot(format!(
            "{} has no certificates",
            json.uri
        )));
    }
    Ok(Authority {
        chain,
        valid: Validity::from_json(json.valid_for.as_ref())?,
    })
}

impl TrustRoot {
    /// The Sigstore public-good trust root pinned in this crate.
    pub fn embedded() -> Result<Self, VerifyError> {
        Self::from_json(EMBEDDED.as_bytes())
    }

    /// Reads a Sigstore `trusted_root.json`.
    ///
    /// Transparency logs whose key type is not supported are left out. The
    /// root must name at least one certificate authority and one log.
    pub fn from_json(json: &[u8]) -> Result<Self, VerifyError> {
        if json.len() > TRUST_ROOT_LIMIT {
            return Err(VerifyError::TrustRoot("larger than 1 MiB".into()));
        }
        let root: RootJson = serde_json::from_slice(json)
            .map_err(|e| VerifyError::TrustRoot(format!("not a trust root: {e}")))?;
        if !MEDIA_TYPES.contains(&root.media_type.as_str()) {
            return Err(VerifyError::TrustRoot(format!(
                "unsupported media type {:?}",
                root.media_type
            )));
        }

        let mut logs = Vec::new();
        for log in &root.tlogs {
            if log.hash_algorithm != "SHA2_256" {
                continue;
            }
            let raw = decode("a log key", &log.public_key.raw_bytes)?;
            let Ok(key) = PublicKey::from_spki(&raw) else {
                continue;
            };
            logs.push(LogKey {
                base_url: log.base_url.clone(),
                key_id: decode("a log id", &log.log_id.key_id)?,
                key,
                valid: Validity::from_json(log.public_key.valid_for.as_ref())?,
            });
        }
        let certificate_authorities = root
            .certificate_authorities
            .iter()
            .map(authority)
            .collect::<Result<Vec<_>, _>>()?;
        let timestamp_authorities = root
            .timestamp_authorities
            .iter()
            .map(authority)
            .collect::<Result<Vec<_>, _>>()?;

        if certificate_authorities.is_empty() {
            return Err(VerifyError::TrustRoot("no certificate authority".into()));
        }
        if logs.is_empty() {
            return Err(VerifyError::TrustRoot("no usable transparency log".into()));
        }
        Ok(Self {
            logs,
            certificate_authorities,
            timestamp_authorities,
        })
    }

    pub(crate) fn log(&self, key_id: &[u8]) -> Option<&LogKey> {
        self.logs.iter().find(|log| log.key_id == key_id)
    }

    /// Whether the root has a timestamp authority to check RFC 3161
    /// timestamps with.
    pub fn has_timestamp_authority(&self) -> bool {
        !self.timestamp_authorities.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_root_loads() {
        let root = TrustRoot::embedded().unwrap();
        assert!(!root.certificate_authorities.is_empty());
        assert!(!root.logs.is_empty());
    }

    /// Fails once the pinned root has no current key of a kind it needs, or a
    /// current authority's certificate has expired: refresh it with
    /// `scripts/update_sigstore_trust_root.py`.
    #[test]
    fn the_embedded_root_is_current() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let root = TrustRoot::embedded().unwrap();

        let current_logs: Vec<_> = root
            .logs
            .iter()
            .filter(|log| log.valid.contains(now))
            .collect();
        assert!(!current_logs.is_empty(), "no current transparency log key");

        for (kind, authorities) in [
            ("certificate", &root.certificate_authorities),
            ("timestamp", &root.timestamp_authorities),
        ] {
            let current: Vec<_> = authorities
                .iter()
                .filter(|a| a.valid.contains(now))
                .collect();
            if kind == "certificate" || !authorities.is_empty() {
                assert!(!current.is_empty(), "no current {kind} authority");
            }
            for authority in current {
                for cert in authority.certificates() {
                    assert!(
                        cert.not_after > now,
                        "a current {kind} authority's certificate expired at {}",
                        time::format_utc(cert.not_after)
                    );
                }
            }
        }
    }

    #[test]
    fn refuses_empty_and_foreign_roots() {
        assert!(TrustRoot::from_json(b"").is_err());
        assert!(TrustRoot::from_json(b"{}").is_err());
        let empty = br#"{"mediaType":"application/vnd.dev.sigstore.trustedroot+json;version=0.1"}"#;
        assert!(matches!(
            TrustRoot::from_json(empty),
            Err(VerifyError::TrustRoot(_))
        ));
        let other = br#"{"mediaType":"application/json","tlogs":[],"certificateAuthorities":[]}"#;
        assert!(TrustRoot::from_json(other).is_err());
        assert!(TrustRoot::from_json(&vec![b' '; TRUST_ROOT_LIMIT + 1]).is_err());
    }

    #[test]
    fn validity_windows() {
        let open = Validity {
            start: None,
            end: None,
        };
        assert!(open.contains(i64::MIN) && open.contains(i64::MAX));
        let window = Validity {
            start: Some(10),
            end: Some(20),
        };
        assert!(!window.contains(9));
        assert!(window.contains(10) && window.contains(20));
        assert!(!window.contains(21));
    }
}
