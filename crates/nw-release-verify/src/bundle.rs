//! The Sigstore bundle (`*.sigstore.json`), versions 0.1 to 0.3, for a
//! signature over a file (`messageSignature`) with a Fulcio certificate.

use base64::Engine;
use serde::{Deserialize, Deserializer};

use crate::trust_root::{CertChainJson, RawBytesJson};
use crate::VerifyError;

/// The largest bundle accepted.
pub const BUNDLE_LIMIT: usize = 1024 * 1024;

/// The most transparency log entries, and the most RFC 3161 timestamps, a
/// bundle may carry (Sigstore writes one of each). Each one costs signature
/// checks, so a crafted bundle cannot make thousands.
const ITEM_LIMIT: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Version {
    V01,
    V02,
    V03,
}

impl Version {
    fn from_media_type(media_type: &str) -> Option<Self> {
        match media_type {
            "application/vnd.dev.sigstore.bundle+json;version=0.1" => Some(Self::V01),
            "application/vnd.dev.sigstore.bundle+json;version=0.2" => Some(Self::V02),
            "application/vnd.dev.sigstore.bundle+json;version=0.3"
            | "application/vnd.dev.sigstore.bundle.v0.3+json" => Some(Self::V03),
            _ => None,
        }
    }
}

/// Protobuf JSON writes 64-bit integers as strings; accept numbers too.
fn int64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Int {
        Text(String),
        Number(i64),
    }
    match Int::deserialize(deserializer)? {
        Int::Text(text) => text.parse().map_err(serde::de::Error::custom),
        Int::Number(number) => Ok(number),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BundleJson {
    media_type: String,
    verification_material: MaterialJson,
    #[serde(default)]
    message_signature: Option<MessageSignatureJson>,
    #[serde(default)]
    dsse_envelope: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MaterialJson {
    #[serde(default)]
    certificate: Option<RawBytesJson>,
    #[serde(default)]
    x509_certificate_chain: Option<CertChainJson>,
    #[serde(default)]
    public_key: Option<serde_json::Value>,
    #[serde(default)]
    tlog_entries: Vec<EntryJson>,
    #[serde(default)]
    timestamp_verification_data: Option<TimestampDataJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntryJson {
    #[serde(default, deserialize_with = "int64")]
    log_index: i64,
    log_id: LogIdJson,
    kind_version: KindVersionJson,
    #[serde(default, deserialize_with = "int64")]
    integrated_time: i64,
    #[serde(default)]
    inclusion_promise: Option<PromiseJson>,
    #[serde(default)]
    inclusion_proof: Option<ProofJson>,
    canonicalized_body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogIdJson {
    key_id: String,
}

#[derive(Deserialize)]
struct KindVersionJson {
    kind: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromiseJson {
    signed_entry_timestamp: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProofJson {
    #[serde(default, deserialize_with = "int64")]
    log_index: i64,
    root_hash: String,
    #[serde(default, deserialize_with = "int64")]
    tree_size: i64,
    #[serde(default)]
    hashes: Vec<String>,
    #[serde(default)]
    checkpoint: Option<CheckpointJson>,
}

#[derive(Deserialize)]
struct CheckpointJson {
    envelope: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimestampDataJson {
    #[serde(default)]
    rfc3161_timestamps: Vec<TimestampJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimestampJson {
    signed_timestamp: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageSignatureJson {
    #[serde(default)]
    message_digest: Option<DigestJson>,
    signature: String,
}

#[derive(Deserialize)]
struct DigestJson {
    algorithm: String,
    digest: String,
}

/// An inclusion proof and the checkpoint it leads to.
#[derive(Debug, Clone)]
pub(crate) struct InclusionProof {
    pub log_index: u64,
    pub tree_size: u64,
    pub root_hash: Vec<u8>,
    pub hashes: Vec<Vec<u8>>,
    pub checkpoint: Option<String>,
}

/// One transparency log entry.
#[derive(Debug, Clone)]
pub(crate) struct LogEntry {
    pub log_index: i64,
    pub log_id: Vec<u8>,
    pub kind: String,
    pub version: String,
    pub integrated_time: i64,
    pub signed_entry_timestamp: Option<Vec<u8>>,
    pub proof: Option<InclusionProof>,
    pub body: Vec<u8>,
}

/// A decoded bundle.
#[derive(Debug, Clone)]
pub(crate) struct Bundle {
    pub version: Version,
    pub certificate: Vec<u8>,
    pub signature: Vec<u8>,
    /// The SHA-256 the bundle says it signs, when it says.
    pub digest: Option<Vec<u8>>,
    pub entries: Vec<LogEntry>,
    pub timestamps: Vec<Vec<u8>>,
}

fn format_error(message: impl Into<String>) -> VerifyError {
    VerifyError::BundleFormat(message.into())
}

fn decode(field: &str, text: &str) -> Result<Vec<u8>, VerifyError> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| format_error(format!("{field} is not base64")))
}

fn unsigned(field: &str, value: i64) -> Result<u64, VerifyError> {
    u64::try_from(value).map_err(|_| format_error(format!("{field} is negative")))
}

fn json_error(error: serde_json::Error) -> VerifyError {
    format_error(error.to_string())
}

impl Bundle {
    pub fn parse(json: &[u8]) -> Result<Self, VerifyError> {
        if json.is_empty() {
            return Err(format_error("the bundle is empty"));
        }
        if json.len() > BUNDLE_LIMIT {
            return Err(format_error("the bundle is larger than 1 MiB"));
        }
        let bundle: BundleJson = serde_json::from_slice(json).map_err(json_error)?;
        let Some(version) = Version::from_media_type(&bundle.media_type) else {
            let why = format!("unsupported media type {:?}", bundle.media_type);
            return Err(format_error(why));
        };
        if bundle.dsse_envelope.is_some() {
            return Err(format_error("signed attestations (DSSE) are not supported"));
        }
        let Some(message) = bundle.message_signature else {
            return Err(format_error("no message signature"));
        };
        let material = bundle.verification_material;
        if material.public_key.is_some() {
            return Err(format_error(
                "signatures by a long-lived key are not supported",
            ));
        }
        let certificate = match (material.certificate, material.x509_certificate_chain) {
            (Some(cert), None) => decode("the certificate", &cert.raw_bytes)?,
            (None, Some(chain)) => {
                let Some(leaf) = chain.certificates.first() else {
                    return Err(format_error("an empty certificate chain"));
                };
                decode("the certificate", &leaf.raw_bytes)?
            }
            _ => return Err(format_error("not exactly one signing certificate")),
        };

        let digest = match message.message_digest {
            Some(digest) if digest.algorithm == "SHA2_256" => {
                Some(decode("the message digest", &digest.digest)?)
            }
            Some(other) => {
                let why = format!("unsupported digest {:?}", other.algorithm);
                return Err(format_error(why));
            }
            None => None,
        };

        let timestamp_list = material
            .timestamp_verification_data
            .map(|data| data.rfc3161_timestamps)
            .unwrap_or_default();
        if material.tlog_entries.len() > ITEM_LIMIT || timestamp_list.len() > ITEM_LIMIT {
            return Err(format_error("too many log entries or timestamps"));
        }

        let mut entries = Vec::new();
        for entry in material.tlog_entries {
            let proof = match entry.inclusion_proof {
                Some(proof) => Some(InclusionProof {
                    log_index: unsigned("the proof's log index", proof.log_index)?,
                    tree_size: unsigned("the proof's tree size", proof.tree_size)?,
                    root_hash: decode("the root hash", &proof.root_hash)?,
                    hashes: proof
                        .hashes
                        .iter()
                        .map(|hash| decode("a proof hash", hash))
                        .collect::<Result<_, _>>()?,
                    checkpoint: proof.checkpoint.map(|c| c.envelope),
                }),
                None => None,
            };
            entries.push(LogEntry {
                log_index: entry.log_index,
                log_id: decode("the log id", &entry.log_id.key_id)?,
                kind: entry.kind_version.kind,
                version: entry.kind_version.version,
                integrated_time: entry.integrated_time,
                signed_entry_timestamp: entry
                    .inclusion_promise
                    .map(|p| decode("the signed entry timestamp", &p.signed_entry_timestamp))
                    .transpose()?,
                proof,
                body: decode("the log entry", &entry.canonicalized_body)?,
            });
        }
        if entries.is_empty() {
            return Err(format_error("no transparency log entry"));
        }

        let timestamps = timestamp_list
            .iter()
            .map(|t| decode("a timestamp", &t.signed_timestamp))
            .collect::<Result<_, _>>()?;

        Ok(Self {
            version,
            certificate,
            signature: decode("the signature", &message.signature)?,
            digest,
            entries,
            timestamps,
        })
    }
}
