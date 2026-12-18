//! The published NeuroWatch Motion and NeuroWatch Detect releases, verified
//! with the pinned trust root, and every way of tampering with them refused.

// Test helpers may unwrap, index and panic: clippy.toml allows these only
// inside `#[test]` functions, not in the helpers they call.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::path::PathBuf;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use nw_release_verify::{
    verify_sums, ReleaseIdentity, SignedSums, TrustRoot, VerifyError, DEFAULT_WORKFLOW, SUMS_LIMIT,
};
use serde_json::{json, Value};

const MOTION: &str = "ttheekw/Neurowatch-Motion";
const DETECT: &str = "ttheekw/Neurowatch-Detector";

/// Every signed release in `tests/fixtures`: repository, tag, directory.
const SIGNED: &[(&str, &str, &str)] = &[
    (MOTION, "v0.3.2", "motion-v0.3.2"),
    (MOTION, "v0.3.1", "motion-v0.3.1"),
    (MOTION, "v0.3.0", "motion-v0.3.0"),
    (MOTION, "v0.2.3", "motion-v0.2.3"),
    (DETECT, "v0.2.2", "detect-v0.2.2"),
    (DETECT, "v0.2.1", "detect-v0.2.1"),
    (DETECT, "v0.2.0", "detect-v0.2.0"),
    (DETECT, "v0.1.1", "detect-v0.1.1"),
];

fn path(dir: &str, file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(dir)
        .join(file)
}

fn read(dir: &str, file: &str) -> Vec<u8> {
    let path = path(dir, file);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn read_sums(dir: &str) -> Vec<u8> {
    read(dir, "SHA256SUMS")
}

fn read_bundle(dir: &str) -> Value {
    serde_json::from_slice(&read(dir, "SHA256SUMS.sigstore.json")).unwrap()
}

fn root() -> TrustRoot {
    TrustRoot::embedded().unwrap()
}

fn id(repository: &str, tag: &str) -> ReleaseIdentity {
    ReleaseIdentity::release(repository, tag).unwrap()
}

fn verify(
    sums: &[u8],
    bundle: &Value,
    identity: &ReleaseIdentity,
) -> Result<SignedSums, VerifyError> {
    verify_sums(
        sums,
        &serde_json::to_vec(bundle).unwrap(),
        identity,
        &root(),
    )
}

/// Motion v0.3.2: the release tampering tests start from.
fn motion() -> (Vec<u8>, Value, ReleaseIdentity) {
    (
        read_sums("motion-v0.3.2"),
        read_bundle("motion-v0.3.2"),
        id(MOTION, "v0.3.2"),
    )
}

fn entry(bundle: &mut Value) -> &mut Value {
    &mut bundle["verificationMaterial"]["tlogEntries"][0]
}

/// The bundle's first RFC 3161 timestamp, as sent (base64 in the JSON).
fn timestamp_field(bundle: &mut Value) -> &mut Value {
    &mut bundle["verificationMaterial"]["timestampVerificationData"]["rfc3161Timestamps"][0]
        ["signedTimestamp"]
}

fn timestamp_der(bundle: &mut Value) -> Vec<u8> {
    STANDARD
        .decode(timestamp_field(bundle).as_str().unwrap())
        .unwrap()
}

fn set_timestamp(bundle: &mut Value, der: &[u8]) {
    *timestamp_field(bundle) = json!(STANDARD.encode(der));
}

fn flip_base64(value: &mut Value, index: usize) {
    let mut bytes = STANDARD.decode(value.as_str().unwrap()).unwrap();
    let index = index.min(bytes.len() - 1);
    bytes[index] ^= 0x01;
    *value = json!(STANDARD.encode(bytes));
}

#[test]
fn every_signed_release_verifies() {
    for &(repository, tag, dir) in SIGNED {
        let bytes = read_sums(dir);
        let signed = verify(&bytes, &read_bundle(dir), &id(repository, tag))
            .unwrap_or_else(|e| panic!("{dir}: {e}"));
        assert!(signed.entries().count() > 0, "{dir}");
        // Signed after Sigstore's current roots, before this test was written.
        assert!(
            (1_700_000_000..1_800_000_000).contains(&signed.signed_at()),
            "{dir}: signed at {}",
            signed.signed_at_utc()
        );
        // Every listed digest is the one in the text.
        let text = String::from_utf8(bytes).unwrap();
        for (name, digest) in signed.entries() {
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            assert!(text.contains(&format!("{hex}  {name}\n")), "{dir}: {name}");
        }
    }
}

#[test]
fn an_unsigned_release_is_refused() {
    assert!(path("motion-v0.2.1", "SHA256SUMS").exists());
    assert!(!path("motion-v0.2.1", "SHA256SUMS.sigstore.json").exists());
    let result = verify_sums(
        &read_sums("motion-v0.2.1"),
        b"",
        &id(MOTION, "v0.2.1"),
        &root(),
    );
    assert!(
        matches!(result, Err(VerifyError::BundleFormat(_))),
        "{result:?}"
    );
}

#[test]
fn a_changed_checksum_list_is_refused() {
    let (mut sums, bundle, identity) = motion();
    sums[10] ^= 0x01;
    assert_eq!(
        verify(&sums, &bundle, &identity),
        Err(VerifyError::Signature)
    );
    let (mut sums, _, _) = motion();
    sums.extend_from_slice(
        b"0000000000000000000000000000000000000000000000000000000000000000  extra\n",
    );
    assert_eq!(
        verify(&sums, &bundle, &identity),
        Err(VerifyError::Signature)
    );
}

#[test]
fn a_changed_signature_is_refused() {
    let (sums, mut bundle, identity) = motion();
    flip_base64(&mut bundle["messageSignature"]["signature"], 40);
    assert_eq!(
        verify(&sums, &bundle, &identity),
        Err(VerifyError::Signature)
    );
}

#[test]
fn another_releases_certificate_is_refused() {
    let (sums, mut bundle, identity) = motion();
    let other = read_bundle("detect-v0.2.2");
    let material = &mut bundle["verificationMaterial"];
    let other_material = &other["verificationMaterial"];
    for field in ["certificate", "x509CertificateChain"] {
        if !other_material[field].is_null() {
            material[field] = other_material[field].clone();
        }
    }
    assert_eq!(
        verify(&sums, &bundle, &identity),
        Err(VerifyError::Signature)
    );
}

#[test]
fn another_releases_log_entry_is_refused() {
    let (sums, mut bundle, identity) = motion();
    let other = read_bundle("motion-v0.3.1");
    bundle["verificationMaterial"]["tlogEntries"] =
        other["verificationMaterial"]["tlogEntries"].clone();
    let result = verify(&sums, &bundle, &identity);
    assert!(
        matches!(result, Err(VerifyError::TransparencyLog(_))),
        "{result:?}"
    );
}

#[test]
fn removed_or_altered_log_data_is_refused() {
    let (sums, original, identity) = motion();
    let mut cases: Vec<(&str, Value)> = Vec::new();

    let mut bundle = original.clone();
    bundle["verificationMaterial"]["tlogEntries"] = json!([]);
    cases.push(("no entries", bundle));

    let mut bundle = original.clone();
    bundle["verificationMaterial"]
        .as_object_mut()
        .unwrap()
        .remove("tlogEntries");
    cases.push(("entries removed", bundle));

    let mut bundle = original.clone();
    entry(&mut bundle)
        .as_object_mut()
        .unwrap()
        .remove("inclusionProof");
    entry(&mut bundle)
        .as_object_mut()
        .unwrap()
        .remove("inclusionPromise");
    cases.push(("proof and promise removed", bundle));

    let mut bundle = original.clone();
    let body = STANDARD
        .decode(entry(&mut bundle)["canonicalizedBody"].as_str().unwrap())
        .unwrap();
    let mut body: Value = serde_json::from_slice(&body).unwrap();
    body["extra"] = json!(1);
    entry(&mut bundle)["canonicalizedBody"] = json!(STANDARD.encode(body.to_string()));
    cases.push(("body changed", bundle));

    let mut bundle = original.clone();
    entry(&mut bundle)["logId"]["keyId"] = json!(STANDARD.encode([0u8; 32]));
    cases.push(("unknown log", bundle));

    if !original["verificationMaterial"]["tlogEntries"][0]["inclusionProof"].is_null() {
        let mut bundle = original.clone();
        flip_base64(&mut entry(&mut bundle)["inclusionProof"]["rootHash"], 0);
        cases.push(("root hash changed", bundle));

        let mut bundle = original.clone();
        if original["verificationMaterial"]["tlogEntries"][0]["inclusionProof"]["hashes"][0]
            .is_string()
        {
            flip_base64(&mut entry(&mut bundle)["inclusionProof"]["hashes"][0], 0);
            cases.push(("proof hash changed", bundle));
        }

        let mut bundle = original.clone();
        let envelope = entry(&mut bundle)["inclusionProof"]["checkpoint"]["envelope"]
            .as_str()
            .unwrap()
            .to_string();
        let (text, signatures) = envelope.split_once("\n\n").unwrap();
        let changed = format!("{text} \n\n{signatures}");
        entry(&mut bundle)["inclusionProof"]["checkpoint"]["envelope"] = json!(changed);
        cases.push(("checkpoint changed", bundle));

        let mut bundle = original.clone();
        entry(&mut bundle)["inclusionProof"]
            .as_object_mut()
            .unwrap()
            .remove("checkpoint");
        cases.push(("checkpoint removed", bundle));

        let mut bundle = original.clone();
        entry(&mut bundle)
            .as_object_mut()
            .unwrap()
            .remove("inclusionProof");
        cases.push(("proof removed", bundle));
    }

    if !original["verificationMaterial"]["tlogEntries"][0]["inclusionPromise"].is_null() {
        let mut bundle = original.clone();
        let time: i64 = entry(&mut bundle)["integratedTime"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        entry(&mut bundle)["integratedTime"] = json!((time + 1).to_string());
        cases.push(("integrated time changed", bundle));

        let mut bundle = original.clone();
        flip_base64(
            &mut entry(&mut bundle)["inclusionPromise"]["signedEntryTimestamp"],
            30,
        );
        cases.push(("signed entry timestamp changed", bundle));

        let mut bundle = original.clone();
        entry(&mut bundle)
            .as_object_mut()
            .unwrap()
            .remove("inclusionPromise");
        if let Some(material) = bundle["verificationMaterial"].as_object_mut() {
            material.remove("timestampVerificationData");
        }
        cases.push(("no proven time", bundle));
    }

    for (name, bundle) in cases {
        let result = verify(&sums, &bundle, &identity);
        assert!(
            matches!(
                result,
                Err(VerifyError::TransparencyLog(_)
                    | VerifyError::BundleFormat(_)
                    | VerifyError::Timestamp(_))
            ),
            "{name}: {result:?}"
        );
    }
}

#[test]
fn an_altered_timestamp_is_refused() {
    let (sums, mut bundle, identity) = motion();
    let Some(text) = bundle["verificationMaterial"]["timestampVerificationData"]
        ["rfc3161Timestamps"][0]["signedTimestamp"]
        .as_str()
    else {
        // This release has no RFC 3161 timestamp to alter.
        return;
    };
    let bytes = STANDARD.decode(text).unwrap();
    let token = &mut bundle["verificationMaterial"]["timestampVerificationData"]
        ["rfc3161Timestamps"][0]["signedTimestamp"];
    // Flip a byte near the end: inside the signature.
    flip_base64(token, bytes.len() - 10);
    let result = verify(&sums, &bundle, &identity);
    assert!(
        matches!(result, Err(VerifyError::Timestamp(_))),
        "{result:?}"
    );
}

/// Regression: every published bundle carries a whole RFC 3161
/// `TimeStampResp` (`SEQUENCE { SEQUENCE { INTEGER 0 }, token }`), which was
/// refused as "unexpected element". Each timestamp also proves the signing
/// time on its own, without the log's signed entry timestamp.
#[test]
fn timestamp_responses_verify() {
    for &(repository, tag, dir) in SIGNED {
        let (sums, mut bundle, identity) = (read_sums(dir), read_bundle(dir), id(repository, tag));
        let der = timestamp_der(&mut bundle);
        // A long-form outer SEQUENCE, then PKIStatusInfo with status granted.
        assert_eq!(der[..2], [0x30, 0x82], "{dir}");
        assert_eq!(der[4..9], [0x30, 0x03, 0x02, 0x01, 0x00], "{dir}");

        let with_log_time = verify(&sums, &bundle, &identity)
            .unwrap_or_else(|e| panic!("{dir}: {e}"))
            .signed_at();
        entry(&mut bundle)
            .as_object_mut()
            .unwrap()
            .remove("inclusionPromise");
        let by_timestamp = verify(&sums, &bundle, &identity)
            .unwrap_or_else(|e| panic!("{dir} without its signed entry timestamp: {e}"))
            .signed_at();
        // The earliest proven time was taken; the timestamp's is close to it.
        assert!(
            (0..=600).contains(&(by_timestamp - with_log_time)),
            "{dir}: {with_log_time} then {by_timestamp}"
        );
    }
}

#[test]
fn a_timestamp_that_was_not_granted_is_refused() {
    let (sums, mut bundle, identity) = motion();
    let mut der = timestamp_der(&mut bundle);
    assert_eq!(der[4..9], [0x30, 0x03, 0x02, 0x01, 0x00]);
    der[8] = 2; // rejection
    set_timestamp(&mut bundle, &der);
    let result = verify(&sums, &bundle, &identity);
    assert!(
        matches!(result, Err(VerifyError::Timestamp(_))),
        "{result:?}"
    );
}

#[test]
fn an_altered_timestamp_time_is_refused() {
    let (sums, mut bundle, identity) = motion();
    let mut der = timestamp_der(&mut bundle);
    // The token's GeneralizedTime (tag 0x18, "YYYYMMDDhhmmss[.f]Z"): the
    // first one in the response. Change its seconds.
    let at = der
        .windows(4)
        .position(|w| w[0] == 0x18 && (15..=24).contains(&w[1]) && w[2..4] == *b"20")
        .unwrap();
    assert!(der[at + 2..at + 16].iter().all(u8::is_ascii_digit));
    let second = at + 2 + 13;
    der[second] = if der[second] == b'0' { b'1' } else { b'0' };
    set_timestamp(&mut bundle, &der);

    let result = verify(&sums, &bundle, &identity);
    assert!(
        matches!(result, Err(VerifyError::Timestamp(_))),
        "{result:?}"
    );
    // Also when the timestamp is the only proven time.
    entry(&mut bundle)
        .as_object_mut()
        .unwrap()
        .remove("inclusionPromise");
    let result = verify(&sums, &bundle, &identity);
    assert!(
        matches!(result, Err(VerifyError::Timestamp(_))),
        "{result:?}"
    );
}

#[test]
fn other_identities_are_refused() {
    let (sums, bundle, _) = motion();
    let others = [
        // Another repository: Detect's identity on Motion's release.
        ReleaseIdentity::release(DETECT, "v0.3.2").unwrap(),
        ReleaseIdentity::release("someone/Neurowatch-Motion", "v0.3.2").unwrap(),
        // Another workflow.
        ReleaseIdentity::new(MOTION, ".github/workflows/ci.yml", "v0.3.2").unwrap(),
        // A tag other than the one in the certificate.
        ReleaseIdentity::release(MOTION, "v0.3.1").unwrap(),
        ReleaseIdentity::release(MOTION, "v0.3.20").unwrap(),
    ];
    for identity in others {
        let result = verify(&sums, &bundle, &identity);
        assert!(
            matches!(result, Err(VerifyError::IdentityMismatch(_))),
            "{}: {result:?}",
            identity.subject()
        );
    }

    // Detect's release with Motion's identity.
    let result = verify(
        &read_sums("detect-v0.2.2"),
        &read_bundle("detect-v0.2.2"),
        &id(MOTION, "v0.2.2"),
    );
    assert!(
        matches!(result, Err(VerifyError::IdentityMismatch(_))),
        "{result:?}"
    );
}

#[test]
fn branches_and_prereleases_cannot_be_asked_for() {
    for tag in [
        "main",
        "refs/heads/main",
        "v0.3.2-rc.1",
        "v0.3.2-beta",
        "0.3.2",
    ] {
        assert!(matches!(
            ReleaseIdentity::new(MOTION, DEFAULT_WORKFLOW, tag),
            Err(VerifyError::InvalidIdentity(_))
        ));
    }
}

#[test]
fn other_trust_roots_are_refused() {
    let (sums, bundle, identity) = motion();
    let embedded: Value = serde_json::from_str(include_str!("../trust/trusted_root.json")).unwrap();

    // Empty roots do not load.
    let mut empty = embedded.clone();
    empty["certificateAuthorities"] = json!([]);
    assert!(TrustRoot::from_json(empty.to_string().as_bytes()).is_err());
    let mut empty = embedded.clone();
    empty["tlogs"] = json!([]);
    assert!(TrustRoot::from_json(empty.to_string().as_bytes()).is_err());

    // A root whose certificate authority is someone else's.
    let mut foreign = embedded.clone();
    foreign["certificateAuthorities"] = embedded["timestampAuthorities"].clone();
    if foreign["certificateAuthorities"]
        .as_array()
        .is_some_and(|list| !list.is_empty())
    {
        let root = TrustRoot::from_json(foreign.to_string().as_bytes()).unwrap();
        let result = verify_sums(
            &sums,
            &serde_json::to_vec(&bundle).unwrap(),
            &identity,
            &root,
        );
        assert!(
            matches!(result, Err(VerifyError::Certificate(_))),
            "{result:?}"
        );
    }

    // A root whose transparency log is someone else's: the CT logs' keys.
    let mut foreign = embedded.clone();
    foreign["tlogs"] = embedded["ctlogs"].clone();
    if let Ok(root) = TrustRoot::from_json(foreign.to_string().as_bytes()) {
        let result = verify_sums(
            &sums,
            &serde_json::to_vec(&bundle).unwrap(),
            &identity,
            &root,
        );
        assert!(
            matches!(result, Err(VerifyError::TransparencyLog(_))),
            "{result:?}"
        );
    }
}

#[test]
fn oversized_and_missing_inputs_are_refused() {
    let (_, bundle, identity) = motion();
    let big = vec![b'a'; SUMS_LIMIT + 1];
    assert_eq!(
        verify(&big, &bundle, &identity),
        Err(VerifyError::SumsTooLarge)
    );
    let result = verify_sums(&read_sums("motion-v0.3.2"), b"", &identity, &root());
    assert!(matches!(result, Err(VerifyError::BundleFormat(_))));
    let result = verify_sums(&read_sums("motion-v0.3.2"), b"{}", &identity, &root());
    assert!(matches!(result, Err(VerifyError::BundleFormat(_))));
}
