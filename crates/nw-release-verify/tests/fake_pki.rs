//! Bundles made here with a fake certificate authority, transparency log and
//! timestamp authority: every check, passing and failing, with no fixture.

// Test helpers may unwrap and index: clippy.toml allows these only inside
// `#[test]` functions, not in the helpers they call.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use nw_release_verify::{verify_sums, ReleaseIdentity, SignedSums, TrustRoot, VerifyError};
use p256::ecdsa::signature::Signer;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

// --- DER writing -----------------------------------------------------------

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let n = content.len();
    let mut out = vec![tag];
    if n < 0x80 {
        out.push(n as u8);
    } else if n < 0x100 {
        out.extend([0x81, n as u8]);
    } else {
        out.extend([0x82, (n >> 8) as u8, n as u8]);
    }
    out.extend_from_slice(content);
    out
}

fn seq(parts: Vec<Vec<u8>>) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

fn set(parts: Vec<Vec<u8>>) -> Vec<u8> {
    tlv(0x31, &parts.concat())
}

fn oid(content: &[u8]) -> Vec<u8> {
    tlv(0x06, content)
}

fn int(n: u8) -> Vec<u8> {
    tlv(0x02, &[n])
}

fn octets(content: &[u8]) -> Vec<u8> {
    tlv(0x04, content)
}

fn utf8(text: &str) -> Vec<u8> {
    tlv(0x0c, text.as_bytes())
}

fn time(text: &str) -> Vec<u8> {
    tlv(0x18, text.as_bytes())
}

fn explicit(n: u8, inner: &[u8]) -> Vec<u8> {
    tlv(0xa0 | n, inner)
}

fn bits(content: &[u8]) -> Vec<u8> {
    let mut with_unused = vec![0u8];
    with_unused.extend_from_slice(content);
    tlv(0x03, &with_unused)
}

const ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const SHA256_OID: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
const SAN: &[u8] = &[0x55, 0x1d, 0x11];
const EKU: &[u8] = &[0x55, 0x1d, 0x25];
const CODE_SIGNING: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x03];
const SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
const FULCIO: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01];
const SIGNED_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
const TST_INFO: &[u8] = &[
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x10, 0x01, 0x04,
];
const CONTENT_TYPE: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x03];
const MESSAGE_DIGEST: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04];

fn fulcio(n: u8) -> Vec<u8> {
    let mut id = FULCIO.to_vec();
    id.push(n);
    id
}

fn name(common_name: &str) -> Vec<u8> {
    seq(vec![set(vec![seq(vec![
        oid(COMMON_NAME),
        utf8(common_name),
    ])])])
}

fn ext(id: &[u8], critical: bool, value: Vec<u8>) -> Vec<u8> {
    let mut parts = vec![oid(id)];
    if critical {
        parts.push(tlv(0x01, &[0xff]));
    }
    parts.push(octets(&value));
    seq(parts)
}

fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

fn b64(data: &[u8]) -> String {
    STANDARD.encode(data)
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

// --- Keys and certificates -------------------------------------------------

const ROOT: u8 = 1;
const INTERMEDIATE: u8 = 2;
const LEAF: u8 = 3;
const REKOR: u8 = 4;
const TSA_ROOT: u8 = 5;
const TSA: u8 = 6;
const OTHER: u8 = 9;
const REKOR_V2: u8 = 10;

fn key(seed: u8) -> p256::ecdsa::SigningKey {
    p256::ecdsa::SigningKey::from_bytes(&[seed; 32].into()).unwrap()
}

fn sign(seed: u8, message: &[u8]) -> Vec<u8> {
    let signature: p256::ecdsa::Signature = key(seed).sign(message);
    signature.to_der().as_bytes().to_vec()
}

fn spki(seed: u8) -> Vec<u8> {
    let point = key(seed).verifying_key().to_encoded_point(false);
    seq(vec![
        seq(vec![
            oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
            oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
        ]),
        bits(point.as_bytes()),
    ])
}

fn ed25519_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[REKOR_V2; 32])
}

fn ed25519_spki() -> Vec<u8> {
    seq(vec![
        seq(vec![oid(&[0x2b, 0x65, 0x70])]),
        bits(ed25519_key().verifying_key().as_bytes()),
    ])
}

#[allow(clippy::too_many_arguments)]
fn certificate(
    serial: u8,
    issuer: &str,
    signer: u8,
    subject: Vec<u8>,
    subject_key: Vec<u8>,
    not_before: &str,
    not_after: &str,
    extensions: Vec<Vec<u8>>,
) -> Vec<u8> {
    let alg = seq(vec![oid(ECDSA_SHA256)]);
    let mut tbs = vec![
        explicit(0, &int(2)),
        int(serial),
        alg.clone(),
        name(issuer),
        seq(vec![time(not_before), time(not_after)]),
        subject,
        subject_key,
    ];
    if !extensions.is_empty() {
        tbs.push(explicit(3, &seq(extensions)));
    }
    let tbs = seq(tbs);
    let signature = sign(signer, &tbs);
    seq(vec![tbs, alg, bits(&signature)])
}

fn ca(serial: u8, subject: &str, issuer: &str, signer: u8, key_seed: u8) -> Vec<u8> {
    certificate(
        serial,
        issuer,
        signer,
        name(subject),
        spki(key_seed),
        "20250101000000Z",
        "20350101000000Z",
        vec![],
    )
}

const REPOSITORY: &str = "example/plugin";
const TAG: &str = "v1.0.0";
const SIGNED_AT: i64 = 1_780_272_000; // 2026-06-01T00:00:00Z

fn subject_for(tag_ref: &str) -> String {
    format!("https://github.com/{REPOSITORY}/.github/workflows/release.yml@{tag_ref}")
}

/// The signing certificate's contents.
#[derive(Clone)]
struct Leaf {
    signer: u8,
    san: String,
    issuer: String,
    source_repository: String,
    source_ref: Option<String>,
    purpose: &'static [u8],
    not_before: &'static str,
    not_after: &'static str,
    unknown_critical: bool,
}

impl Default for Leaf {
    fn default() -> Self {
        Self {
            signer: INTERMEDIATE,
            san: subject_for("refs/tags/v1.0.0"),
            issuer: "https://token.actions.githubusercontent.com".into(),
            source_repository: format!("https://github.com/{REPOSITORY}"),
            source_ref: Some("refs/tags/v1.0.0".into()),
            purpose: CODE_SIGNING,
            not_before: "20260531235500Z",
            not_after: "20260601000500Z",
            unknown_critical: false,
        }
    }
}

impl Leaf {
    fn der(&self) -> Vec<u8> {
        let mut extensions = vec![
            ext(KEY_USAGE, true, vec![0x03, 0x02, 0x07, 0x80]),
            ext(EKU, false, seq(vec![oid(self.purpose)])),
            ext(SAN, true, seq(vec![tlv(0x86, self.san.as_bytes())])),
            ext(&fulcio(1), false, self.issuer.as_bytes().to_vec()),
            ext(&fulcio(8), false, utf8(&self.issuer)),
            ext(&fulcio(12), false, utf8(&self.source_repository)),
        ];
        if let Some(source_ref) = &self.source_ref {
            extensions.push(ext(&fulcio(14), false, utf8(source_ref)));
        }
        if self.unknown_critical {
            extensions.push(ext(&[0x2a, 0x03, 0x04], true, vec![0x05, 0x00]));
        }
        certificate(
            3,
            "Fake Intermediate",
            self.signer,
            seq(vec![]),
            spki(LEAF),
            self.not_before,
            self.not_after,
            extensions,
        )
    }
}

fn pem(der: &[u8]) -> String {
    let text = b64(der);
    let lines: Vec<&str> = text
        .as_bytes()
        .chunks(64)
        .map(|chunk| std::str::from_utf8(chunk).unwrap())
        .collect();
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        lines.join("\n")
    )
}

fn leaf_hash(data: &[u8]) -> Vec<u8> {
    let mut input = vec![0u8];
    input.extend_from_slice(data);
    sha256(&input)
}

fn node_hash(left: &[u8], right: &[u8]) -> Vec<u8> {
    let mut input = vec![1u8];
    input.extend_from_slice(left);
    input.extend_from_slice(right);
    sha256(&input)
}

/// An RFC 3161 token by `signer` over `signature`, at `gen_time`.
fn timestamp(signer: u8, signature: &[u8], gen_time: &str) -> Vec<u8> {
    let tst_info = seq(vec![
        int(1),
        oid(&[0x2a, 0x03]),
        seq(vec![seq(vec![oid(SHA256_OID)]), octets(&sha256(signature))]),
        int(7),
        time(gen_time),
    ]);
    let attributes = [
        seq(vec![oid(CONTENT_TYPE), set(vec![oid(TST_INFO)])]),
        seq(vec![
            oid(MESSAGE_DIGEST),
            set(vec![octets(&sha256(&tst_info))]),
        ]),
    ]
    .concat();
    let signature = sign(signer, &tlv(0x31, &attributes));
    let signer_info = seq(vec![
        int(1),
        seq(vec![name("Fake TSA Root"), int(6)]),
        seq(vec![oid(SHA256_OID)]),
        tlv(0xa0, &attributes),
        seq(vec![oid(ECDSA_SHA256)]),
        octets(&signature),
    ]);
    let signed_data = seq(vec![
        int(3),
        set(vec![seq(vec![oid(SHA256_OID)])]),
        seq(vec![oid(TST_INFO), explicit(0, &octets(&tst_info))]),
        set(vec![signer_info]),
    ]);
    seq(vec![oid(SIGNED_DATA), explicit(0, &signed_data)])
}

/// A `TimeStampResp`: a `PKIStatusInfo` with `status`, then `token` if any.
/// What Sigstore bundles carry in `signedTimestamp`.
fn response(status: u8, token: Option<&[u8]>) -> Vec<u8> {
    let mut parts = vec![seq(vec![int(status)])];
    parts.extend(token.map(<[u8]>::to_vec));
    seq(parts)
}

/// `data` with the first `from` replaced by `to` (same length).
fn replace(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let at = data
        .windows(from.len())
        .position(|window| window == from)
        .unwrap();
    let mut out = data.to_vec();
    out[at..at + to.len()].copy_from_slice(to);
    out
}

// --- A release, its bundle and its trust root ---------------------------------

struct Fake {
    sums: Vec<u8>,
    leaf: Leaf,
    media_type: &'static str,
    rekor_v2: bool,
    integrated_time: i64,
    set_signer: Option<u8>,
    with_proof: bool,
    checkpoint_signer: u8,
    timestamp_signer: Option<u8>,
    timestamp_over: Option<Vec<u8>>,
    timestamp_time: &'static str,
    /// Wrap the token in a `TimeStampResp` with this status; `None`: a bare
    /// token.
    timestamp_status: Option<u8>,
    root_has_tsa: bool,
    rekor_valid_for: Value,
    /// The validity of the second (Ed25519, Rekor v2) log's key.
    log2_valid_for: Value,
    ca_valid_for: Value,
}

impl Fake {
    fn new() -> Self {
        let (ab, cd) = ("ab".repeat(32), "cd".repeat(32));
        Self {
            sums: format!("{ab}  plugin.tar.gz\n{cd}  plugin.zip\n").into_bytes(),
            leaf: Leaf::default(),
            media_type: "application/vnd.dev.sigstore.bundle.v0.3+json",
            rekor_v2: false,
            integrated_time: SIGNED_AT,
            set_signer: Some(REKOR),
            with_proof: true,
            checkpoint_signer: REKOR,
            timestamp_signer: Some(TSA),
            timestamp_over: None,
            timestamp_time: "20260601000001Z",
            timestamp_status: None,
            root_has_tsa: true,
            rekor_valid_for: json!({"start": "2025-01-01T00:00:00Z"}),
            log2_valid_for: json!({"start": "2025-01-01T00:00:00Z"}),
            ca_valid_for: json!({"start": "2025-01-01T00:00:00Z"}),
        }
    }

    /// The bundle's RFC 3161 timestamp (bare, or in a `TimeStampResp`).
    fn timestamp_der(&self, over: &[u8]) -> Option<Vec<u8>> {
        let token = timestamp(self.timestamp_signer?, over, self.timestamp_time);
        Some(match self.timestamp_status {
            Some(status) => response(status, Some(token.as_slice())),
            None => token,
        })
    }

    /// Rekor v2: an Ed25519-signed checkpoint, no signed entry timestamp.
    fn v2() -> Self {
        Self {
            rekor_v2: true,
            integrated_time: 0,
            set_signer: None,
            ..Self::new()
        }
    }

    fn bundle_json(&self) -> Value {
        let leaf = self.leaf.der();
        let signature = sign(LEAF, &self.sums);
        let digest = sha256(&self.sums);
        let (body, log_spki) = if self.rekor_v2 {
            let body = json!({
                "apiVersion": "0.0.2",
                "kind": "hashedrekord",
                "spec": {"hashedRekordV002": {
                    "data": {"algorithm": "SHA2_256", "digest": b64(&digest)},
                    "signature": {
                        "content": b64(&signature),
                        "verifier": {
                            "x509Certificate": {"rawBytes": b64(&leaf)},
                            "keyDetails": "PKIX_ECDSA_P256_SHA_256"
                        }
                    }
                }}
            });
            (body, ed25519_spki())
        } else {
            let body = json!({
                "apiVersion": "0.0.1",
                "kind": "hashedrekord",
                "spec": {
                    "data": {"hash": {"algorithm": "sha256", "value": hex(&digest)}},
                    "signature": {
                        "content": b64(&signature),
                        "publicKey": {"content": b64(pem(&leaf).as_bytes())}
                    }
                }
            });
            (body, spki(REKOR))
        };
        let body = serde_json::to_vec(&body).unwrap();
        let log_id = sha256(&log_spki);

        // A tree of three entries, this one last.
        let left = node_hash(&leaf_hash(b"first"), &leaf_hash(b"second"));
        let tree_root = node_hash(&left, &leaf_hash(&body));
        let note = format!("fake.log - 1\n3\n{}\n", b64(&tree_root));
        let note_signature = if self.rekor_v2 && self.checkpoint_signer == REKOR_V2 {
            ed25519_dalek::Signer::sign(&ed25519_key(), note.as_bytes())
                .to_bytes()
                .to_vec()
        } else {
            sign(self.checkpoint_signer, note.as_bytes())
        };
        let mut hinted = log_id[..4].to_vec();
        hinted.extend_from_slice(&note_signature);
        let envelope = format!("{note}\n\u{2014} fake.log {}\n", b64(&hinted));

        let version = if self.rekor_v2 { "0.0.2" } else { "0.0.1" };
        let mut entry = json!({
            "logIndex": "1234",
            "logId": {"keyId": b64(&log_id)},
            "kindVersion": {"kind": "hashedrekord", "version": version},
            "canonicalizedBody": b64(&body),
        });
        if self.integrated_time != 0 {
            entry["integratedTime"] = json!(self.integrated_time.to_string());
        }
        if let Some(signer) = self.set_signer {
            let payload = format!(
                r#"{{"body":"{}","integratedTime":{},"logID":"{}","logIndex":1234}}"#,
                b64(&body),
                self.integrated_time,
                hex(&log_id)
            );
            entry["inclusionPromise"] =
                json!({"signedEntryTimestamp": b64(&sign(signer, payload.as_bytes()))});
        }
        if self.with_proof {
            entry["inclusionProof"] = json!({
                "logIndex": "2",
                "rootHash": b64(&tree_root),
                "treeSize": "3",
                "hashes": [b64(&left)],
                "checkpoint": {"envelope": envelope},
            });
        }

        let mut material = json!({
            "certificate": {"rawBytes": b64(&leaf)},
            "tlogEntries": [entry],
        });
        let over = self.timestamp_over.as_deref().unwrap_or(&signature);
        if let Some(token) = self.timestamp_der(over) {
            material["timestampVerificationData"] =
                json!({"rfc3161Timestamps": [{"signedTimestamp": b64(&token)}]});
        }
        json!({
            "mediaType": self.media_type,
            "verificationMaterial": material,
            "messageSignature": {
                "messageDigest": {"algorithm": "SHA2_256", "digest": b64(&digest)},
                "signature": b64(&signature),
            },
        })
    }

    fn bundle(&self) -> Vec<u8> {
        serde_json::to_vec(&self.bundle_json()).unwrap()
    }

    fn root_json(&self) -> Value {
        let mut root = json!({
            "mediaType": "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
            "tlogs": [
                {
                    "baseUrl": "https://log.test",
                    "hashAlgorithm": "SHA2_256",
                    "publicKey": {
                        "rawBytes": b64(&spki(REKOR)),
                        "keyDetails": "PKIX_ECDSA_P256_SHA_256",
                        "validFor": self.rekor_valid_for,
                    },
                    "logId": {"keyId": b64(&sha256(&spki(REKOR)))},
                },
                {
                    "baseUrl": "https://log2.test",
                    "hashAlgorithm": "SHA2_256",
                    "publicKey": {
                        "rawBytes": b64(&ed25519_spki()),
                        "keyDetails": "PKIX_ED25519",
                        "validFor": self.log2_valid_for,
                    },
                    "logId": {"keyId": b64(&sha256(&ed25519_spki()))},
                },
            ],
            "certificateAuthorities": [{
                "subject": {"organization": "test", "commonName": "Fake Root"},
                "uri": "https://ca.test",
                "certChain": {"certificates": [
                    {"rawBytes": b64(&ca(2, "Fake Intermediate", "Fake Root", ROOT, INTERMEDIATE))},
                    {"rawBytes": b64(&ca(1, "Fake Root", "Fake Root", ROOT, ROOT))},
                ]},
                "validFor": self.ca_valid_for,
            }],
            "ctlogs": [],
            "timestampAuthorities": [],
        });
        if self.root_has_tsa {
            root["timestampAuthorities"] = json!([{
                "uri": "https://tsa.test",
                "certChain": {"certificates": [
                    {"rawBytes": b64(&ca(6, "Fake TSA", "Fake TSA Root", TSA_ROOT, TSA))},
                    {"rawBytes": b64(&ca(5, "Fake TSA Root", "Fake TSA Root", TSA_ROOT, TSA_ROOT))},
                ]},
                "validFor": {"start": "2025-01-01T00:00:00Z"},
            }]);
        }
        root
    }

    fn root(&self) -> TrustRoot {
        TrustRoot::from_json(&serde_json::to_vec(&self.root_json()).unwrap()).unwrap()
    }

    fn verify(&self) -> Result<SignedSums, VerifyError> {
        verify_sums(&self.sums, &self.bundle(), &identity(), &self.root())
    }

    fn verify_bundle(&self, bundle: &Value) -> Result<SignedSums, VerifyError> {
        verify_sums(
            &self.sums,
            &serde_json::to_vec(bundle).unwrap(),
            &identity(),
            &self.root(),
        )
    }
}

fn identity() -> ReleaseIdentity {
    ReleaseIdentity::release(REPOSITORY, TAG).unwrap()
}

// --- Tests -------------------------------------------------------------------

#[test]
fn a_rekor_v1_release_verifies() {
    let signed = Fake::new().verify().unwrap();
    assert_eq!(signed.signed_at(), SIGNED_AT);
    assert_eq!(signed.digest("plugin.tar.gz"), Some(&[0xab; 32]));
    assert_eq!(signed.digest("plugin.zip"), Some(&[0xcd; 32]));
    assert_eq!(signed.entries().count(), 2);
}

#[test]
fn a_rekor_v2_release_verifies_by_its_timestamp() {
    let fake = Fake {
        checkpoint_signer: REKOR_V2,
        ..Fake::v2()
    };
    let signed = fake.verify().unwrap();
    assert_eq!(signed.signed_at(), SIGNED_AT + 1);
}

#[test]
fn a_rekor_v2_release_needs_a_timestamp() {
    let fake = Fake {
        checkpoint_signer: REKOR_V2,
        timestamp_signer: None,
        ..Fake::v2()
    };
    assert!(matches!(fake.verify(), Err(VerifyError::Timestamp(_))));
    let fake = Fake {
        checkpoint_signer: REKOR_V2,
        root_has_tsa: false,
        ..Fake::v2()
    };
    assert!(matches!(fake.verify(), Err(VerifyError::Timestamp(_))));
}

#[test]
fn a_rekor_v2_checkpoint_must_be_the_logs() {
    // Signed with an ECDSA key that is not the Ed25519 log's.
    let fake = Fake {
        checkpoint_signer: REKOR,
        ..Fake::v2()
    };
    assert!(matches!(
        fake.verify(),
        Err(VerifyError::TransparencyLog(_))
    ));
}

#[test]
fn the_signed_entry_timestamp_alone_proves_the_time() {
    let fake = Fake {
        timestamp_signer: None,
        ..Fake::new()
    };
    assert_eq!(fake.verify().unwrap().signed_at(), SIGNED_AT);
    // Timestamps are left alone when the root has no timestamp authority.
    let fake = Fake {
        root_has_tsa: false,
        timestamp_signer: Some(OTHER),
        ..Fake::new()
    };
    assert_eq!(fake.verify().unwrap().signed_at(), SIGNED_AT);
}

#[test]
fn older_bundle_versions() {
    // v0.1: the signed entry timestamp is enough; v0.2 needs the proof.
    let v01 = Fake {
        media_type: "application/vnd.dev.sigstore.bundle+json;version=0.1",
        with_proof: false,
        ..Fake::new()
    };
    let mut bundle = v01.bundle_json();
    let cert = bundle["verificationMaterial"]["certificate"].take();
    bundle["verificationMaterial"]
        .as_object_mut()
        .unwrap()
        .remove("certificate");
    bundle["verificationMaterial"]["x509CertificateChain"] = json!({"certificates": [cert]});
    v01.verify_bundle(&bundle).unwrap();

    let v01_without_set = Fake {
        set_signer: None,
        ..v01
    };
    assert!(matches!(
        v01_without_set.verify(),
        Err(VerifyError::TransparencyLog(_))
    ));

    let v02 = Fake {
        media_type: "application/vnd.dev.sigstore.bundle+json;version=0.2",
        with_proof: false,
        ..Fake::new()
    };
    assert!(matches!(v02.verify(), Err(VerifyError::TransparencyLog(_))));
    let v02 = Fake {
        media_type: "application/vnd.dev.sigstore.bundle+json;version=0.2",
        ..Fake::new()
    };
    v02.verify().unwrap();
}

#[test]
fn identity_mismatches() {
    let cases = [
        Leaf {
            issuer: "https://accounts.google.com".into(),
            ..Leaf::default()
        },
        Leaf {
            san: subject_for("refs/heads/main"),
            ..Leaf::default()
        },
        Leaf {
            san: subject_for("refs/tags/v1.0.1"),
            ..Leaf::default()
        },
        Leaf {
            san: format!(
                "https://github.com/{REPOSITORY}/.github/workflows/other.yml@refs/tags/v1.0.0"
            ),
            ..Leaf::default()
        },
        Leaf {
            source_repository: "https://github.com/example/fork".into(),
            ..Leaf::default()
        },
        Leaf {
            source_ref: Some("refs/heads/main".into()),
            ..Leaf::default()
        },
    ];
    for leaf in cases {
        let san = leaf.san.clone();
        let fake = Fake {
            leaf,
            ..Fake::new()
        };
        assert!(
            matches!(fake.verify(), Err(VerifyError::IdentityMismatch(_))),
            "{san}"
        );
    }
    // Without the optional source reference, the rest still decides.
    let fake = Fake {
        leaf: Leaf {
            source_ref: None,
            ..Leaf::default()
        },
        ..Fake::new()
    };
    fake.verify().unwrap();
}

#[test]
fn certificate_problems() {
    let cases = [
        // Not valid when the log recorded the signature.
        Leaf {
            not_before: "20260601000100Z",
            not_after: "20260601001100Z",
            ..Leaf::default()
        },
        Leaf {
            not_before: "20260531234500Z",
            not_after: "20260531235500Z",
            ..Leaf::default()
        },
        // Issued by a key the root does not trust.
        Leaf {
            signer: OTHER,
            ..Leaf::default()
        },
        Leaf {
            purpose: SERVER_AUTH,
            ..Leaf::default()
        },
        Leaf {
            unknown_critical: true,
            ..Leaf::default()
        },
    ];
    for (index, leaf) in cases.into_iter().enumerate() {
        let fake = Fake {
            leaf,
            ..Fake::new()
        };
        let result = fake.verify();
        assert!(
            matches!(result, Err(VerifyError::Certificate(_))),
            "case {index}: {result:?}"
        );
    }

    let fake = Fake {
        ca_valid_for: json!({"start": "2026-06-02T00:00:00Z"}),
        ..Fake::new()
    };
    assert!(matches!(fake.verify(), Err(VerifyError::Certificate(_))));
}

#[test]
fn transparency_log_problems() {
    let set_by_another_key = Fake {
        set_signer: Some(OTHER),
        ..Fake::new()
    };
    let checkpoint_by_another_key = Fake {
        checkpoint_signer: OTHER,
        ..Fake::new()
    };
    let other_integrated_time = Fake {
        integrated_time: SIGNED_AT + 1,
        set_signer: None,
        ..Fake::new()
    };
    let key_expired = Fake {
        rekor_valid_for: json!({"start": "2025-01-01T00:00:00Z", "end": "2026-05-01T00:00:00Z"}),
        ..Fake::new()
    };
    for (index, fake) in [set_by_another_key, checkpoint_by_another_key, key_expired]
        .into_iter()
        .enumerate()
    {
        let result = fake.verify();
        assert!(
            matches!(result, Err(VerifyError::TransparencyLog(_))),
            "case {index}: {result:?}"
        );
    }
    // Without a signed entry timestamp, the integrated time is not trusted:
    // the timestamp authority's time is used.
    assert_eq!(
        other_integrated_time.verify().unwrap().signed_at(),
        SIGNED_AT + 1
    );

    let fake = Fake::new();
    let mut bundle = fake.bundle_json();
    bundle["verificationMaterial"]["tlogEntries"][0]["integratedTime"] =
        json!((SIGNED_AT + 60).to_string());
    assert!(matches!(
        fake.verify_bundle(&bundle),
        Err(VerifyError::TransparencyLog(_))
    ));

    let mut bundle = fake.bundle_json();
    bundle["verificationMaterial"]["tlogEntries"][0]["inclusionProof"]["treeSize"] = json!("4");
    assert!(matches!(
        fake.verify_bundle(&bundle),
        Err(VerifyError::TransparencyLog(_))
    ));

    let mut bundle = fake.bundle_json();
    let envelope = bundle["verificationMaterial"]["tlogEntries"][0]["inclusionProof"]["checkpoint"]
        ["envelope"]
        .as_str()
        .unwrap()
        .to_string();
    bundle["verificationMaterial"]["tlogEntries"][0]["inclusionProof"]["checkpoint"]["envelope"] =
        json!(envelope.replacen("\n3\n", "\n4\n", 1));
    assert!(matches!(
        fake.verify_bundle(&bundle),
        Err(VerifyError::TransparencyLog(_))
    ));

    let mut bundle = fake.bundle_json();
    bundle["verificationMaterial"]["tlogEntries"][0]["logId"]["keyId"] = json!(b64(&[7; 32]));
    assert!(matches!(
        fake.verify_bundle(&bundle),
        Err(VerifyError::TransparencyLog(_))
    ));
}

#[test]
fn timestamp_problems() {
    let over_another_signature = Fake {
        timestamp_over: Some(b"another signature".to_vec()),
        ..Fake::new()
    };
    let by_another_key = Fake {
        timestamp_signer: Some(OTHER),
        ..Fake::new()
    };
    let outside_the_certificate = Fake {
        timestamp_time: "20260601010000Z",
        ..Fake::new()
    };
    for (index, fake) in [over_another_signature, by_another_key]
        .into_iter()
        .enumerate()
    {
        let result = fake.verify();
        assert!(
            matches!(result, Err(VerifyError::Timestamp(_))),
            "case {index}: {result:?}"
        );
    }
    assert!(matches!(
        outside_the_certificate.verify(),
        Err(VerifyError::Certificate(_))
    ));
}

/// Regression: Sigstore bundles carry a whole `TimeStampResp` (status, then
/// the token), which was refused as "unexpected element".
#[test]
fn timestamp_responses() {
    // Granted (0) and granted with modifications (1), beside a signed entry
    // timestamp and as the only proven time.
    for status in [0, 1] {
        let fake = Fake {
            timestamp_status: Some(status),
            ..Fake::new()
        };
        assert_eq!(fake.verify().unwrap().signed_at(), SIGNED_AT);
        let fake = Fake {
            checkpoint_signer: REKOR_V2,
            timestamp_status: Some(status),
            ..Fake::v2()
        };
        assert_eq!(fake.verify().unwrap().signed_at(), SIGNED_AT + 1);
    }

    // Refused: not granted, no token, or a token whose time was altered.
    let fake = Fake {
        timestamp_status: Some(0),
        ..Fake::new()
    };
    let signature = sign(LEAF, &fake.sums);
    let granted = fake.timestamp_der(&signature).unwrap();
    let token = timestamp(TSA, &signature, fake.timestamp_time);
    let altered_time = replace(&granted, b"20260601000001Z", b"20260601000002Z");
    let altered_status = replace(&granted, &[0x02, 0x01, 0x00], &[0x02, 0x01, 0x02]);
    let cases = [
        ("rejection", response(2, Some(token.as_slice()))),
        ("waiting", response(3, Some(token.as_slice()))),
        ("no token", response(0, None)),
        ("altered time", altered_time),
        ("altered status", altered_status),
    ];
    for (name, der) in cases {
        let mut bundle = fake.bundle_json();
        bundle["verificationMaterial"]["timestampVerificationData"]["rfc3161Timestamps"][0]
            ["signedTimestamp"] = json!(b64(&der));
        let result = fake.verify_bundle(&bundle);
        assert!(
            matches!(result, Err(VerifyError::Timestamp(_))),
            "{name}: {result:?}"
        );
    }
}

/// Several log entries: each one is checked, a repeated one changes nothing,
/// and an entry from a log the root does not know fails the whole bundle.
#[test]
fn several_log_entries() {
    let fake = Fake::new();
    let mut bundle = fake.bundle_json();
    let first = bundle["verificationMaterial"]["tlogEntries"][0].clone();
    bundle["verificationMaterial"]["tlogEntries"] = json!([first, first]);
    assert_eq!(fake.verify_bundle(&bundle).unwrap().signed_at(), SIGNED_AT);

    let mut unknown = first.clone();
    unknown["logId"]["keyId"] = json!(b64(&[7; 32]));
    bundle["verificationMaterial"]["tlogEntries"] = json!([first, unknown]);
    let result = fake.verify_bundle(&bundle);
    assert!(
        matches!(result, Err(VerifyError::TransparencyLog(_))),
        "{result:?}"
    );
}

/// An entry without a signed entry timestamp (Rekor v2) beside one with it,
/// and no RFC 3161 timestamp: the v2 log's key must have been valid at the
/// other entry's signed time, not left unchecked.
#[test]
fn every_logs_key_must_be_valid_at_a_proven_time() {
    let v2 = Fake {
        checkpoint_signer: REKOR_V2,
        ..Fake::v2()
    };
    let v2_entry = v2.bundle_json()["verificationMaterial"]["tlogEntries"][0].clone();
    let current = json!({"start": "2025-01-01T00:00:00Z"});
    let retired = json!({"start": "2025-01-01T00:00:00Z", "end": "2026-05-01T00:00:00Z"});
    for (log2_valid_for, accepted) in [(current, true), (retired, false)] {
        let fake = Fake {
            timestamp_signer: None,
            log2_valid_for,
            ..Fake::new()
        };
        let mut bundle = fake.bundle_json();
        bundle["verificationMaterial"]["tlogEntries"]
            .as_array_mut()
            .unwrap()
            .push(v2_entry.clone());
        let result = fake.verify_bundle(&bundle);
        if accepted {
            assert_eq!(result.unwrap().signed_at(), SIGNED_AT);
        } else {
            assert!(
                matches!(result, Err(VerifyError::TransparencyLog(_))),
                "{result:?}"
            );
        }
    }
}

#[test]
fn malformed_lists_are_refused_even_when_signed() {
    let line = format!("{}  a\n", "ab".repeat(32));
    for sums in [
        format!("{line}{line}"),
        format!("{}  a\n", "AB".repeat(32)),
        format!("{} *a\n", "ab".repeat(32)),
        "not a list\n".to_string(),
    ] {
        let fake = Fake {
            sums: sums.clone().into_bytes(),
            ..Fake::new()
        };
        assert!(
            matches!(fake.verify(), Err(VerifyError::SumsFormat(_))),
            "{sums:?}"
        );
    }
}

#[test]
fn tampering_is_refused() {
    let fake = Fake::new();
    let bundle = fake.bundle();

    let mut sums = fake.sums.clone();
    sums[5] ^= 0x01;
    assert!(matches!(
        verify_sums(&sums, &bundle, &identity(), &fake.root()),
        Err(VerifyError::Signature)
    ));

    let mut json = fake.bundle_json();
    json["messageSignature"]["messageDigest"]["digest"] = json!(b64(&[0u8; 32]));
    assert!(matches!(
        fake.verify_bundle(&json),
        Err(VerifyError::Signature)
    ));

    // A valid signature by the same key over other bytes, everywhere.
    let mut json = fake.bundle_json();
    json["messageSignature"]["signature"] = json!(b64(&sign(LEAF, b"other")));
    json["messageSignature"]
        .as_object_mut()
        .unwrap()
        .remove("messageDigest");
    assert!(matches!(
        fake.verify_bundle(&json),
        Err(VerifyError::Signature)
    ));
}

#[test]
fn unsupported_bundles() {
    let fake = Fake::new();
    let edits: [fn(&mut Value); 9] = [
        |b| b["mediaType"] = json!("application/vnd.dev.sigstore.bundle.v0.4+json"),
        |b| b["dsseEnvelope"] = json!({"payload": ""}),
        |b| {
            b.as_object_mut().unwrap().remove("messageSignature");
        },
        |b| b["verificationMaterial"]["publicKey"] = json!({"hint": "key"}),
        // No log entry, though the bundle has a valid RFC 3161 timestamp.
        |b| b["verificationMaterial"]["tlogEntries"] = json!([]),
        |b| b["verificationMaterial"]["certificate"]["rawBytes"] = json!("not base64!"),
        |b| b["messageSignature"]["messageDigest"]["algorithm"] = json!("SHA2_384"),
        // More log entries or timestamps than any signer writes.
        |b| {
            let entries = &mut b["verificationMaterial"]["tlogEntries"];
            *entries = Value::Array(vec![entries[0].clone(); 9]);
        },
        |b| {
            let data = &mut b["verificationMaterial"]["timestampVerificationData"];
            let list = &mut data["rfc3161Timestamps"];
            *list = Value::Array(vec![list[0].clone(); 9]);
        },
    ];
    for (index, edit) in edits.iter().enumerate() {
        let mut bundle = fake.bundle_json();
        edit(&mut bundle);
        let result = fake.verify_bundle(&bundle);
        assert!(
            matches!(result, Err(VerifyError::BundleFormat(_))),
            "case {index}: {result:?}"
        );
    }
}

#[test]
fn the_embedded_root_trusts_no_fake_release() {
    let fake = Fake::new();
    let embedded = TrustRoot::embedded().unwrap();
    assert!(verify_sums(&fake.sums, &fake.bundle(), &identity(), &embedded).is_err());
}
