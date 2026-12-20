//! Shared test vectors for the device-trust formats.
//!
//! Everything here comes from fixed keys and fixed random values, so the
//! files are reproducible byte for byte. An ignored test writes them to
//! `cloud/link/fixtures/`; normal tests check that they match the generator
//! and verify every positive and negative case read back from the files,
//! the way another implementation reading them would.
//!
//! Regenerate with:
//! `cargo test -p nw-backend write_device_trust_fixtures -- --ignored`

use std::path::PathBuf;
use std::time::Instant;

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};

use super::envelope::{
    self, open_reply, open_request, InnerRequest, OpenContext, Recipient, ReplyOutcome, ReplyTo,
    SignedFields, VerifiedRequest,
};
use super::log::{
    entry_hash, genesis_hash, Anchor, AnchorComparison, DeviceLog, DeviceTrustProof, HeadStatement,
    ListId, LogEntry, LogOrigin,
};
use super::methods::{ListedDevice, PairResult};
use super::ops::{self, AddTarget, DeviceState, OpSigner, Operation, SignedOp, Target};
use super::pairing::{
    confirm_mac, device_record_bytes, pairing_mac, PairingCodeState, PairingDevice, PairingRequest,
    PairingSecret, PAIRING_REFUSED,
};
use super::roles::PAIR_METHOD;
use super::sealing_key::{
    SealingKey, SealingKeyStatement, SealingKeys, DAY_SECS, MAX_STATEMENT_LIFETIME_SECS,
};
use super::wire::{self, FingerprintType};
use super::{DeviceKind, DeviceRole};

pub(super) const NODE: &str = "6ba7b810-9dad-11d1-80b4-00c04fd430c8";
pub(super) const TENANT: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
/// 2026-09-21T14:13:20Z.
pub(super) const NOW: u64 = 1_790_000_000;
pub(super) const SEAL_GEN: u32 = 3;
pub(super) const SEAL_SECRET: [u8; 32] = [17; 32];
pub(super) const REQUEST_ID: &str = "0123456789abcdef0123456789abcdef";
pub(super) const RN: [u8; 16] = [7; 16];
pub(super) const REPLY_SCALAR: [u8; 32] = [5; 32];
const PAIR_SECRET: [u8; 10] = [0x8f, 0x3a, 0x51, 0x07, 0xc2, 0x9e, 0x64, 0x1d, 0xb5, 0x20];
/// The current list of the recorder in every fixture.
pub(super) const LIST: ListId = [0x1c; 16];
/// The list it had before a local reset.
pub(super) const EARLIER_LIST: ListId = [0x1b; 16];

// Key seeds.
pub(super) const IK: u8 = 9;
pub(super) const OTHER_IK: u8 = 10;
pub(super) const OWNER: u8 = 21;
pub(super) const ADMIN: u8 = 22;
pub(super) const VIEWER: u8 = 23;
pub(super) const PHONE: u8 = 24;
pub(super) const EXPIRED: u8 = 25;
pub(super) const REVOKED: u8 = 26;
pub(super) const RECOVERY: u8 = 27;
pub(super) const UNKNOWN: u8 = 28;
const PAIRED: u8 = 29;
/// The viewer's assistant (`kind: "mcp"`), approved by the viewer.
pub(super) const ASSISTANT: u8 = 30;

pub(super) fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

pub(super) fn public(seed: u8) -> [u8; 32] {
    key(seed).verifying_key().to_bytes()
}

pub(super) fn ik() -> SigningKey {
    key(IK)
}

pub(super) fn ik_pub() -> [u8; 32] {
    public(IK)
}

pub(super) fn sealing_key() -> SealingKey {
    SealingKey::from_secret(SEAL_GEN, SEAL_SECRET, NOW).unwrap()
}

/// A fixed `op_id` per label.
pub(super) fn op_id(label: &str) -> [u8; 16] {
    let hash = wire::sha256(&[b"op-id:", label.as_bytes()]);
    let mut id = [0u8; 16];
    id.copy_from_slice(&hash[..16]);
    id
}

/// An operation on this recorder, issued at `at`, valid for an hour.
pub(super) fn op_at(label: &str, signer: OpSigner, target: Target, at: u64) -> Operation {
    Operation {
        op_id: op_id(label),
        node: NODE.to_owned(),
        node_key: ops::node_key(&ik_pub()),
        tenant: TENANT.to_owned(),
        list: LIST,
        iat: at,
        exp: at + 3600,
        signer,
        target,
    }
}

/// [`op_at`] issued a minute ago.
pub(super) fn op(label: &str, signer: OpSigner, target: Target) -> Operation {
    op_at(label, signer, target, NOW - 60)
}

pub(super) fn add(seed: u8, kind: DeviceKind, user: &str, role: Option<DeviceRole>) -> Target {
    add_key(public(seed), kind, user, role)
}

pub(super) fn add_key(
    public: [u8; 32],
    kind: DeviceKind,
    user: &str,
    role: Option<DeviceRole>,
) -> Target {
    Target::Add(AddTarget {
        public,
        kind,
        user_id: user.to_owned(),
        role,
        label: format!("{} of {user}", kind.as_str()),
        policy: Value::Null,
        expires_at: None,
    })
}

/// An assistant policy (version 1).
pub(super) fn assistant_policy(methods: &[&str], pictures: bool) -> Value {
    json!({"v": 1, "methods": methods, "allow_pictures": pictures, "camera_ids": null})
}

/// What the setup's assistant may do.
fn setup_assistant_policy() -> Value {
    assistant_policy(&["camera.list", "events.get", "events.list"], false)
}

/// `add` of an assistant of `user` with `policy`, until `expires_at`.
pub(super) fn add_assistant(
    seed: u8,
    user: &str,
    role: DeviceRole,
    policy: Value,
    expires_at: u64,
) -> Target {
    let mut target = add(seed, DeviceKind::Mcp, user, Some(role));
    if let Target::Add(add) = &mut target {
        add.policy = policy;
        add.expires_at = Some(expires_at);
    }
    target
}

pub(super) fn device(seed: u8) -> OpSigner {
    OpSigner::Device(public(seed))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    wire::hex(bytes)
}

pub(super) fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn rfc3339(unix: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp(unix as i64)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn text(value: &Value, key: &str) -> String {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is not a string"))
        .to_owned()
}

fn number(value: &Value, key: &str) -> u64 {
    value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key} is not a number"))
}

fn bytes<const N: usize>(value: &Value, key: &str) -> [u8; N] {
    wire::unb64_array(&text(value, key)).unwrap()
}

fn cases<'a>(value: &'a Value, key: &str) -> &'a Vec<Value> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is not a list"))
}

// The files.

type Generator = fn() -> Value;

pub(super) const FIXTURES: [(&str, Generator); 7] = [
    ("fingerprint-v1.json", fingerprint_vectors),
    ("sealing-key-v1.json", sealing_key_vectors),
    ("sealed-request-v2.json", sealed_request_vectors),
    ("device-op-v1.json", device_op_vectors),
    ("device-log-v1.json", device_log_vectors),
    ("pairing-v1.json", pairing_vectors),
    ("config-pull-v2.json", config_pull_vectors),
];

pub(super) fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/cloud/link/fixtures")
        .join(name)
}

/// A fixture file, read when the test runs (so the generator can run
/// before the files exist).
pub(super) fn read_fixture(name: &str) -> Value {
    let path = fixture_path(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{name}: {error}; regenerate with: \
             cargo test -p nw-backend write_device_trust_fixtures -- --ignored"
        )
    });
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name} is not JSON: {error}"))
}

#[test]
#[ignore = "writes the shared device-trust fixtures"]
fn write_device_trust_fixtures() {
    for (name, generate) in FIXTURES {
        let text = serde_json::to_string_pretty(&generate()).unwrap() + "\n";
        std::fs::write(fixture_path(name), text).unwrap();
    }
}

#[test]
fn device_trust_fixtures_match_the_generator() {
    for (name, generate) in FIXTURES {
        assert_eq!(
            read_fixture(name),
            generate(),
            "{name} is out of date; regenerate with: \
             cargo test -p nw-backend write_device_trust_fixtures -- --ignored"
        );
    }
}

#[test]
fn fingerprint_fixture_verifies() {
    check_fingerprints(&read_fixture("fingerprint-v1.json"));
}

#[test]
fn sealing_key_fixture_verifies() {
    check_sealing_key(&read_fixture("sealing-key-v1.json"));
}

#[test]
fn sealed_request_fixture_verifies() {
    check_sealed_request(&read_fixture("sealed-request-v2.json"));
}

#[test]
fn device_op_fixture_verifies() {
    check_device_ops(&read_fixture("device-op-v1.json"));
}

#[test]
fn device_log_fixture_verifies() {
    check_device_log(&read_fixture("device-log-v1.json"));
}

/// `device-log-v1.json` stands for logs recorders have stored: every later
/// version must rebuild it to the same head, whatever its admission policy
/// becomes. Never regenerate its entries; a change to the replay rules
/// needs a new operation version instead.
#[test]
fn the_stored_device_log_always_rebuilds() {
    let v = read_fixture("device-log-v1.json");
    let entries = log_entries_of(&v["entries"]);
    let log = DeviceLog::rebuild(
        &text(&v, "node_id"),
        &bytes(&v, "ik_public"),
        &text(&v, "tenant"),
        bytes(&v, "list_id"),
        &entries,
    )
    .unwrap();
    assert_eq!(wire::b64(&log.head()), text(&v, "head"));
    assert_eq!(log.seq(), number(&v, "seq"));
    // Each entry was replayed at its stored time.
    assert_eq!(
        log.state().highest_time(),
        entries.last().unwrap().applied_at
    );
}

#[test]
fn pairing_fixture_verifies() {
    check_pairing(&read_fixture("pairing-v1.json"));
}

#[test]
fn config_pull_fixture_verifies() {
    check_config_pull(&read_fixture("config-pull-v2.json"));
}

#[test]
fn the_checks_pass_on_freshly_generated_vectors() {
    // The same checks without the files, so a wrong generator shows up
    // even before the files are written.
    check_fingerprints(&fingerprint_vectors());
    check_sealing_key(&sealing_key_vectors());
    check_sealed_request(&sealed_request_vectors());
    check_device_ops(&device_op_vectors());
    check_device_log(&device_log_vectors());
    check_pairing(&pairing_vectors());
    check_config_pull(&config_pull_vectors());
}

// fingerprint-v1.json

pub(super) fn fingerprint_vectors() -> Value {
    let keys = [
        (FingerprintType::RecorderEd25519, ik_pub()),
        (FingerprintType::DeviceEd25519, public(OWNER)),
        (
            FingerprintType::BackupX25519,
            wire::x25519_public(&[31; 32]),
        ),
        (FingerprintType::RecoveryEd25519, public(RECOVERY)),
    ];
    let keys: Vec<Value> = keys
        .iter()
        .map(|(ty, public)| {
            let hash = wire::fp_hash(*ty, public);
            json!({
                "type": ty.as_str(),
                "public": wire::b64(public),
                "hash_hex": hex(&hash),
                "fingerprint": wire::fingerprint(*ty, public),
                "first_128_bits": wire::crockford_encode_bits(&hash, 128),
            })
        })
        .collect();
    let crockford: Vec<Value> = [
        (vec![0x00], 8),
        (vec![0xff], 8),
        (vec![0xff, 0xff], 12),
        (vec![0x12, 0x34, 0x56, 0x78, 0x9a], 40),
        (PAIR_SECRET.to_vec(), 80),
    ]
    .iter()
    .map(|(bytes, bits)| {
        json!({
            "bytes_hex": hex(bytes),
            "bits": bits,
            "text": wire::crockford_encode_bits(bytes, *bits),
        })
    })
    .collect();
    let lp: Vec<Value> = [Vec::new(), b"camera.add".to_vec(), vec![0xab; 300]]
        .iter()
        .map(|field| json!({"field_hex": hex(field), "lp_hex": hex(&wire::lp(field).unwrap())}))
        .collect();
    json!({
        "description": "Typed fingerprints. fp = SHA-256(label || type || 0x00 || public key). \
            Shown: the first 100 bits in Crockford base32 (most significant bit first) as four \
            groups of five. Device id: the first 128 bits of the device-ed25519 hash, 26 \
            characters, the last two bits zero.",
        "label_hex": hex(wire::FP_LABEL),
        "alphabet": std::str::from_utf8(wire::CROCKFORD_ALPHABET).unwrap(),
        "keys": keys,
        "device_id": {
            "public": wire::b64(&public(OWNER)),
            "device_id": wire::device_id(&public(OWNER)),
        },
        "crockford": crockford,
        "lp": lp,
    })
}

fn check_fingerprints(v: &Value) {
    for case in cases(v, "keys") {
        let ty = FingerprintType::ALL
            .into_iter()
            .find(|ty| case["type"] == ty.as_str())
            .unwrap();
        let public = wire::unb64(&text(case, "public")).unwrap();
        let hash = wire::fp_hash(ty, &public);
        assert_eq!(hex(&hash), text(case, "hash_hex"));
        let shown = wire::fingerprint(ty, &public);
        assert_eq!(shown, text(case, "fingerprint"));
        assert_eq!(shown.len(), 23);
        assert_eq!(
            wire::crockford_encode_bits(&hash, 128),
            text(case, "first_128_bits")
        );
    }
    let device = &v["device_id"];
    let id = wire::device_id(&bytes(device, "public"));
    assert_eq!(id, text(device, "device_id"));
    assert_eq!(id.len(), 26);
    for case in cases(v, "crockford") {
        let input = unhex(&text(case, "bytes_hex"));
        let bits = number(case, "bits") as usize;
        let encoded = wire::crockford_encode_bits(&input, bits);
        assert_eq!(encoded, text(case, "text"));
        if bits % 8 == 0 && bits % 5 == 0 {
            assert_eq!(wire::crockford_decode(&encoded).unwrap(), input);
        }
    }
    for case in cases(v, "lp") {
        let field = unhex(&text(case, "field_hex"));
        assert_eq!(hex(&wire::lp(&field).unwrap()), text(case, "lp_hex"));
    }
}

// sealing-key-v1.json

pub(super) fn sealing_key_vectors() -> Value {
    let ik = ik();
    let sealing = sealing_key();
    let statement = sealing.statement(&ik, NODE).unwrap();
    let lower = SealingKey::from_secret(SEAL_GEN - 1, [16; 32], NOW - 40 * DAY_SECS)
        .unwrap()
        .statement(&ik, NODE)
        .unwrap();
    let other_node = sealing.statement(&ik, "other-node").unwrap();
    let too_long = SealingKeyStatement::sign(
        &ik,
        NODE,
        &sealing.public(),
        SEAL_GEN,
        NOW,
        NOW + MAX_STATEMENT_LIFETIME_SECS + 1,
    )
    .unwrap();
    let other_ik = sealing.statement(&key(OTHER_IK), NODE).unwrap();
    let mut tampered = statement.to_json();
    tampered["gen"] = json!(SEAL_GEN + 1);
    let mut extra_key = statement.to_json();
    extra_key["note"] = json!("x");
    let mut version = statement.to_json();
    version["v"] = json!(2);
    let negative = |name: &str, statement: Value, now: u64, error: &str| {
        json!({
            "name": name,
            "statement": statement,
            "now": now,
            "min_gen": SEAL_GEN,
            "error": error,
        })
    };
    json!({
        "description": "Sealing-key statement. SK = label || LP(node_id) || seal_pub || \
            u32be(gen) || u64be(not_before) || u64be(not_after); sig = Ed25519(IK, SK). The key \
            file holds u32be(gen) || u64be(created_at) || secret (44 bytes); created_at is the \
            statement's not_before.",
        "node_id": NODE,
        "ik_seed": wire::b64(&[IK; 32]),
        "ik_public": wire::b64(&ik_pub()),
        "seal_secret": wire::b64(&SEAL_SECRET),
        "seal_pub": wire::b64(&sealing.public()),
        "gen": SEAL_GEN,
        "not_before": statement.not_before,
        "not_after": statement.not_after,
        "key_file_hex": hex(&sealing.to_file_bytes()),
        "statement_bytes_hex": hex(&statement.signed_bytes().unwrap()),
        "statement": statement.to_json(),
        "verify": {"now": NOW + 60, "min_gen": SEAL_GEN},
        "negatives": [
            negative("expired", statement.to_json(), statement.not_after, "expired"),
            negative("lower_gen", lower.to_json(), NOW + 60, "gen_too_low"),
            negative("other_node", other_node.to_json(), NOW + 60, "wrong_node"),
            negative("lifetime_over_90_days", too_long.to_json(), NOW + 60, "lifetime"),
            negative("signed_by_another_identity_key", other_ik.to_json(), NOW + 60, "bad_signature"),
            negative("gen_changed_after_signing", tampered, NOW + 60, "bad_signature"),
            negative("unknown_key", extra_key, NOW + 60, "malformed"),
            negative("version_2", version, NOW + 60, "version"),
        ],
    })
}

fn check_sealing_key(v: &Value) {
    let ik_pub: [u8; 32] = bytes(v, "ik_public");
    let node = text(v, "node_id");
    let secret: [u8; 32] = bytes(v, "seal_secret");
    assert_eq!(
        wire::b64(&wire::x25519_public(&secret)),
        text(v, "seal_pub")
    );
    let gen = number(v, "gen") as u32;
    let from_file = SealingKey::from_file_bytes(&unhex(&text(v, "key_file_hex"))).unwrap();
    assert_eq!(from_file.gen(), gen);
    assert_eq!(from_file.created_at(), number(v, "not_before"));
    assert_eq!(wire::b64(&from_file.public()), text(v, "seal_pub"));
    let statement = SealingKeyStatement::from_json(&v["statement"]).unwrap();
    assert_eq!(
        hex(&statement.signed_bytes().unwrap()),
        text(v, "statement_bytes_hex")
    );
    let check = &v["verify"];
    statement
        .verify(
            &ik_pub,
            &node,
            number(check, "now"),
            number(check, "min_gen") as u32,
        )
        .unwrap();
    for case in cases(v, "negatives") {
        let outcome = SealingKeyStatement::from_json(&case["statement"]).and_then(|statement| {
            statement.verify(
                &ik_pub,
                &node,
                number(case, "now"),
                number(case, "min_gen") as u32,
            )
        });
        assert_eq!(
            outcome.map_err(|error| error.code()),
            Err(text(case, "error").as_str()),
            "{}",
            case["name"]
        );
    }
}

// sealed-request-v2.json

/// A log in which the owner's browser was paired locally.
pub(super) fn paired_log() -> DeviceLog {
    let mut log = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    let pairing = op_at(
        "paired-owner",
        OpSigner::Local,
        add(
            OWNER,
            DeviceKind::Browser,
            "user-owner",
            Some(DeviceRole::Owner),
        ),
        NOW - 600,
    );
    log.apply_local(&pairing.to_text(), NOW - 600).unwrap();
    log
}

fn seal_inner(inner_text: &str, method: &str, gen: u32) -> Value {
    envelope::seal_request_with(
        &[3; 32],
        &[4; 12],
        &sealing_key().public(),
        gen,
        NODE,
        method,
        inner_text,
    )
    .unwrap()
    .to_json()
}

/// `p` for `method` signed by `device`, sealed to this recorder, opened
/// and verified as the recorder does.
pub(super) fn verified_request(device: &SigningKey, method: &str, p: &str) -> VerifiedRequest {
    let seal_pub = sealing_key().public();
    let ik_pub = ik_pub();
    let to = Recipient {
        node_id: NODE,
        ik_pub: &ik_pub,
        seal_pub: &seal_pub,
    };
    let fields = SignedFields {
        id: REQUEST_ID,
        rn: RN,
        iat: NOW,
        exp: NOW + 60,
        reply_key: wire::x25519_public(&REPLY_SCALAR),
        p,
    };
    let inner = InnerRequest::sign(device, &to, method, &fields).unwrap();
    let keys = SealingKeys::new(sealing_key(), SEAL_GEN).unwrap();
    let ctx = OpenContext {
        node_id: NODE,
        ik_pub: &ik_pub,
        method,
        request_id: REQUEST_ID,
    };
    let envelope = seal_inner(&inner.to_text(), method, SEAL_GEN);
    open_request(&keys, Instant::now(), &ctx, &envelope)
        .unwrap()
        .verify_signature()
        .unwrap()
}

pub(super) fn sealed_request_vectors() -> Value {
    let device = key(OWNER);
    let seal_pub = sealing_key().public();
    let ik_pub = ik_pub();
    let to = Recipient {
        node_id: NODE,
        ik_pub: &ik_pub,
        seal_pub: &seal_pub,
    };
    let reply_key = wire::x25519_public(&REPLY_SCALAR);
    let p = wire::canonical_text(&json!({
        "name": "Gate",
        "url": "rtsp://10.0.0.5/live",
        "password_b64": "c2VjcmV0",
    }));
    let fields = SignedFields {
        id: REQUEST_ID,
        rn: RN,
        iat: NOW,
        exp: NOW + 120,
        reply_key,
        p: &p,
    };
    let method = "camera.add";
    let inner = InnerRequest::sign(&device, &to, method, &fields).unwrap();
    let message = envelope::request_signing_bytes(&to, method, &fields).unwrap();
    let inner_text = inner.to_text();
    let request = seal_inner(&inner_text, method, SEAL_GEN);

    let head = paired_log().head_statement(&ik(), NOW).unwrap();
    let reply_to = ReplyTo {
        node_id: NODE,
        method,
        request_id: REQUEST_ID,
        reply_key: &reply_key,
    };
    let outcome = ReplyOutcome::Ok(json!({"id": "cam-1", "name": "Gate"}));
    let reply =
        envelope::seal_reply_with(&[11; 32], &[12; 12], &reply_to, &outcome, &head).unwrap();
    let stale = ReplyOutcome::Err {
        error: "The request is stale; retry with the current value.".into(),
        code: "stale".into(),
        rn: Some([8; 16]),
    };
    let reply_stale =
        envelope::seal_reply_with(&[13; 32], &[14; 12], &reply_to, &stale, &head).unwrap();

    // Negatives.
    let other_ik = public(OTHER_IK);
    let for_other_ik = Recipient {
        ik_pub: &other_ik,
        ..to
    };
    let signed_for_other_ik = InnerRequest::sign(&device, &for_other_ik, method, &fields)
        .unwrap()
        .to_text();
    let other_seal = wire::x25519_public(&[18; 32]);
    let for_other_seal = Recipient {
        seal_pub: &other_seal,
        ..to
    };
    let signed_for_other_seal = InnerRequest::sign(&device, &for_other_seal, method, &fields)
        .unwrap()
        .to_text();
    let p_thumbnail = r#"{"id":1}"#;
    let thumbnail_fields = SignedFields {
        p: p_thumbnail,
        ..fields
    };
    let thumbnail_bytes =
        envelope::request_signing_bytes(&to, "events.thumbnail", &thumbnail_fields).unwrap();
    let thumbnails_bytes =
        envelope::request_signing_bytes(&to, "events.thumbnails", &thumbnail_fields).unwrap();
    let signed_for_thumbnails =
        InnerRequest::sign(&device, &to, "events.thumbnails", &thumbnail_fields)
            .unwrap()
            .to_text();
    let p_duplicate = r#"{"name":"Gate","name":"Yard"}"#;
    let duplicate_in_p = InnerRequest::sign(
        &device,
        &to,
        method,
        &SignedFields {
            p: p_duplicate,
            ..fields
        },
    )
    .unwrap()
    .to_text();
    let mut unknown_key = inner.to_json();
    unknown_key["params"] = json!({});
    let unknown_key = wire::canonical_text(&unknown_key);
    let duplicate_inner = format!("{{\"id\":\"{REQUEST_ID}\",{}", &inner_text[1..]);
    let too_long = InnerRequest::sign(
        &device,
        &to,
        method,
        &SignedFields {
            exp: NOW + 301,
            ..fields
        },
    )
    .unwrap()
    .to_text();
    let mut small_order_device = inner.to_json();
    let mut identity = [0u8; 32];
    identity[0] = 1;
    small_order_device["dev"] = json!(wire::b64(&identity));
    let small_order_device = wire::canonical_text(&small_order_device);
    let mut tampered = request.clone();
    let mut ct = wire::unb64(request["ct"].as_str().unwrap()).unwrap();
    ct[0] ^= 1;
    tampered["ct"] = json!(wire::b64(&ct));
    let mut version_1 = request.clone();
    version_1["v"] = json!(1);
    version_1.as_object_mut().unwrap().remove("gen");
    let mut with_requester = request.clone();
    with_requester["requester"] = json!({"role": "owner"});

    let negative = |name: &str, method: &str, request_id: &str, envelope: Value, error: &str| {
        json!({
            "name": name,
            "method": method,
            "request_id": request_id,
            "envelope": envelope,
            "error": error,
        })
    };
    let other_id = "ffffffffffffffffffffffffffffffff";

    // Replies a browser must refuse.
    let reply_json = reply.to_json();
    let mut reply_ct_changed = reply_json.clone();
    let mut reply_ct = wire::unb64(reply_json["ct"].as_str().unwrap()).unwrap();
    reply_ct[0] ^= 1;
    reply_ct_changed["ct"] = json!(wire::b64(&reply_ct));
    let mut reply_version_1 = reply_json.clone();
    reply_version_1["v"] = json!(1);
    let mut reply_extra_key = reply_json.clone();
    reply_extra_key["head"] = head.to_json();
    let reply_negative =
        |name: &str, method: &str, request_id: &str, envelope: Value, error: &str| {
            json!({
                "name": name,
                "method": method,
                "request_id": request_id,
                "envelope": envelope,
                "error": error,
            })
        };
    json!({
        "description": "Sealed request v2 from an approved device, and its sealed reply. \
            Each negative is opened with the method and request id it lists, then its \
            signature is checked; error is the first check that refuses it. Each reply \
            negative is opened with reply_scalar and the method and request id it lists; a \
            reply opens only for its own request id and method, unchanged, as an envelope \
            of exactly v (2), epk, nonce and ct.",
        "node_id": NODE,
        "ik_seed": wire::b64(&[IK; 32]),
        "ik_public": wire::b64(&ik_pub),
        "seal_secret": wire::b64(&SEAL_SECRET),
        "seal_pub": wire::b64(&seal_pub),
        "gen": SEAL_GEN,
        "device_seed": wire::b64(&[OWNER; 32]),
        "device_public": wire::b64(&device.verifying_key().to_bytes()),
        "method": method,
        "request_id": REQUEST_ID,
        "rn": wire::b64(&RN),
        "iat": NOW,
        "exp": NOW + 120,
        "p": p,
        "reply_scalar": wire::b64(&REPLY_SCALAR),
        "reply_key": wire::b64(&reply_key),
        "signed_message_hex": hex(&message),
        "signature": wire::b64(&inner.sig),
        "inner": inner_text,
        "request_ephemeral_scalar": wire::b64(&[3; 32]),
        "request_nonce": wire::b64(&[4; 12]),
        "request_aad_hex": hex(&envelope::request_aad(NODE, method, SEAL_GEN).unwrap()),
        "request": request,
        "head": head.to_json(),
        "reply_ephemeral_scalar": wire::b64(&[11; 32]),
        "reply_nonce": wire::b64(&[12; 12]),
        "reply_aad_hex": hex(&envelope::reply_aad(NODE, method, REQUEST_ID).unwrap()),
        "reply_plaintext": envelope::reply_plaintext(&outcome, &head),
        "reply": reply.to_json(),
        "reply_stale_plaintext": envelope::reply_plaintext(&stale, &head),
        "reply_stale": reply_stale.to_json(),
        "lp_pair": {
            "p": p_thumbnail,
            "events_thumbnail_message_hex": hex(&thumbnail_bytes),
            "events_thumbnails_message_hex": hex(&thumbnails_bytes),
        },
        "negatives": [
            negative("unknown_gen", method, REQUEST_ID, seal_inner(&inner_text, method, SEAL_GEN + 1), "sealing_key_changed"),
            negative("signed_for_another_identity_key", method, REQUEST_ID, seal_inner(&signed_for_other_ik, method, SEAL_GEN), "bad_signature"),
            negative("signed_for_another_sealing_key", method, REQUEST_ID, seal_inner(&signed_for_other_seal, method, SEAL_GEN), "bad_signature"),
            negative("lp_ambiguity_thumbnail_vs_thumbnails", "events.thumbnail", REQUEST_ID, seal_inner(&signed_for_thumbnails, "events.thumbnail", SEAL_GEN), "bad_signature"),
            negative("duplicate_key_in_p", method, REQUEST_ID, seal_inner(&duplicate_in_p, method, SEAL_GEN), "duplicate_key"),
            negative("duplicate_inner_key", method, REQUEST_ID, seal_inner(&duplicate_inner, method, SEAL_GEN), "duplicate_key"),
            negative("unknown_inner_key", method, REQUEST_ID, seal_inner(&unknown_key, method, SEAL_GEN), "inner_malformed"),
            negative("id_differs_from_request_id", method, other_id, request.clone(), "id_mismatch"),
            negative("lifetime_over_300_seconds", method, REQUEST_ID, seal_inner(&too_long, method, SEAL_GEN), "lifetime"),
            negative("small_order_device_key", method, REQUEST_ID, seal_inner(&small_order_device, method, SEAL_GEN), "bad_device_key"),
            negative("ciphertext_changed", method, REQUEST_ID, tampered, "unopenable"),
            negative("opened_as_another_method", "camera.update", REQUEST_ID, request.clone(), "unopenable"),
            negative("version_1_envelope", method, REQUEST_ID, version_1, "malformed"),
            negative("unknown_envelope_key", method, REQUEST_ID, with_requester, "malformed"),
        ],
        "reply_negatives": [
            reply_negative("reply_for_another_request_id", method, other_id, reply_json.clone(), "unopenable"),
            reply_negative("reply_for_another_method", "camera.update", REQUEST_ID, reply_json.clone(), "unopenable"),
            reply_negative("reply_ciphertext_changed", method, REQUEST_ID, reply_ct_changed, "unopenable"),
            reply_negative("reply_version_1", method, REQUEST_ID, reply_version_1, "malformed"),
            reply_negative("reply_with_an_extra_key", method, REQUEST_ID, reply_extra_key, "malformed"),
        ],
    })
}

fn check_sealed_request(v: &Value) {
    let gen = number(v, "gen") as u32;
    let keys = SealingKeys::new(
        SealingKey::from_secret(gen, bytes(v, "seal_secret"), NOW).unwrap(),
        gen,
    )
    .unwrap();
    assert_eq!(wire::b64(&keys.current().public()), text(v, "seal_pub"));
    let ik_pub: [u8; 32] = bytes(v, "ik_public");
    let node = text(v, "node_id");
    let method = text(v, "method");
    let request_id = text(v, "request_id");
    let at = Instant::now();
    let ctx = OpenContext {
        node_id: &node,
        ik_pub: &ik_pub,
        method: &method,
        request_id: &request_id,
    };
    let opened = open_request(&keys, at, &ctx, &v["request"]).unwrap();
    assert_eq!(opened.inner().to_text(), text(v, "inner"));
    assert_eq!(hex(opened.signed_message()), text(v, "signed_message_hex"));
    let verified = opened.verify_signature().unwrap();
    assert_eq!(wire::b64(verified.device()), text(v, "device_public"));
    assert_eq!(wire::b64(verified.rn()), text(v, "rn"));
    assert_eq!(verified.params()["name"], "Gate");
    assert_eq!(
        hex(&envelope::request_aad(&node, &method, gen).unwrap()),
        text(v, "request_aad_hex")
    );

    let reply_scalar: [u8; 32] = bytes(v, "reply_scalar");
    assert_eq!(
        wire::b64(&wire::x25519_public(&reply_scalar)),
        text(v, "reply_key")
    );
    let reply = open_reply(&reply_scalar, &node, &method, &request_id, &v["reply"]).unwrap();
    let expected: Value = serde_json::from_str(&text(v, "reply_plaintext")).unwrap();
    assert_eq!(Value::Object(reply.clone()), expected);
    assert_eq!(reply["ok"], true);
    HeadStatement::from_json(&reply["head"])
        .unwrap()
        .verify(&ik_pub, &node)
        .unwrap();
    // A reply opens only for its own request, method and key.
    let other_id = "f".repeat(32);
    assert!(open_reply(&reply_scalar, &node, &method, &other_id, &v["reply"]).is_err());
    assert!(open_reply(
        &reply_scalar,
        &node,
        "camera.update",
        &request_id,
        &v["reply"]
    )
    .is_err());
    assert!(open_reply(&[6; 32], &node, &method, &request_id, &v["reply"]).is_err());
    let stale = open_reply(
        &reply_scalar,
        &node,
        &method,
        &request_id,
        &v["reply_stale"],
    )
    .unwrap();
    assert_eq!(stale["code"], "stale");
    assert_eq!(stale["rn"], wire::b64(&[8; 16]));

    let pair = &v["lp_pair"];
    assert_ne!(
        text(pair, "events_thumbnail_message_hex"),
        text(pair, "events_thumbnails_message_hex")
    );

    for case in cases(v, "negatives") {
        let method = text(case, "method");
        let request_id = text(case, "request_id");
        let ctx = OpenContext {
            node_id: &node,
            ik_pub: &ik_pub,
            method: &method,
            request_id: &request_id,
        };
        let outcome = open_request(&keys, at, &ctx, &case["envelope"])
            .and_then(|opened| opened.verify_signature());
        assert_eq!(
            outcome.map(|_| ()).map_err(|error| error.code()),
            Err(text(case, "error").as_str()),
            "{}",
            case["name"]
        );
    }
    for case in cases(v, "reply_negatives") {
        let outcome = open_reply(
            &reply_scalar,
            &node,
            &text(case, "method"),
            &text(case, "request_id"),
            &case["envelope"],
        );
        assert_eq!(
            outcome.map(|_| ()).map_err(|error| error.code()),
            Err(text(case, "error").as_str()),
            "{}",
            case["name"]
        );
    }
}

// device-op-v1.json

/// One entry of the device-op fixture's starting list.
struct SetupEntry {
    origin: &'static str,
    o: String,
    sig: Vec<u8>,
    at: u64,
}

fn setup_entries() -> Vec<SetupEntry> {
    let local = |label: &str, target: Target, at: u64| SetupEntry {
        origin: "local",
        o: op_at(label, OpSigner::Local, target, at).to_text(),
        sig: Vec::new(),
        at,
    };
    let mut expiring = add(
        EXPIRED,
        DeviceKind::Browser,
        "user-expired",
        Some(DeviceRole::Viewer),
    );
    if let Target::Add(target) = &mut expiring {
        target.expires_at = Some(NOW - 100);
    }
    let recovery = op_at(
        "setup-recovery",
        device(OWNER),
        add(RECOVERY, DeviceKind::Recovery, "recovery-key", None),
        NOW - 4300,
    )
    .sign(&key(OWNER))
    .unwrap();
    let assistant = op_at(
        "setup-assistant",
        device(VIEWER),
        add_assistant(
            ASSISTANT,
            "user-viewer",
            DeviceRole::Viewer,
            setup_assistant_policy(),
            NOW + 20 * DAY_SECS,
        ),
        NOW - 4200,
    )
    .sign(&key(VIEWER))
    .unwrap();
    vec![
        local(
            "setup-owner",
            add(
                OWNER,
                DeviceKind::Browser,
                "user-owner",
                Some(DeviceRole::Owner),
            ),
            NOW - 5000,
        ),
        local(
            "setup-admin",
            add(
                ADMIN,
                DeviceKind::Browser,
                "user-admin",
                Some(DeviceRole::Admin),
            ),
            NOW - 4900,
        ),
        local(
            "setup-viewer",
            add(
                VIEWER,
                DeviceKind::Browser,
                "user-viewer",
                Some(DeviceRole::Viewer),
            ),
            NOW - 4800,
        ),
        local(
            "setup-phone",
            add(
                PHONE,
                DeviceKind::Phone,
                "user-viewer",
                Some(DeviceRole::Viewer),
            ),
            NOW - 4700,
        ),
        local("setup-expired", expiring, NOW - 4600),
        local(
            "setup-revoked",
            add(
                REVOKED,
                DeviceKind::Browser,
                "user-viewer",
                Some(DeviceRole::Viewer),
            ),
            NOW - 4500,
        ),
        local(
            "setup-revoke",
            Target::Revoke {
                public: public(REVOKED),
            },
            NOW - 4400,
        ),
        SetupEntry {
            origin: "device",
            o: recovery.o,
            sig: recovery.sig.to_vec(),
            at: NOW - 4300,
        },
        SetupEntry {
            origin: "device",
            o: assistant.o,
            sig: assistant.sig.to_vec(),
            at: NOW - 4200,
        },
    ]
}

/// Apply one fixture case or setup entry.
fn apply_case(
    state: &mut DeviceState,
    origin: &str,
    o: &str,
    sig: &str,
    now: u64,
) -> Result<ops::OpOutcome, ops::OpError> {
    match origin {
        "device" => {
            let signed = SignedOp {
                o: o.to_owned(),
                sig: wire::unb64_array(sig).unwrap(),
            };
            state.apply_signed_op(&signed, now)
        }
        "local" => state.apply_local_op(o, now),
        "relay" => state.apply_relay_op(o, now),
        other => panic!("unknown origin {other}"),
    }
}

/// Who signs a matrix case.
#[derive(Clone, Copy)]
enum Who {
    Seed(u8),
    Local,
    Relay,
}

/// Columns of the signer table: owner, admin, viewer, recovery, expired,
/// revoked, unknown, local, relay.
const SIGNERS: [(&str, Who); 9] = [
    ("owner", Who::Seed(OWNER)),
    ("admin", Who::Seed(ADMIN)),
    ("viewer", Who::Seed(VIEWER)),
    ("recovery", Who::Seed(RECOVERY)),
    ("expired", Who::Seed(EXPIRED)),
    ("revoked", Who::Seed(REVOKED)),
    ("unknown", Who::Seed(UNKNOWN)),
    ("local", Who::Local),
    ("relay", Who::Relay),
];

const A: &str = "accept";
const NA: &str = "not_allowed";
const SNA: &str = "signer_not_approved";
const RES: &str = "reserved";
const ROR: &str = "raises_own_role";
const UNK: &str = "unknown_device";
/// Rows in [`matrix`].
const MATRIX_ROWS: usize = 19;

/// The signer table, one row per operation (columns as [`SIGNERS`]).
fn matrix() -> Vec<(&'static str, Target, [&'static str; 9])> {
    use DeviceKind::{Browser, Phone, Recovery};
    use DeviceRole::{Admin, Viewer};
    vec![
        (
            "add_viewer_browser_for_new_user",
            add(51, Browser, "user-new", Some(Viewer)),
            [A, A, NA, A, SNA, SNA, SNA, A, NA],
        ),
        (
            "add_admin_browser_for_new_user",
            add(52, Browser, "user-new", Some(Admin)),
            [A, NA, NA, A, SNA, SNA, SNA, A, NA],
        ),
        (
            "add_viewer_phone_for_the_viewers_user",
            add(53, Phone, "user-viewer", Some(Viewer)),
            [A, A, A, A, SNA, SNA, SNA, A, NA],
        ),
        (
            "add_admin_browser_for_the_admins_user",
            add(54, Browser, "user-admin", Some(Admin)),
            [A, A, NA, A, SNA, SNA, SNA, A, NA],
        ),
        (
            "add_recovery_key",
            add(55, Recovery, "recovery-key-2", None),
            [A, NA, NA, A, SNA, SNA, SNA, NA, NA],
        ),
        (
            "add_mcp_device",
            add_assistant(
                56,
                "user-owner",
                Viewer,
                assistant_policy(&["camera.list"], false),
                NOW + DAY_SECS,
            ),
            [A, NA, NA, NA, SNA, SNA, SNA, A, NA],
        ),
        (
            "add_mcp_device_for_the_viewers_user",
            add_assistant(
                58,
                "user-viewer",
                Viewer,
                assistant_policy(&["events.list"], false),
                NOW + DAY_SECS,
            ),
            [A, NA, A, NA, SNA, SNA, SNA, A, NA],
        ),
        (
            "revoke_viewer_browser",
            Target::Revoke {
                public: public(VIEWER),
            },
            [A, A, A, A, SNA, SNA, SNA, A, A],
        ),
        (
            "revoke_admin_browser",
            Target::Revoke {
                public: public(ADMIN),
            },
            [A, A, NA, A, SNA, SNA, SNA, A, A],
        ),
        (
            "revoke_recovery_key",
            Target::Revoke {
                public: public(RECOVERY),
            },
            [A, NA, NA, A, SNA, SNA, SNA, A, NA],
        ),
        (
            // A key never on the list gets a tombstone; the relay may only
            // take away what is there.
            "revoke_of_unknown_key",
            Target::Revoke { public: public(57) },
            [A, NA, NA, A, SNA, SNA, SNA, A, UNK],
        ),
        (
            "revoke_user_viewer",
            Target::RevokeUser {
                user_id: "user-viewer".into(),
            },
            [A, NA, NA, NA, SNA, SNA, SNA, NA, A],
        ),
        (
            "raise_viewer_to_admin",
            Target::SetRole {
                public: public(VIEWER),
                role: Admin,
            },
            [A, NA, ROR, NA, SNA, SNA, SNA, A, NA],
        ),
        (
            "lower_admin_to_viewer",
            Target::SetRole {
                public: public(ADMIN),
                role: Viewer,
            },
            [A, NA, NA, NA, SNA, SNA, SNA, A, A],
        ),
        (
            "lower_owner_to_admin",
            Target::SetRole {
                public: public(OWNER),
                role: Admin,
            },
            [A, NA, NA, NA, SNA, SNA, SNA, A, A],
        ),
        (
            // Its own user's devices may narrow an assistant's policy.
            "narrow_assistant_policy",
            Target::SetPolicy {
                public: public(ASSISTANT),
                policy: assistant_policy(&["events.list"], false),
            },
            [A, NA, A, NA, SNA, SNA, SNA, A, NA],
        ),
        (
            // Only an owner device or a local admin may widen it.
            "widen_assistant_policy",
            Target::SetPolicy {
                public: public(ASSISTANT),
                policy: assistant_policy(
                    &[
                        "camera.list",
                        "events.get",
                        "events.list",
                        "events.thumbnail",
                    ],
                    true,
                ),
            },
            [A, NA, NA, NA, SNA, SNA, SNA, A, NA],
        ),
        (
            // Only a device of the user who approved it.
            "renew_assistant",
            Target::Renew {
                public: public(ASSISTANT),
                expires_at: NOW + 25 * DAY_SECS,
            },
            [NA, NA, A, NA, SNA, SNA, SNA, NA, NA],
        ),
        (
            "set_backup_key",
            Target::SetBackupKey {
                x25519_pub: wire::x25519_public(&[31; 32]),
                key_fp: wire::fingerprint(
                    FingerprintType::BackupX25519,
                    &wire::x25519_public(&[31; 32]),
                ),
            },
            [RES; 9],
        ),
    ]
}

/// A fixture case: `o` written by `who`.
fn case_json(name: &str, who: Who, operation: &Operation, verdict: &str) -> Value {
    match who {
        Who::Seed(seed) => {
            let signed = operation.sign(&key(seed)).unwrap();
            json!({
                "name": name,
                "origin": "device",
                "o": signed.o,
                "sig": wire::b64(&signed.sig),
                "verdict": verdict,
            })
        }
        Who::Local | Who::Relay => {
            let origin = if matches!(who, Who::Local) {
                "local"
            } else {
                "relay"
            };
            json!({
                "name": name,
                "origin": origin,
                "o": operation.to_text(),
                "sig": "",
                "verdict": verdict,
            })
        }
    }
}

fn signer_of(who: Who) -> OpSigner {
    match who {
        Who::Seed(seed) => device(seed),
        Who::Local => OpSigner::Local,
        Who::Relay => OpSigner::Relay,
    }
}

/// A device-signed case whose `o` text is given as is.
fn raw_case(name: &str, seed: u8, o: String, verdict: &str) -> Value {
    let sig = key(seed).sign(&SignedOp::signing_bytes(&o)).to_bytes();
    json!({"name": name, "origin": "device", "o": o, "sig": wire::b64(&sig), "verdict": verdict})
}

fn special_cases() -> Vec<Value> {
    use DeviceKind::{Browser, Recovery};
    use DeviceRole::{Admin, Owner, Viewer};
    let new_viewer = || add(51, Browser, "user-new", Some(Viewer));
    let owner_op = |label: &str, target: Target| op(label, device(OWNER), target);
    let with_label = |label: String| {
        let mut target = new_viewer();
        if let Target::Add(add) = &mut target {
            add.label = label;
        }
        target
    };
    let mut cases = Vec::new();
    let mut push = |name: &str, who: Who, operation: Operation, verdict: &str| {
        cases.push(case_json(name, who, &operation, verdict));
    };

    let mut replayed = owner_op("special-replayed", new_viewer());
    replayed.op_id = op_id("setup-recovery");
    push(
        "op_id_already_used",
        Who::Seed(OWNER),
        replayed,
        "replayed_op",
    );

    let mut other_node = owner_op("special-other-node", new_viewer());
    other_node.node = "other-node".into();
    push(
        "for_another_recorder",
        Who::Seed(OWNER),
        other_node,
        "wrong_node",
    );

    let mut other_key = owner_op("special-other-key", new_viewer());
    other_key.node_key = ops::node_key(&public(OTHER_IK));
    push(
        "for_another_recorder_key",
        Who::Seed(OWNER),
        other_key,
        "wrong_node_key",
    );

    let mut other_tenant = owner_op("special-other-tenant", new_viewer());
    other_tenant.tenant = "another-tenant".into();
    push(
        "for_another_organisation",
        Who::Seed(OWNER),
        other_tenant,
        "wrong_tenant",
    );

    let mut expired = owner_op("special-expired", new_viewer());
    expired.iat = NOW - 7200;
    expired.exp = NOW - 3600;
    push("granting_op_expired", Who::Seed(OWNER), expired, "expired");

    let mut too_long = owner_op("special-too-long", new_viewer());
    too_long.exp = too_long.iat + ops::MAX_GRANT_LIFETIME_SECS + 1;
    push(
        "granting_op_valid_over_30_days",
        Who::Seed(OWNER),
        too_long,
        "lifetime",
    );

    let mut thirty_days = owner_op("special-30-days", new_viewer());
    thirty_days.exp = thirty_days.iat + ops::MAX_GRANT_LIFETIME_SECS;
    push(
        "granting_op_valid_30_days",
        Who::Seed(OWNER),
        thirty_days,
        "accept",
    );

    // A granting operation may be issued at most a day ahead of the
    // recorder's clock.
    let ahead = |label: &str, by: u64| {
        let mut operation = owner_op(label, new_viewer());
        operation.iat = NOW + by;
        operation.exp = operation.iat + 3600;
        operation
    };
    push(
        "granting_op_issued_over_a_day_ahead",
        Who::Seed(OWNER),
        ahead("special-future-iat", ops::MAX_FUTURE_IAT_SECS + 1),
        "future_iat",
    );
    push(
        "granting_op_issued_a_day_ahead",
        Who::Seed(OWNER),
        ahead("special-day-ahead-iat", ops::MAX_FUTURE_IAT_SECS),
        "accept",
    );
    let mut raise_ahead = owner_op(
        "special-future-raise",
        Target::SetRole {
            public: public(VIEWER),
            role: Admin,
        },
    );
    raise_ahead.iat = NOW + ops::MAX_FUTURE_IAT_SECS + 1;
    raise_ahead.exp = raise_ahead.iat + 3600;
    push(
        "raise_issued_over_a_day_ahead",
        Who::Seed(OWNER),
        raise_ahead,
        "future_iat",
    );

    let mut old_revoke = owner_op(
        "special-old-revoke",
        Target::Revoke {
            public: public(VIEWER),
        },
    );
    old_revoke.iat = NOW - 90 * DAY_SECS;
    old_revoke.exp = NOW - 89 * DAY_SECS;
    push(
        "revoke_never_expires",
        Who::Seed(OWNER),
        old_revoke,
        "accept",
    );

    let mut old_downgrade = op(
        "special-old-downgrade",
        OpSigner::Relay,
        Target::SetRole {
            public: public(ADMIN),
            role: Viewer,
        },
    );
    old_downgrade.iat = NOW - 90 * DAY_SECS;
    old_downgrade.exp = NOW - 89 * DAY_SECS;
    push(
        "relay_downgrade_never_expires",
        Who::Relay,
        old_downgrade,
        "accept",
    );

    let mut old_raise = owner_op(
        "special-old-raise",
        Target::SetRole {
            public: public(VIEWER),
            role: Admin,
        },
    );
    old_raise.iat = NOW - 7200;
    old_raise.exp = NOW - 3600;
    push(
        "raising_a_role_expires",
        Who::Seed(OWNER),
        old_raise,
        "expired",
    );

    // Operations that change nothing are answered no_change: nothing is
    // logged or counted, and the op_id stays unused.
    let revoke_revoked = || Target::Revoke {
        public: public(REVOKED),
    };
    push(
        "local_revoke_twice_logs_nothing",
        Who::Local,
        op(
            "special-local-revoke-twice",
            OpSigner::Local,
            revoke_revoked(),
        ),
        "no_change",
    );
    push(
        "relay_revoke_twice_logs_nothing",
        Who::Relay,
        op(
            "special-relay-revoke-twice",
            OpSigner::Relay,
            revoke_revoked(),
        ),
        "no_change",
    );
    push(
        "owner_revoke_twice_logs_nothing",
        Who::Seed(OWNER),
        owner_op("special-owner-revoke-twice", revoke_revoked()),
        "no_change",
    );
    push(
        "same_role_logs_nothing",
        Who::Seed(OWNER),
        owner_op(
            "special-same-role",
            Target::SetRole {
                public: public(ADMIN),
                role: Admin,
            },
        ),
        "no_change",
    );
    push(
        "revoke_user_without_devices_logs_nothing",
        Who::Seed(OWNER),
        owner_op(
            "special-revoke-user-none",
            Target::RevokeUser {
                user_id: "user-gone".into(),
            },
        ),
        "no_change",
    );

    // Operations for the list as it was before a local reset.
    let mut earlier = owner_op("special-earlier-list", new_viewer());
    earlier.list = EARLIER_LIST;
    push(
        "operation_for_an_earlier_list",
        Who::Seed(OWNER),
        earlier,
        "wrong_list",
    );
    let mut earlier_local = op("special-earlier-list-local", OpSigner::Local, new_viewer());
    earlier_local.list = EARLIER_LIST;
    push(
        "local_operation_for_an_earlier_list",
        Who::Local,
        earlier_local,
        "wrong_list",
    );
    let mut earlier_relay = op(
        "special-earlier-list-relay",
        OpSigner::Relay,
        Target::Revoke {
            public: public(VIEWER),
        },
    );
    earlier_relay.list = EARLIER_LIST;
    push(
        "relay_operation_for_an_earlier_list",
        Who::Relay,
        earlier_relay,
        "wrong_list",
    );

    // Ids are 1 to 64 letters, digits, '-' or '_'.
    push(
        "user_id_with_a_colon",
        Who::Seed(OWNER),
        owner_op(
            "special-user-colon",
            add(51, Browser, "user:new", Some(Viewer)),
        ),
        "invalid_id",
    );
    push(
        "user_id_of_65_characters",
        Who::Seed(OWNER),
        owner_op(
            "special-user-65",
            add(51, Browser, &"u".repeat(65), Some(Viewer)),
        ),
        "invalid_id",
    );
    push(
        "revoke_user_with_a_space",
        Who::Relay,
        op(
            "special-user-space",
            OpSigner::Relay,
            Target::RevokeUser {
                user_id: "user viewer".into(),
            },
        ),
        "invalid_id",
    );
    let mut odd_tenant = owner_op("special-tenant-id", new_viewer());
    odd_tenant.tenant = "tenant/1".into();
    push(
        "tenant_with_a_slash",
        Who::Seed(OWNER),
        odd_tenant,
        "invalid_id",
    );
    let mut odd_node = owner_op("special-node-id", new_viewer());
    odd_node.node = "node&k=x".into();
    push(
        "node_with_an_ampersand",
        Who::Seed(OWNER),
        odd_node,
        "invalid_id",
    );
    push(
        "revoked_key_cannot_be_paired_locally",
        Who::Local,
        op(
            "special-local-readd",
            OpSigner::Local,
            add(REVOKED, Browser, "user-viewer", Some(Viewer)),
        ),
        "tombstoned",
    );
    push(
        "revoked_key_cannot_be_added_by_an_owner",
        Who::Seed(OWNER),
        owner_op(
            "special-owner-readd",
            add(REVOKED, Browser, "user-viewer", Some(Viewer)),
        ),
        "tombstoned",
    );
    push(
        "approved_key_added_again",
        Who::Seed(OWNER),
        owner_op(
            "special-already",
            add(VIEWER, Browser, "user-viewer", Some(Viewer)),
        ),
        "already_active",
    );
    push(
        "revoke_of_unknown_key_by_its_own_signature",
        Who::Seed(UNKNOWN),
        op(
            "special-unknown-self",
            device(UNKNOWN),
            Target::Revoke {
                public: public(UNKNOWN),
            },
        ),
        "signer_not_approved",
    );
    push(
        "label_with_control_character",
        Who::Seed(OWNER),
        owner_op("special-label-bell", with_label("Kitchen\u{7}phone".into())),
        "label",
    );
    push(
        "label_with_direction_override",
        Who::Seed(OWNER),
        owner_op("special-label-bidi", with_label("abc\u{202e}fed".into())),
        "label",
    );
    for (name, c) in [
        ("label_with_soft_hyphen", '\u{00ad}'),
        ("label_with_arabic_letter_mark", '\u{061c}'),
        ("label_with_mongolian_vowel_separator", '\u{180e}'),
        ("label_with_zero_width_space", '\u{200b}'),
        ("label_with_word_joiner", '\u{2060}'),
        ("label_with_invisible_separator", '\u{2063}'),
        ("label_with_deprecated_format_character", '\u{206a}'),
        ("label_with_byte_order_mark", '\u{feff}'),
        ("label_with_interlinear_annotation", '\u{fff9}'),
        ("label_with_tag_character", '\u{e0041}'),
    ] {
        let label = format!("Kitchen{c}phone");
        let operation = owner_op(&format!("special-{name}"), with_label(label));
        push(name, Who::Seed(OWNER), operation, "label");
    }
    push(
        "label_of_65_characters",
        Who::Seed(OWNER),
        owner_op("special-label-65", with_label("a".repeat(65))),
        "label",
    );
    push(
        "label_of_64_characters",
        Who::Seed(OWNER),
        owner_op("special-label-64", with_label("\u{e9}".repeat(64))),
        "accept",
    );
    let mut identity = [0u8; 32];
    identity[0] = 1;
    push(
        "small_order_key",
        Who::Seed(OWNER),
        owner_op(
            "special-small-order",
            add_key(identity, Browser, "user-new", Some(Viewer)),
        ),
        "bad_key",
    );
    let mut with_policy = new_viewer();
    if let Target::Add(add) = &mut with_policy {
        add.policy = json!({"v": 1});
    }
    push(
        "policy_must_be_null",
        Who::Seed(OWNER),
        owner_op("special-policy", with_policy),
        "invalid_target",
    );
    let mut assistant_without_policy =
        add_assistant(56, "user-owner", Viewer, Value::Null, NOW + DAY_SECS);
    push(
        "assistant_without_a_policy",
        Who::Seed(OWNER),
        owner_op(
            "special-assistant-no-policy",
            assistant_without_policy.clone(),
        ),
        "policy",
    );
    if let Target::Add(add) = &mut assistant_without_policy {
        add.policy = json!({"v": 2, "methods": [], "allow_pictures": false, "camera_ids": null});
    }
    push(
        "assistant_policy_of_an_unknown_version",
        Who::Seed(OWNER),
        owner_op("special-assistant-policy-version", assistant_without_policy),
        "policy",
    );
    push(
        "assistant_policy_with_a_method_it_may_never_call",
        Who::Seed(OWNER),
        owner_op(
            "special-assistant-policy-method",
            add_assistant(
                56,
                "user-owner",
                Viewer,
                assistant_policy(&["config.set"], false),
                NOW + DAY_SECS,
            ),
        ),
        "policy",
    );
    let mut assistant_without_expiry = add_assistant(
        56,
        "user-owner",
        Viewer,
        assistant_policy(&["camera.list"], false),
        NOW + DAY_SECS,
    );
    if let Target::Add(add) = &mut assistant_without_expiry {
        add.expires_at = None;
    }
    push(
        "assistant_without_an_expiry",
        Who::Seed(OWNER),
        owner_op("special-assistant-no-expiry", assistant_without_expiry),
        "invalid_target",
    );
    push(
        "assistant_for_more_than_30_days",
        Who::Seed(OWNER),
        owner_op(
            "special-assistant-31-days",
            add_assistant(
                56,
                "user-owner",
                Viewer,
                assistant_policy(&["camera.list"], false),
                NOW + 30 * DAY_SECS + 1,
            ),
        ),
        "expiry",
    );
    push(
        "assistant_signs_nothing",
        Who::Seed(ASSISTANT),
        op(
            "special-assistant-signs",
            device(ASSISTANT),
            Target::Revoke {
                public: public(PHONE),
            },
        ),
        "not_allowed",
    );
    push(
        "renew_to_the_same_expiry",
        Who::Seed(VIEWER),
        op(
            "special-renew-same",
            device(VIEWER),
            Target::Renew {
                public: public(ASSISTANT),
                expires_at: NOW + 20 * DAY_SECS,
            },
        ),
        "no_change",
    );
    push(
        "renew_for_more_than_30_days",
        Who::Seed(VIEWER),
        op(
            "special-renew-31-days",
            device(VIEWER),
            Target::Renew {
                public: public(ASSISTANT),
                expires_at: NOW + 30 * DAY_SECS + 1,
            },
        ),
        "expiry",
    );
    push(
        "renew_of_a_browser",
        Who::Seed(VIEWER),
        op(
            "special-renew-browser",
            device(VIEWER),
            Target::Renew {
                public: public(PHONE),
                expires_at: NOW + DAY_SECS,
            },
        ),
        "invalid_target",
    );
    push(
        "set_policy_of_a_browser",
        Who::Local,
        op(
            "special-policy-browser",
            OpSigner::Local,
            Target::SetPolicy {
                public: public(VIEWER),
                policy: assistant_policy(&["camera.list"], false),
            },
        ),
        "invalid_target",
    );
    push(
        "set_policy_that_does_not_parse",
        Who::Local,
        op(
            "special-policy-invalid",
            OpSigner::Local,
            Target::SetPolicy {
                public: public(ASSISTANT),
                policy: json!({"v": 1}),
            },
        ),
        "policy",
    );
    push(
        "the_same_policy_again",
        Who::Seed(VIEWER),
        op(
            "special-policy-same",
            device(VIEWER),
            Target::SetPolicy {
                public: public(ASSISTANT),
                policy: setup_assistant_policy(),
            },
        ),
        "no_change",
    );
    push(
        "recovery_key_with_a_role",
        Who::Seed(OWNER),
        owner_op(
            "special-recovery-role",
            add(55, Recovery, "recovery-key-2", Some(Owner)),
        ),
        "invalid_target",
    );
    push(
        "browser_without_a_role",
        Who::Seed(OWNER),
        owner_op("special-no-role", add(51, Browser, "user-new", None)),
        "invalid_target",
    );
    let mut already_expired = new_viewer();
    if let Target::Add(add) = &mut already_expired {
        add.expires_at = Some(NOW - 1);
    }
    push(
        "device_that_already_expired",
        Who::Seed(OWNER),
        owner_op("special-device-expired", already_expired),
        "invalid_target",
    );
    push(
        "viewer_adds_an_admin_for_its_own_user",
        Who::Seed(VIEWER),
        op(
            "special-viewer-raise",
            device(VIEWER),
            add(58, Browser, "user-viewer", Some(Admin)),
        ),
        "not_allowed",
    );
    push(
        "relay_revoke_user_keeps_the_recovery_key",
        Who::Relay,
        op(
            "special-relay-recovery-user",
            OpSigner::Relay,
            Target::RevokeUser {
                user_id: "recovery-key".into(),
            },
        ),
        "no_change",
    );
    push(
        "relay_cannot_change_the_recovery_key",
        Who::Relay,
        op(
            "special-relay-recovery-role",
            OpSigner::Relay,
            Target::SetRole {
                public: public(RECOVERY),
                role: Viewer,
            },
        ),
        "invalid_target",
    );
    push(
        "relay_cannot_raise_an_owner_further",
        Who::Relay,
        op(
            "special-relay-owner",
            OpSigner::Relay,
            Target::SetRole {
                public: public(OWNER),
                role: Owner,
            },
        ),
        "not_allowed",
    );
    push(
        "relay_written_entry_applied_as_local",
        Who::Local,
        op(
            "special-relay-as-local",
            OpSigner::Relay,
            Target::Revoke {
                public: public(VIEWER),
            },
        ),
        "wrong_origin",
    );
    drop(push);

    // Cases whose `o` or signature is not what the signer table sees.
    let base = owner_op("special-raw", new_viewer());
    let base_text = base.to_text();
    let mut forged = case_json(
        "signature_by_another_device",
        Who::Seed(OWNER),
        &base,
        "bad_signature",
    );
    let admin_sig = key(ADMIN)
        .sign(&SignedOp::signing_bytes(&base_text))
        .to_bytes();
    forged["sig"] = json!(wire::b64(&admin_sig));
    cases.push(forged);
    cases.push(raw_case(
        "duplicate_key_in_o",
        OWNER,
        format!("{{\"op\":\"add\",{}", &base_text[1..]),
        "duplicate_key",
    ));
    let mut extra = base.to_json();
    extra["note"] = json!("x");
    cases.push(raw_case(
        "unknown_key_in_o",
        OWNER,
        wire::canonical_text(&extra),
        "malformed",
    ));
    let mut extra_target = base.to_json();
    extra_target["target"]["note"] = json!("x");
    cases.push(raw_case(
        "unknown_key_in_target",
        OWNER,
        wire::canonical_text(&extra_target),
        "malformed",
    ));
    let mut version = base.to_json();
    version["v"] = json!(2);
    cases.push(raw_case(
        "version_2",
        OWNER,
        wire::canonical_text(&version),
        "version",
    ));
    let local_text = op("special-local-as-device", OpSigner::Local, new_viewer()).to_text();
    cases.push(raw_case(
        "local_entry_sent_as_signed",
        OWNER,
        local_text,
        "wrong_origin",
    ));
    let mut small_signer = base.to_json();
    small_signer["signer"] = json!(wire::b64(&identity));
    cases.push(json!({
        "name": "small_order_signer",
        "origin": "device",
        "o": wire::canonical_text(&small_signer),
        "sig": wire::b64(&[0u8; 64]),
        "verdict": "bad_key",
    }));
    cases
}

pub(super) fn device_op_vectors() -> Value {
    let setup: Vec<Value> = setup_entries()
        .iter()
        .map(|entry| {
            json!({
                "origin": entry.origin,
                "o": entry.o,
                "sig": wire::b64(&entry.sig),
                "applied_at": entry.at,
            })
        })
        .collect();
    let mut matrix_cases = Vec::new();
    for (op_name, target, verdicts) in matrix() {
        for ((signer_name, who), verdict) in SIGNERS.iter().zip(verdicts) {
            let name = format!("{signer_name}:{op_name}");
            let operation = op(&name, signer_of(*who), target.clone());
            matrix_cases.push(case_json(&name, *who, &operation, verdict));
        }
    }
    json!({
        "description": "Device-list operations. Each case is applied on its own to the list \
            the setup entries build, at time now. origin device: o and sig as sent \
            (sig = Ed25519(signer, label || SHA-256(o))); local and relay: o written by the \
            recorder, no signature. Every o names the list it is for (list, base64url of \
            list_id); one for another list is refused with wrong_list. verdict is accept, \
            no_change (valid, but the list is already as asked: nothing is logged or counted \
            and the op_id is not used up), or the error code. The matrix covers every signer \
            against every operation; set_backup_key is reserved. An assistant (kind mcp) \
            is added with a role, a version 1 policy ({v, methods, allow_pictures, \
            camera_ids}; null for every other kind) and an expires_at at most 30 days ahead; \
            set_policy narrows it (its user's devices) or widens it (an owner device, a local \
            admin); renew is signed by a device of the user who approved it, at most 7 days \
            after it expired, to at most 30 days ahead and 180 days after first_added_at. A \
            granting operation (add, raise, a wider policy, renew) is refused with future_iat \
            when its iat is more than 86400 s ahead of now. Revoking a key that is not on the list \
            leaves a tombstone, so it can never be added; only an owner device, the recovery \
            key or a local admin may (relay: unknown_device). These are admission rules: \
            rebuilding a stored log (device-log-v1.json) replays entries at their applied_at \
            without the label, id, size, cap and grant-time rules.",
        "node_id": NODE,
        "tenant": TENANT,
        "list_id": wire::b64(&LIST),
        "earlier_list_id": wire::b64(&EARLIER_LIST),
        "ik_public": wire::b64(&ik_pub()),
        "node_key": wire::b64(&ops::node_key(&ik_pub())),
        "now": NOW,
        "keys": {
            "owner": wire::b64(&public(OWNER)),
            "admin": wire::b64(&public(ADMIN)),
            "viewer": wire::b64(&public(VIEWER)),
            "viewer_phone": wire::b64(&public(PHONE)),
            "expired": wire::b64(&public(EXPIRED)),
            "revoked": wire::b64(&public(REVOKED)),
            "recovery": wire::b64(&public(RECOVERY)),
            "unknown": wire::b64(&public(UNKNOWN)),
            "assistant": wire::b64(&public(ASSISTANT)),
        },
        "setup": setup,
        "matrix": matrix_cases,
        "cases": special_cases(),
    })
}

fn setup_state(v: &Value) -> DeviceState {
    let mut state = DeviceState::new(
        &text(v, "node_id"),
        &bytes(v, "ik_public"),
        &text(v, "tenant"),
        bytes(v, "list_id"),
    );
    for entry in cases(v, "setup") {
        apply_case(
            &mut state,
            &text(entry, "origin"),
            &text(entry, "o"),
            &text(entry, "sig"),
            number(entry, "applied_at"),
        )
        .unwrap();
    }
    state
}

fn check_device_ops(v: &Value) {
    let base = setup_state(v);
    // Owner, admin, viewer, viewer phone, expired, recovery and the
    // viewer's assistant; one revoked.
    assert_eq!(base.active_count(), 7);
    assert!(base.is_tombstoned(&bytes(&v["keys"], "revoked")));
    let now = number(v, "now");
    let mut checked = 0;
    for case in cases(v, "matrix").iter().chain(cases(v, "cases")) {
        let mut state = base.clone();
        let outcome = apply_case(
            &mut state,
            &text(case, "origin"),
            &text(case, "o"),
            &text(case, "sig"),
            now,
        );
        let verdict = match &outcome {
            Ok(outcome) => outcome.code(),
            Err(error) => error.code(),
        };
        assert_eq!(verdict, text(case, "verdict"), "{}", case["name"]);
        // Only a change is counted and uses up the op_id.
        let o = Operation::parse(&text(case, "o"));
        let changed = matches!(outcome, Ok(ops::OpOutcome::Applied(_)));
        assert_eq!(state.entries(), base.entries() + u64::from(changed));
        if let Ok(o) = o {
            assert_eq!(
                state.knows_op_id(&o.op_id),
                changed || base.knows_op_id(&o.op_id)
            );
        }
        checked += 1;
    }
    assert_eq!(checked, MATRIX_ROWS * 9 + cases(v, "cases").len());
}

// device-log-v1.json

const MEMBER: u8 = 61;
const MEMBER_PHONE: u8 = 62;

fn log_entries() -> (DeviceLog, Vec<LogEntry>) {
    use DeviceKind::{Browser, Phone};
    use DeviceRole::{Admin, Owner, Viewer};
    let owner = key(OWNER);
    let mut log = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    let mut entries = Vec::new();
    let pairing = op_at(
        "log-pair-owner",
        OpSigner::Local,
        add(OWNER, Browser, "user-owner", Some(Owner)),
        NOW - 600,
    );
    let paired = log.apply_local(&pairing.to_text(), NOW - 600).unwrap();
    entries.push(paired.entry().unwrap());
    let signed = [
        (
            "log-add-member",
            add(MEMBER, Browser, "user-member", Some(Viewer)),
            NOW - 500,
        ),
        (
            "log-add-member-phone",
            add(MEMBER_PHONE, Phone, "user-member", Some(Viewer)),
            NOW - 400,
        ),
        (
            "log-raise-member",
            Target::SetRole {
                public: public(MEMBER),
                role: Admin,
            },
            NOW - 300,
        ),
        (
            "log-revoke-member-phone",
            Target::Revoke {
                public: public(MEMBER_PHONE),
            },
            NOW - 200,
        ),
    ];
    for (label, target, at) in signed {
        let signed = op_at(label, device(OWNER), target, at)
            .sign(&owner)
            .unwrap();
        entries.push(log.apply_signed(&signed, at).unwrap().entry().unwrap());
    }
    let relay = op_at(
        "log-relay-revoke-member",
        OpSigner::Relay,
        Target::Revoke {
            public: public(MEMBER),
        },
        NOW - 100,
    );
    let revoked = log.apply_relay(&relay.to_text(), NOW - 100).unwrap();
    entries.push(revoked.entry().unwrap());
    (log, entries)
}

/// `entries` with every hash recomputed from `from` on (what someone
/// rewriting the database without any device key could do).
fn rehashed(entries: &[LogEntry], from: usize) -> Vec<LogEntry> {
    let mut out: Vec<LogEntry> = entries.to_vec();
    let mut prev = if from == 0 {
        genesis_hash(NODE, &ik_pub(), &LIST).unwrap()
    } else {
        out[from - 1].entry_hash
    };
    for entry in out.iter_mut().skip(from) {
        entry.entry_hash = entry_hash(
            &prev,
            entry.seq,
            entry.origin,
            entry.applied_at,
            entry.o.as_bytes(),
            &entry.sig,
        )
        .unwrap();
        prev = entry.entry_hash;
    }
    out
}

/// A local entry appended after `entries` that changes nothing (the
/// member's phone is revoked again), hashed as the recorder would if it
/// stored such entries.
fn no_change_entry(entries: &[LogEntry]) -> LogEntry {
    let last = entries.last().unwrap();
    let again = op_at(
        "log-revoke-again",
        OpSigner::Local,
        Target::Revoke {
            public: public(MEMBER_PHONE),
        },
        NOW - 50,
    )
    .to_text();
    let seq = last.seq + 1;
    let hash = entry_hash(
        &last.entry_hash,
        seq,
        LogOrigin::Local,
        NOW - 50,
        again.as_bytes(),
        &[],
    )
    .unwrap();
    LogEntry {
        seq,
        origin: LogOrigin::Local,
        o: again,
        sig: Vec::new(),
        entry_hash: hash,
        applied_at: NOW - 50,
    }
}

pub(super) fn device_log_vectors() -> Value {
    let (log, entries) = log_entries();
    let genesis = log.genesis();
    let genesis_input = [
        wire::DEVICE_LOG_GENESIS_LABEL.to_vec(),
        wire::lp(NODE.as_bytes()).unwrap(),
        ik_pub().to_vec(),
        LIST.to_vec(),
    ]
    .concat();
    let mut prev = genesis;
    let mut hash_inputs = Vec::new();
    for entry in &entries {
        let input = [
            wire::DEVICE_LOG_LABEL.to_vec(),
            prev.to_vec(),
            entry.seq.to_be_bytes().to_vec(),
            vec![entry.origin.as_u8()],
            entry.applied_at.to_be_bytes().to_vec(),
            wire::lp(entry.o.as_bytes()).unwrap(),
            wire::lp(&entry.sig).unwrap(),
        ]
        .concat();
        let item = json!({"seq": entry.seq, "prev": wire::b64(&prev), "input_hex": hex(&input)});
        hash_inputs.push(item);
        prev = entry.entry_hash;
    }
    let as_json = |entries: &[LogEntry]| entries.iter().map(LogEntry::to_json).collect::<Vec<_>>();

    let mut tampered = entries.clone();
    tampered[2].o = tampered[2]
        .o
        .replace("phone of user-member", "phone of user-other");
    let mut missing = entries.clone();
    missing.remove(1);
    let mut forged = entries.clone();
    forged[1].sig = key(ADMIN)
        .sign(&SignedOp::signing_bytes(&forged[1].o))
        .to_bytes()
        .to_vec();
    let forged = rehashed(&forged, 1);
    let mut signed_local = entries.clone();
    signed_local[0].sig = vec![0; 64];
    let signed_local = rehashed(&signed_local, 0);
    let mut relay_as_local = entries.clone();
    relay_as_local[5].origin = LogOrigin::Local;
    let relay_as_local = rehashed(&relay_as_local, 5);
    // applied_at drives the rules on rebuild, so the hash covers it.
    let mut time_changed = entries.clone();
    time_changed[2].applied_at -= 1000;
    let mut nothing_changed = entries.clone();
    nothing_changed.push(no_change_entry(&entries));

    let full = log.anchor();
    let at_four = Anchor {
        node_id: NODE.into(),
        list: LIST,
        seq: 4,
        head: entries[3].entry_hash,
    };
    let forked = Anchor {
        head: entries[2].entry_hash,
        ..at_four.clone()
    };
    let other_node = Anchor {
        node_id: "other-node".into(),
        ..full.clone()
    };
    let earlier_list = Anchor {
        list: EARLIER_LIST,
        ..full.clone()
    };
    let anchor_case = |name: &str, used: usize, anchor: Option<&Anchor>, expected: &str| {
        json!({
            "name": name,
            "entries_used": used,
            "anchor": anchor.map(Anchor::to_json),
            "expected": expected,
        })
    };
    json!({
        "description": "Device-list hash chain. genesis = SHA-256(genesis label || LP(node_id) || \
            IK || list_id); entry_hash = SHA-256(entry label || prev || u64be(seq) || u8(origin) \
            || u64be(applied_at) || LP(o) || LP(sig)); origin 1 device, 2 recovery, 3 local, 4 \
            relay; sig empty for local and relay. Head statement: Ed25519(IK, head label || \
            LP(node_id) || list_id || u64be(seq) || head || u64be(signed_at)), JSON {list, seq, \
            head, signed_at, sig}. Anchor: {node_id, list, seq, head}. A log never holds an \
            entry that changes nothing.",
        "node_id": NODE,
        "tenant": TENANT,
        "list_id": wire::b64(&LIST),
        "ik_public": wire::b64(&ik_pub()),
        "genesis": wire::b64(&genesis),
        "genesis_input_hex": hex(&genesis_input),
        "entries": as_json(&entries),
        "hash_inputs": hash_inputs,
        "seq": log.seq(),
        "head": wire::b64(&log.head()),
        "head_statement": log.head_statement(&ik(), NOW).unwrap().to_json(),
        "anchor": full.to_json(),
        "devices": log.state().devices().map(ops::DeviceRecord::to_json).collect::<Vec<_>>(),
        "chain_errors": [
            {"name": "o_changed", "entries": as_json(&tampered), "error": "hash_mismatch"},
            {"name": "entry_missing", "entries": as_json(&missing), "error": "sequence"},
            {"name": "signature_replaced_and_rehashed", "entries": as_json(&forged), "error": "op"},
            {"name": "local_entry_with_signature", "entries": as_json(&signed_local), "error": "signature"},
            {"name": "relay_entry_marked_local", "entries": as_json(&relay_as_local), "error": "op"},
            {"name": "applied_at_changed", "entries": as_json(&time_changed), "error": "hash_mismatch"},
            {"name": "entry_that_changes_nothing", "entries": as_json(&nothing_changed), "error": "no_change"},
        ],
        "anchor_cases": [
            anchor_case("same_head", 6, Some(&full), "match"),
            anchor_case("database_ahead_of_anchor", 6, Some(&at_four), "db_ahead"),
            anchor_case("database_behind_anchor", 4, Some(&full), "rolled_back"),
            anchor_case("database_forked_from_anchor", 6, Some(&forked), "rolled_back"),
            anchor_case("anchor_of_another_link", 6, Some(&other_node), "rolled_back"),
            anchor_case("anchor_of_an_earlier_list", 6, Some(&earlier_list), "rolled_back"),
            anchor_case("no_anchor_and_no_entries", 0, None, "db_ahead"),
            anchor_case("no_anchor_but_entries", 6, None, "rolled_back"),
        ],
    })
}

fn log_entries_of(value: &Value) -> Vec<LogEntry> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| LogEntry::from_json(entry).unwrap())
        .collect()
}

fn check_device_log(v: &Value) {
    let node = text(v, "node_id");
    let tenant = text(v, "tenant");
    let list: ListId = bytes(v, "list_id");
    let ik_pub: [u8; 32] = bytes(v, "ik_public");
    assert_eq!(
        wire::b64(&genesis_hash(&node, &ik_pub, &list).unwrap()),
        text(v, "genesis")
    );
    assert_eq!(
        hex(&wire::sha256(&[&unhex(&text(v, "genesis_input_hex"))])),
        hex(&bytes::<32>(v, "genesis"))
    );
    let entries = log_entries_of(&v["entries"]);
    for (entry, input) in entries.iter().zip(cases(v, "hash_inputs")) {
        assert_eq!(
            wire::sha256(&[&unhex(&text(input, "input_hex"))]),
            entry.entry_hash
        );
    }
    let log = DeviceLog::rebuild(&node, &ik_pub, &tenant, list, &entries).unwrap();
    assert_eq!(log.seq(), number(v, "seq"));
    assert_eq!(wire::b64(&log.head()), text(v, "head"));
    let statement = HeadStatement::from_json(&v["head_statement"]).unwrap();
    assert_eq!(statement.list, list);
    assert_eq!(statement.seq, log.seq());
    assert_eq!(statement.head, log.head());
    statement.verify(&ik_pub, &node).unwrap();
    // The same entries are not a log of another list.
    assert!(DeviceLog::rebuild(&node, &ik_pub, &tenant, EARLIER_LIST, &entries).is_err());
    assert_eq!(log.anchor().to_json(), v["anchor"]);
    let devices: Vec<Value> = log
        .state()
        .devices()
        .map(ops::DeviceRecord::to_json)
        .collect();
    assert_eq!(Value::Array(devices), v["devices"]);
    for case in cases(v, "chain_errors") {
        let chain = log_entries_of(&case["entries"]);
        let outcome = DeviceLog::rebuild(&node, &ik_pub, &tenant, list, &chain);
        assert_eq!(
            outcome.map(|_| ()).map_err(|error| error.code()),
            Err(text(case, "error").as_str()),
            "{}",
            case["name"]
        );
    }
    for case in cases(v, "anchor_cases") {
        let used = number(case, "entries_used") as usize;
        let log = DeviceLog::rebuild(&node, &ik_pub, &tenant, list, &entries[..used]).unwrap();
        let anchor = match &case["anchor"] {
            Value::Null => None,
            anchor => Some(Anchor::from_json(anchor).unwrap()),
        };
        let comparison: AnchorComparison = log.compare_anchor(anchor.as_ref());
        assert_eq!(
            comparison.as_str(),
            text(case, "expected"),
            "{}",
            case["name"]
        );
    }
}

// pairing-v1.json

pub(super) fn pairing_vectors() -> Value {
    let secret = PairingSecret::from_bytes(PAIR_SECRET);
    let ik_pub = ik_pub();
    let device = PairingDevice {
        public: public(PAIRED),
        label: "Kitchen phone".into(),
        user_id: "user-owner".into(),
        tenant: TENANT.into(),
    };
    let dr = device_record_bytes(&device).unwrap();
    let mac = pairing_mac(&secret, NODE, &ik_pub, &device.public, &dr).unwrap();
    let mac_input = [
        wire::PAIR_LABEL.to_vec(),
        wire::lp(NODE.as_bytes()).unwrap(),
        ik_pub.to_vec(),
        device.public.to_vec(),
        wire::sha256(&[&dr]).to_vec(),
    ]
    .concat();
    let params = json!({
        "device": {
            "pub": wire::b64(&device.public),
            "label": device.label,
            "user_id": device.user_id,
            "tenant": device.tenant,
        },
        "mac": wire::b64(&mac),
    });
    // The recorder adds the device with the code's role and kind.
    let mut log = DeviceLog::new(NODE, &ik_pub, TENANT, LIST).unwrap();
    let added = op_at(
        "pairing-add",
        OpSigner::Local,
        Target::Add(AddTarget {
            public: device.public,
            kind: DeviceKind::Phone,
            user_id: device.user_id.clone(),
            role: Some(DeviceRole::Owner),
            label: device.label.clone(),
            policy: Value::Null,
            expires_at: None,
        }),
        NOW,
    );
    let entry = log
        .apply_local(&added.to_text(), NOW)
        .unwrap()
        .entry()
        .unwrap();
    let confirm = confirm_mac(
        &secret,
        NODE,
        &ik_pub,
        &device.public,
        log.seq(),
        &log.head(),
    )
    .unwrap();
    let confirm_input = [
        wire::PAIR_CONFIRM_LABEL.to_vec(),
        wire::lp(NODE.as_bytes()).unwrap(),
        ik_pub.to_vec(),
        device.public.to_vec(),
        log.seq().to_be_bytes().to_vec(),
        log.head().to_vec(),
    ]
    .concat();
    // The whole exchange as the relay carries it: the sealed request and
    // the sealed reply with the result and the head after the pairing.
    let seal_pub = sealing_key().public();
    let to = Recipient {
        node_id: NODE,
        ik_pub: &ik_pub,
        seal_pub: &seal_pub,
    };
    let p_text = wire::canonical_text(&params);
    let reply_key = wire::x25519_public(&REPLY_SCALAR);
    let fields = SignedFields {
        id: REQUEST_ID,
        rn: RN,
        iat: NOW,
        exp: NOW + 60,
        reply_key,
        p: &p_text,
    };
    let inner = InnerRequest::sign(&key(PAIRED), &to, PAIR_METHOD, &fields).unwrap();
    let sealed_request = seal_inner(&inner.to_text(), PAIR_METHOD, SEAL_GEN);
    let paired_record = log
        .state()
        .lookup_active_device(&device.public, NOW)
        .unwrap();
    let pair_result = PairResult {
        confirm,
        sealing: sealing_key().statement(&ik(), NODE).unwrap(),
        device: ListedDevice::from_record(paired_record),
    };
    let reply_head = log.head_statement(&ik(), NOW).unwrap();
    let outcome = ReplyOutcome::Ok(pair_result.to_json());
    let reply_to = ReplyTo {
        node_id: NODE,
        method: PAIR_METHOD,
        request_id: REQUEST_ID,
        reply_key: &reply_key,
    };
    let sealed_reply =
        envelope::seal_reply_with(&[6; 32], &[8; 12], &reply_to, &outcome, &reply_head).unwrap();
    let exchange = json!({
        "method": PAIR_METHOD,
        "request_id": REQUEST_ID,
        "gen": SEAL_GEN,
        "reply_scalar": wire::b64(&REPLY_SCALAR),
        "inner": inner.to_text(),
        "request": sealed_request,
        "reply_plaintext": envelope::reply_plaintext(&outcome, &reply_head),
        "reply": sealed_reply.to_json(),
    });
    let wrong_secret = PairingSecret::from_bytes([0x11; 10]);
    let wrong_mac = pairing_mac(&wrong_secret, NODE, &ik_pub, &device.public, &dr).unwrap();
    let other_tenant = PairingDevice {
        tenant: "another-tenant".into(),
        ..device.clone()
    };
    let other_tenant_mac = pairing_mac(
        &secret,
        NODE,
        &ik_pub,
        &other_tenant.public,
        &device_record_bytes(&other_tenant).unwrap(),
    )
    .unwrap();
    let mut wrong_code = params.clone();
    wrong_code["mac"] = json!(wire::b64(&wrong_mac));
    let mut wrong_tenant = params.clone();
    wrong_tenant["device"]["tenant"] = json!("another-tenant");
    wrong_tenant["mac"] = json!(wire::b64(&other_tenant_mac));
    let mut claims_role = params.clone();
    claims_role["role"] = json!("owner");
    let colon_user = PairingDevice {
        user_id: "user:owner".into(),
        ..device.clone()
    };
    let colon_user_mac = pairing_mac(
        &secret,
        NODE,
        &ik_pub,
        &colon_user.public,
        &device_record_bytes(&colon_user).unwrap(),
    )
    .unwrap();
    let mut colon_user_params = params.clone();
    colon_user_params["device"]["user_id"] = json!("user:owner");
    colon_user_params["mac"] = json!(wire::b64(&colon_user_mac));
    let code = secret.code().to_string();
    let compact = secret.compact().to_string();
    let device_seed = wire::b64(&[PAIRED; 32]);
    let negative = |name: &str, signer: u8, params: &Value, error: &str| {
        json!({
            "name": name,
            "signer_seed": wire::b64(&[signer; 32]),
            "params": params,
            "error": error,
            "reply_code": PAIRING_REFUSED,
        })
    };
    json!({
        "description": "Pairing at the recorder. s: 80 bits, 16 Crockford characters. DR = \
            LP(pub) || LP(label) || LP(user_id) || LP(tenant); mac = HMAC-SHA256(s, label || \
            LP(node_id) || IK || pub || SHA-256(DR)); confirm = HMAC-SHA256(s, confirm label || \
            LP(node_id) || IK || pub || u64be(seq) || head) over the head that includes the new \
            device. p is sent as a devices.pair request (sealed request v2) signed by the key it \
            asks to add; each negative is signed by signer_seed. node_id, user_id and tenant \
            are 1 to 64 ASCII letters, digits, '-' or '_'; a QR code is refused for any other \
            node_id. exchange is the whole pairing as relayed: request is the sealed request \
            (inner is its plaintext), reply the sealed reply that opens with reply_scalar to \
            reply_plaintext, whose result is {confirm, sealing, device} and whose head is the \
            head confirm covers. A negative's error is the reason the recorder logs; the device \
            is only ever answered reply_code, the same for every refusal before the MAC \
            matches.",
        "node_id": NODE,
        "tenant": TENANT,
        "list_id": wire::b64(&LIST),
        "ik_public": wire::b64(&ik_pub),
        "secret_hex": hex(&PAIR_SECRET),
        "code": code,
        "compact": compact,
        "accepted_forms": [compact.to_lowercase(), code.replace('-', " "), code.to_lowercase()],
        "refused_forms": [format!("U{}", &compact[1..]), compact[..15].to_owned(), format!("{compact}0")],
        "qr_url": secret.qr_url(NODE, &ik_pub).unwrap().to_string(),
        "qr_refused_node_ids": ["", "node&k=AAAA", "node#s=0000", "node id", "n".repeat(65)],
        "device_seed": device_seed,
        "params": params,
        "p": wire::canonical_text(&params),
        "dr_hex": hex(&dr),
        "mac_input_hex": hex(&mac_input),
        "mac": wire::b64(&mac),
        "role": "owner",
        "kind": "phone",
        "entry": entry.to_json(),
        "seq": log.seq(),
        "head": wire::b64(&log.head()),
        "confirm_input_hex": hex(&confirm_input),
        "confirm": wire::b64(&confirm),
        "head_statement": log.head_statement(&ik(), NOW).unwrap().to_json(),
        "sealing": sealing_key().statement(&ik(), NODE).unwrap().to_json(),
        "exchange": exchange,
        "negatives": [
            negative("mac_from_another_code", PAIRED, &wrong_code, "wrong_mac"),
            negative("device_of_another_organisation", PAIRED, &wrong_tenant, "wrong_tenant"),
            negative("request_claims_a_role", PAIRED, &claims_role, "malformed"),
            negative("request_signed_by_another_key", UNKNOWN, &params, "wrong_signer"),
            negative("user_id_with_a_colon", PAIRED, &colon_user_params, "bad_device"),
        ],
    })
}

fn check_pairing(v: &Value) {
    let node = text(v, "node_id");
    let tenant = text(v, "tenant");
    let ik_pub: [u8; 32] = bytes(v, "ik_public");
    let secret = PairingSecret::parse(&text(v, "code")).unwrap();
    assert_eq!(hex(secret.as_bytes()), text(v, "secret_hex"));
    assert_eq!(secret.code().as_str(), text(v, "code"));
    assert_eq!(secret.compact().as_str(), text(v, "compact"));
    for form in cases(v, "accepted_forms") {
        let parsed = PairingSecret::parse(form.as_str().unwrap()).unwrap();
        assert_eq!(parsed.as_bytes(), secret.as_bytes());
    }
    for form in cases(v, "refused_forms") {
        assert!(
            PairingSecret::parse(form.as_str().unwrap()).is_err(),
            "{form}"
        );
    }
    assert_eq!(
        secret.qr_url(&node, &ik_pub).unwrap().as_str(),
        text(v, "qr_url")
    );
    for refused in cases(v, "qr_refused_node_ids") {
        let refused = refused.as_str().unwrap();
        assert!(secret.qr_url(refused, &ik_pub).is_err(), "{refused:?}");
    }
    let p: Value = serde_json::from_str(&text(v, "p")).unwrap();
    assert_eq!(p, v["params"]);
    let request = PairingRequest::from_params(p.as_object().unwrap()).unwrap();
    assert_eq!(request.to_json(), p);
    let dr = device_record_bytes(&request.device).unwrap();
    assert_eq!(hex(&dr), text(v, "dr_hex"));
    let mac = pairing_mac(&secret, &node, &ik_pub, &request.device.public, &dr).unwrap();
    assert_eq!(wire::b64(&mac), text(v, "mac"));
    assert_eq!(
        wire::hmac_sha256(secret.as_bytes(), &[&unhex(&text(v, "mac_input_hex"))]).unwrap(),
        mac
    );

    // The recorder's side: a code made for a phone with no owner yet, and
    // the request signed by the new device's key.
    let at = Instant::now();
    let mut codes = PairingCodeState::default();
    codes
        .create_with(secret.clone(), None, DeviceKind::Phone, false, at)
        .unwrap();
    let device_key = SigningKey::from_bytes(&bytes(v, "device_seed"));
    assert_eq!(device_key.verifying_key().to_bytes(), request.device.public);
    let signed = verified_request(&device_key, PAIR_METHOD, &text(v, "p"));
    let grant = codes.check(&signed, &node, &ik_pub, &tenant, at).unwrap();
    assert_eq!(grant.device, request.device);
    assert_eq!(grant.role.as_str(), text(v, "role"));
    assert_eq!(grant.kind.as_str(), text(v, "kind"));
    let entry = LogEntry::from_json(&v["entry"]).unwrap();
    let list: ListId = bytes(v, "list_id");
    let log =
        DeviceLog::rebuild(&node, &ik_pub, &tenant, list, std::slice::from_ref(&entry)).unwrap();
    assert_eq!(log.seq(), number(v, "seq"));
    assert_eq!(wire::b64(&log.head()), text(v, "head"));
    let added = log
        .state()
        .lookup_active_device(&request.device.public, NOW)
        .unwrap();
    assert_eq!(added.role, Some(grant.role));
    assert_eq!(added.kind, grant.kind);
    let confirm = grant
        .confirm(
            &node,
            &ik_pub,
            &request.device.public,
            log.seq(),
            &log.head(),
        )
        .unwrap();
    assert_eq!(wire::b64(&confirm), text(v, "confirm"));
    assert_eq!(
        wire::hmac_sha256(secret.as_bytes(), &[&unhex(&text(v, "confirm_input_hex"))]).unwrap(),
        confirm
    );
    HeadStatement::from_json(&v["head_statement"])
        .unwrap()
        .verify(&ik_pub, &node)
        .unwrap();
    SealingKeyStatement::from_json(&v["sealing"])
        .unwrap()
        .verify(&ik_pub, &node, NOW, 1)
        .unwrap();

    // The sealed exchange: the recorder opens the request, the browser
    // opens the reply.
    let exchange = &v["exchange"];
    let request_id = text(exchange, "request_id");
    assert_eq!(text(exchange, "method"), PAIR_METHOD);
    let keys = SealingKeys::new(sealing_key(), number(exchange, "gen") as u32).unwrap();
    let ctx = OpenContext {
        node_id: &node,
        ik_pub: &ik_pub,
        method: PAIR_METHOD,
        request_id: &request_id,
    };
    let opened = open_request(&keys, at, &ctx, &exchange["request"]).unwrap();
    assert_eq!(opened.inner().to_text(), text(exchange, "inner"));
    let sealed = opened.verify_signature().unwrap();
    let mut codes = PairingCodeState::default();
    codes
        .create_with(secret.clone(), None, DeviceKind::Phone, false, at)
        .unwrap();
    let sealed_grant = codes.check(&sealed, &node, &ik_pub, &tenant, at).unwrap();
    assert_eq!(sealed_grant.device, request.device);
    let reply = open_reply(
        &bytes(exchange, "reply_scalar"),
        &node,
        PAIR_METHOD,
        &request_id,
        &exchange["reply"],
    )
    .unwrap();
    let plaintext: Value = serde_json::from_str(&text(exchange, "reply_plaintext")).unwrap();
    assert_eq!(Value::Object(reply.clone()), plaintext);
    assert_eq!(reply["ok"], json!(true));
    let reply_head = HeadStatement::from_json(&reply["head"]).unwrap();
    reply_head.verify(&ik_pub, &node).unwrap();
    assert_eq!(reply_head.seq, log.seq());
    assert_eq!(reply_head.head, log.head());
    assert_eq!(reply_head.list, list);
    let result = PairResult::from_json(&reply["result"]).unwrap();
    assert_eq!(result.confirm, confirm);
    assert_eq!(result.device, ListedDevice::from_record(added));
    result.sealing.verify(&ik_pub, &node, NOW, 1).unwrap();

    for case in cases(v, "negatives") {
        let mut codes = PairingCodeState::default();
        codes
            .create_with(secret.clone(), None, DeviceKind::Phone, false, at)
            .unwrap();
        let signer = SigningKey::from_bytes(&bytes(case, "signer_seed"));
        let p = wire::canonical_text(&case["params"]);
        let signed = verified_request(&signer, PAIR_METHOD, &p);
        let outcome = codes.check(&signed, &node, &ik_pub, &tenant, at);
        assert_eq!(
            outcome.map(|_| ()).map_err(|error| error.code()),
            Err(text(case, "error").as_str()),
            "{}",
            case["name"]
        );
        // Whatever the reason, the device is told the same.
        assert_eq!(
            text(case, "reply_code"),
            PAIRING_REFUSED,
            "{}",
            case["name"]
        );
    }
}

// config-pull-v2.json

pub(super) fn config_pull_vectors() -> Value {
    let ik = ik();
    let trust = DeviceTrustProof {
        rn: RN,
        sealing: sealing_key().statement(&ik, NODE).unwrap(),
        head: paired_log().head_statement(&ik, NOW).unwrap(),
    };
    let mut proof = json!({
        "protocol_version": 1,
        "tenant_id": TENANT,
        "node_id": NODE,
        "audience": crate::cloud::link::NODE_AUDIENCE,
        "auth_epoch": 1,
        "issued_at": rfc3339(NOW),
        "expires_at": rfc3339(NOW + 60),
        "challenge": "Y29uZmlnLXB1bGwtY2hhbGxlbmdl",
        "device_trust": trust.to_json(),
    });
    let signed_text = wire::canonical_text(&proof);
    proof["signature"] = json!(wire::b64(&ik.sign(signed_text.as_bytes()).to_bytes()));
    let mut rn_changed = proof.clone();
    rn_changed["device_trust"]["rn"] = json!(wire::b64(&[9; 16]));
    let mut head_changed = proof.clone();
    head_changed["device_trust"]["head"] = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST)
        .unwrap()
        .head_statement(&ik, NOW)
        .unwrap()
        .to_json();
    let mut earlier_list = proof.clone();
    earlier_list["device_trust"]["head"] = DeviceLog::new(NODE, &ik_pub(), TENANT, EARLIER_LIST)
        .unwrap()
        .head_statement(&ik, NOW)
        .unwrap()
        .to_json();
    // Signed, but without device_trust (an earlier recorder, or one that
    // lost it): a browser must not take it as a proof for sealed requests.
    let mut without_trust = proof.clone();
    if let Some(body) = without_trust.as_object_mut() {
        body.remove("signature");
        body.remove("device_trust");
    }
    let without_text = wire::canonical_text(&without_trust);
    without_trust["signature"] = json!(wire::b64(&ik.sign(without_text.as_bytes()).to_bytes()));
    json!({
        "description": "Signed configuration pull proof with device_trust {rn, sealing, head}. \
            signature = Ed25519(IK, the proof without signature, as compact JSON with keys in \
            byte order). The relay keeps device_trust and hands it to browsers; browsers check \
            both statements against the identity key they paired with. head.list is the list \
            id operations must name. protocol_version stays 1: it is the link protocol's \
            number, and the signature covers device_trust. Each negative's signature fails; \
            each refused proof is signed correctly but must still be refused with its error \
            (missing_device_trust: no device_trust at all).",
        "node_id": NODE,
        "list_id": wire::b64(&LIST),
        "ik_public": wire::b64(&ik_pub()),
        "now": NOW,
        "min_gen": SEAL_GEN,
        "signed_text": signed_text,
        "proof": proof,
        "negatives": [
            {"name": "rn_changed", "proof": rn_changed},
            {"name": "head_replaced", "proof": head_changed},
            {"name": "head_of_an_earlier_list", "proof": earlier_list},
        ],
        "refused": [
            {
                "name": "signed_without_device_trust",
                "proof": without_trust,
                "error": "missing_device_trust",
            },
        ],
    })
}

/// The device-trust part of a pull proof whose signature verified, as a
/// browser reads it.
fn device_trust_of(proof: &Value) -> Result<DeviceTrustProof, &'static str> {
    let trust = proof.get("device_trust").ok_or("missing_device_trust")?;
    DeviceTrustProof::from_json(trust).map_err(|error| error.code())
}

fn proof_verifies(proof: &Value, ik_pub: &[u8; 32]) -> Result<String, wire::WireError> {
    let mut body = proof.clone();
    let signature = body.as_object_mut().unwrap().remove("signature").unwrap();
    let signature: [u8; 64] = wire::unb64_array(signature.as_str().unwrap()).unwrap();
    let signed_text = wire::canonical_text(&body);
    // The text the link signs proofs with today is the same.
    assert_eq!(
        crate::cloud::link::canonical_json(&body).unwrap(),
        signed_text
    );
    wire::verify_ed25519(ik_pub, signed_text.as_bytes(), &signature)?;
    Ok(signed_text)
}

fn check_config_pull(v: &Value) {
    let ik_pub: [u8; 32] = bytes(v, "ik_public");
    let node = text(v, "node_id");
    let signed_text = proof_verifies(&v["proof"], &ik_pub).unwrap();
    assert_eq!(signed_text, text(v, "signed_text"));
    let trust = device_trust_of(&v["proof"]).unwrap();
    trust
        .verify(
            &ik_pub,
            &node,
            number(v, "now"),
            number(v, "min_gen") as u32,
        )
        .unwrap();
    assert_eq!(trust.rn, RN);
    assert_eq!(wire::b64(trust.list_id()), text(v, "list_id"));
    for case in cases(v, "negatives") {
        assert_eq!(
            proof_verifies(&case["proof"], &ik_pub),
            Err(wire::WireError::BadSignature),
            "{}",
            case["name"]
        );
    }
    let refused = cases(v, "refused");
    assert!(!refused.is_empty());
    for case in refused {
        proof_verifies(&case["proof"], &ik_pub).unwrap();
        assert_eq!(
            device_trust_of(&case["proof"]).map(|_| ()),
            Err(text(case, "error").as_str()),
            "{}",
            case["name"]
        );
    }
}
