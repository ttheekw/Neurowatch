//! Unit tests for the device-trust formats and rules. The shared fixtures
//! and the checks run on them are in `vectors`.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};

use super::envelope::{
    open_reply, open_request, open_request_with_key, reply_plaintext, seal_reply,
    seal_request_with, EnvelopeError, InnerRequest, OpenContext, OpenedRequest, Recipient,
    ReplyOutcome, ReplyTo, RequestEnvelope, SignedFields, VerifiedRequest, MAX_ENVELOPE_BYTES,
    MAX_PARAMS_BYTES, MAX_REQUEST_LIFETIME_SECS,
};
use super::freshness::{
    Freshness, FreshnessError, ReplayCache, MAX_REPLAY_PER_DEVICE, RN_ROTATION,
};
use super::log::{
    entry_hash, generate_list_id, genesis_hash, head_signing_bytes, Anchor, AnchorComparison,
    DeviceLog, DeviceTrustProof, HeadStatement, LogEntry, LogError, LogOrigin, LogOutcome,
    Prepared,
};
use super::methods::{
    check_list_params, ApplyItem, ApplyParams, ApplyResult, ListResult, ListedDevice, OpResult,
    PairResult, MAX_APPLY_OPS,
};
use super::ops::{
    self, AddedBy, Applied, Change, DeviceRecord, DeviceState, OpError, OpOutcome, OpSigner,
    Operation, SignedOp, Target, MAX_ACTIVE_PER_RECORDER, MAX_ACTIVE_PER_USER,
    MAX_GRANT_LIFETIME_SECS, MAX_LOG_ENTRIES, MAX_OP_BYTES,
};
use super::pairing::{
    confirm_mac, device_record_bytes, pairing_mac, qr_svg, qr_unicode, PairingCode,
    PairingCodeState, PairingDevice, PairingError, PairingGrant, PairingRequest, PairingSecret,
    MAX_PAIRING_FAILURES, PAIRING_CODE_CHARS, PAIRING_CODE_LIFETIME, PAIR_URL,
};
use super::roles::{
    all_mapped_methods, allowed_for_actor, min_role_for_method, ADMIN_METHODS, OWNER_METHODS,
    PAIR_METHOD, RECOVERY_METHODS, VIEWER_METHODS,
};
use super::sealing_key::{
    startup_key, SealingKey, SealingKeyError, SealingKeyStatement, SealingKeys,
    MAX_STATEMENT_LIFETIME_SECS, PREVIOUS_KEY_GRACE, ROTATE_AFTER_SECS, SEALING_KEY_FILE_LEN,
    STATEMENT_LIFETIME_SECS,
};
use super::vectors::{
    add, add_key, device, ik, ik_pub, key, op, op_at, op_id, paired_log, public, sealing_key,
    verified_request, ADMIN, EARLIER_LIST, LIST, NODE, NOW, OTHER_IK, OWNER, PHONE, RECOVERY,
    REPLY_SCALAR, REQUEST_ID, RN, SEAL_GEN, SEAL_SECRET, TENANT, UNKNOWN, VIEWER,
};
use super::wire::{self, FingerprintType, WireError};
use super::{DeviceKind, DeviceRole, PortalActor};

const OTHER_REQUEST_ID: &str = "ffffffffffffffffffffffffffffffff";
const CODE_BYTES: [u8; 10] = [0x8f, 0x3a, 0x51, 0x07, 0xc2, 0x9e, 0x64, 0x1d, 0xb5, 0x20];

/// The Ed25519 identity point (and the X25519 point `u = 1`): small order.
fn small_order_point() -> [u8; 32] {
    let mut point = [0u8; 32];
    point[0] = 1;
    point
}

fn numbered_public(n: u32) -> [u8; 32] {
    let mut seed = [0x77u8; 32];
    seed[..4].copy_from_slice(&n.to_be_bytes());
    SigningKey::from_bytes(&seed).verifying_key().to_bytes()
}

// wire

/// The signing and key-derivation labels of the other protocols in this
/// tree. The private ones are copied here as text; the public ones are
/// read from their crates.
fn other_in_tree_labels() -> Vec<&'static [u8]> {
    vec![
        nw_backup_protocol::seal::WRAP_INFO,
        nw_backup_protocol::ticket::TICKET_DOMAIN,
        nw_backup_protocol::ticket::FILE_TOKEN_DOMAIN,
        b"nw-backup/1 hello\0",
        b"nw-backup/1 renew\0",
        nw_service_protocol::SERVICE_TICKET_DOMAIN,
        nw_service_protocol::KEY_LIST_DOMAIN,
        nw_service_protocol::REVOCATIONS_DOMAIN,
        b"nw-service/1 entitlement\0",
        b"nw-service/1 instance\0",
        b"nw-service/1 report\0",
    ]
}

#[test]
fn labels_are_distinct_and_none_is_a_prefix_of_another() {
    let mut labels: Vec<&[u8]> = wire::ALL_LABELS.to_vec();
    labels.extend(other_in_tree_labels());
    assert_eq!(labels.len(), 18 + 11);
    // Transport names (TLS application protocols and exporter labels) are
    // not signed over, but no device-trust label may start with one or be
    // the start of one either.
    let transport: [&[u8]; 3] = [
        nw_backup_protocol::ALPN,
        nw_backup_protocol::EXPORTER_LABEL,
        b"nw-analytics/1",
    ];
    for label in wire::ALL_LABELS {
        for name in transport {
            assert!(
                !label.starts_with(name) && !name.starts_with(label),
                "{} and {} overlap",
                String::from_utf8_lossy(label),
                String::from_utf8_lossy(name)
            );
        }
    }
    for (i, a) in labels.iter().enumerate() {
        for (j, b) in labels.iter().enumerate() {
            if i != j {
                assert!(
                    !b.starts_with(a),
                    "{} is a prefix of {}",
                    String::from_utf8_lossy(a),
                    String::from_utf8_lossy(b)
                );
            }
        }
    }
    for label in wire::ALL_LABELS {
        assert!(label.starts_with(b"nw-"));
        assert_eq!(label.iter().position(|b| *b == 0), Some(label.len() - 1));
    }
}

#[test]
fn length_prefixes() {
    assert_eq!(wire::lp(b"abc").unwrap(), vec![0, 3, b'a', b'b', b'c']);
    assert_eq!(wire::lp(b"").unwrap(), vec![0, 0]);
    assert_eq!(wire::lp(&vec![1u8; 65_535]).unwrap().len(), 65_537);
    assert_eq!(wire::lp(&vec![1u8; 65_536]), Err(WireError::TooLong));
}

#[test]
fn crockford_base32() {
    assert_eq!(wire::crockford_encode(&[0xff]), "ZW");
    assert_eq!(wire::crockford_decode("ZW").unwrap(), vec![0xff]);
    assert_eq!(wire::crockford_decode("zw").unwrap(), vec![0xff]);
    let ones = [0x08, 0x42, 0x10, 0x84, 0x21];
    assert_eq!(wire::crockford_encode(&ones), "11111111");
    assert_eq!(wire::crockford_decode("iIlL-1111").unwrap(), ones);
    assert_eq!(wire::crockford_decode("oO00-0000").unwrap(), [0u8; 5]);
    // `U` is not in the alphabet; leftover bits must be zero.
    assert!(wire::crockford_decode("U0000000").is_err());
    assert!(wire::crockford_decode("ZX").is_err());
    for len in 0..24u32 {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
        assert_eq!(
            wire::crockford_decode(&wire::crockford_encode(&bytes)).unwrap(),
            bytes
        );
    }
}

#[test]
fn fingerprints_and_device_ids() {
    let owner = public(OWNER);
    let fp = wire::fingerprint(FingerprintType::DeviceEd25519, &owner);
    let groups: Vec<&str> = fp.split('-').collect();
    assert_eq!(groups.len(), 4);
    for group in groups {
        assert_eq!(group.len(), 5);
        assert!(group.bytes().all(|b| wire::CROCKFORD_ALPHABET.contains(&b)));
    }
    let id = wire::device_id(&owner);
    assert_eq!(id.len(), 26);
    // Both are the same hash: the fingerprint is the id's first 100 bits.
    assert_eq!(fp.replace('-', ""), id[..20]);
    let hash = wire::fp_hash(FingerprintType::DeviceEd25519, &owner);
    assert_eq!(wire::crockford_decode(&id).unwrap(), hash[..16]);
    // The type is hashed in.
    let all: BTreeSet<String> = FingerprintType::ALL
        .iter()
        .map(|ty| wire::fingerprint(*ty, &owner))
        .collect();
    assert_eq!(all.len(), 4);
    assert_ne!(id, wire::device_id(&public(ADMIN)));
}

#[test]
fn strict_json_refuses_duplicate_keys_at_any_depth() {
    for text in [
        r#"{"a":1,"a":2}"#,
        r#"{"a":1,"a":2}"#,
        r#"{"x":[{"b":{"c":1,"c":1}}]}"#,
        r#"[{"a":{"b":null,"b":null}}]"#,
    ] {
        assert_eq!(
            wire::parse_strict_json(text),
            Err(WireError::DuplicateKey),
            "{text}"
        );
    }
    let value = wire::parse_strict_json(r#"{"a":{"a":1},"b":[{"a":1},{"a":2}]}"#).unwrap();
    assert_eq!(value, json!({"a": {"a": 1}, "b": [{"a": 1}, {"a": 2}]}));
    assert!(wire::parse_strict_json(r#"{"a":1} {}"#).is_err());
    assert!(wire::parse_strict_json(r#"{"a":1"#).is_err());
    assert!(wire::parse_strict_object("[1]").is_err());
    assert_eq!(
        wire::parse_strict_object(r#" {"a":true} "#).unwrap()["a"],
        json!(true)
    );
}

#[test]
fn canonical_text_sorts_keys_and_has_no_spaces() {
    let value = json!({"b": 1, "a": [{"d": true, "c": null}], "é": "x\"y"});
    assert_eq!(
        wire::canonical_text(&value),
        r#"{"a":[{"c":null,"d":true}],"b":1,"é":"x\"y"}"#
    );
}

#[test]
fn base64url_is_strict() {
    assert_eq!(wire::b64(&[0xfb, 0xff]), "-_8");
    assert_eq!(wire::unb64("-_8").unwrap(), vec![0xfb, 0xff]);
    for bad in ["-_8=", "+/8", "-_9", "A"] {
        assert!(wire::unb64(bad).is_err(), "{bad}");
    }
    assert!(wire::unb64_array::<2>("-_8").is_ok());
    assert!(wire::unb64_array::<3>("-_8").is_err());
}

#[test]
fn constant_time_comparison() {
    assert!(wire::ct_eq(b"abc", b"abc"));
    assert!(wire::ct_eq(b"", b""));
    assert!(!wire::ct_eq(b"abc", b"abd"));
    assert!(!wire::ct_eq(b"abc", b"ab"));
}

#[test]
fn ed25519_refuses_small_order_keys_and_verifies_strictly() {
    let message = b"message";
    let sig = key(OWNER).sign(message).to_bytes();
    assert_eq!(wire::verify_ed25519(&public(OWNER), message, &sig), Ok(()));
    assert_eq!(
        wire::verify_ed25519(&public(OWNER), b"other", &sig),
        Err(WireError::BadSignature)
    );
    assert_eq!(
        wire::verify_ed25519(&public(ADMIN), message, &sig),
        Err(WireError::BadSignature)
    );
    assert!(wire::is_usable_ed25519(&public(OWNER)));
    for point in [small_order_point(), [0u8; 32]] {
        assert!(!wire::is_usable_ed25519(&point));
        assert_eq!(
            wire::verify_ed25519(&point, message, &sig),
            Err(WireError::BadKey)
        );
    }
}

#[test]
fn x25519_refuses_low_order_points() {
    let (a, b) = ([5u8; 32], [6u8; 32]);
    assert_eq!(
        wire::x25519(&a, &wire::x25519_public(&b)).unwrap(),
        wire::x25519(&b, &wire::x25519_public(&a)).unwrap()
    );
    assert!(!wire::is_low_order_x25519(&wire::x25519_public(&a)));
    for point in [[0u8; 32], small_order_point()] {
        assert!(wire::is_low_order_x25519(&point));
        assert_eq!(wire::x25519(&a, &point), Err(WireError::LowOrderPoint));
    }
}

#[test]
fn hkdf_matches_rfc_5869_test_case_1() {
    let ikm = [0x0b; 22];
    let salt: Vec<u8> = (0x00..=0x0c).collect();
    let info: Vec<u8> = (0xf0..=0xf9).collect();
    let okm = wire::hkdf_sha256(&salt, &ikm, &info).unwrap();
    assert_eq!(
        wire::hex(&okm),
        "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
    );
}

#[test]
fn plain_text_labels_and_ids() {
    assert!(wire::is_plain_text("Kitchen tablet", 64));
    assert!(wire::is_plain_text("Café ☕", 64));
    assert!(wire::is_plain_text(&"x".repeat(64), 64));
    assert!(!wire::is_plain_text(&"x".repeat(65), 64));
    for bad in [
        "a\nb",
        "a\u{0}b",
        "a\u{202e}b",
        "a\u{200b}b",
        "a\u{2066}b",
        "\u{feff}a",
    ] {
        assert!(!wire::is_plain_text(bad, 64), "{bad:?}");
    }
    // Ids: 1 to 64 ASCII letters, digits, '-' or '_'.
    let (longest, too_long) = ("u".repeat(64), "u".repeat(65));
    for good in [
        NODE,
        TENANT,
        "user-owner",
        "org_recovery",
        "A",
        longest.as_str(),
    ] {
        assert!(wire::is_valid_id(good), "{good:?}");
    }
    for bad in [
        "",
        too_long.as_str(),
        "user:1",
        "user 1",
        "a&k=x",
        "a#b",
        "a=b",
        "a/b",
        "a.b",
        "us\u{e9}r",
        "user\u{200b}",
        "user\n",
    ] {
        assert!(!wire::is_valid_id(bad), "{bad:?}");
    }
}

#[test]
fn labels_refuse_invisible_and_direction_characters() {
    let ranges = [
        ('\u{00ad}', '\u{00ad}'),
        ('\u{0600}', '\u{0605}'),
        ('\u{061c}', '\u{061c}'),
        ('\u{06dd}', '\u{06dd}'),
        ('\u{070f}', '\u{070f}'),
        ('\u{08e2}', '\u{08e2}'),
        ('\u{180e}', '\u{180e}'),
        ('\u{200b}', '\u{200f}'),
        ('\u{2028}', '\u{202e}'),
        ('\u{2060}', '\u{2064}'),
        ('\u{2066}', '\u{2069}'),
        ('\u{206a}', '\u{206f}'),
        ('\u{3164}', '\u{3164}'),
        ('\u{feff}', '\u{feff}'),
        ('\u{fff9}', '\u{fffb}'),
        ('\u{110bd}', '\u{110bd}'),
        ('\u{13430}', '\u{1343f}'),
        ('\u{1bca0}', '\u{1bca3}'),
        ('\u{1d173}', '\u{1d17a}'),
        ('\u{e0000}', '\u{e007f}'),
    ];
    let refused: Vec<char> = ranges
        .into_iter()
        .flat_map(|(first, last)| first..=last)
        .collect();
    // Every tag character, the language tag and the cancel tag included.
    assert!(refused.contains(&'\u{e0001}') && refused.contains(&'\u{e007f}'));
    for c in refused {
        assert!(wire::is_invisible_or_format(c), "U+{:04X}", u32::from(c));
        for label in [format!("a{c}b"), format!("{c}ab"), format!("ab{c}")] {
            assert!(!wire::is_plain_text(&label, 64), "U+{:04X}", u32::from(c));
        }
    }
    // Visible text, accents, other scripts and an emoji with its variation
    // selector stay allowed.
    for good in [
        "Kitchen tablet",
        "Caf\u{e9}",
        "\u{645}\u{637}\u{628}\u{62e}",
        "\u{5bb6}\u{306e}PC",
        "\u{2615}\u{fe0f}",
        "Hyphen-ated",
    ] {
        assert!(wire::is_plain_text(good, 64), "{good:?}");
    }
}

#[test]
fn roles_and_kinds_parse_and_order() {
    assert!(DeviceRole::Viewer < DeviceRole::Admin && DeviceRole::Admin < DeviceRole::Owner);
    for role in DeviceRole::ALL {
        assert_eq!(DeviceRole::parse(role.as_str()), Some(role));
        assert_eq!(role.to_string(), role.as_str());
    }
    for kind in DeviceKind::ALL {
        assert_eq!(DeviceKind::parse(kind.as_str()), Some(kind));
        assert_eq!(kind.to_string(), kind.as_str());
    }
    assert_eq!(DeviceRole::parse("Owner"), None);
    assert!(DeviceKind::Phone.is_interactive());
    assert!(!DeviceKind::Recovery.is_interactive() && !DeviceKind::Mcp.is_interactive());
}

// sealing_key

#[test]
fn sealing_key_statement_verification() {
    let ik_pub = ik_pub();
    let statement = sealing_key().statement(&ik(), NODE).unwrap();
    assert_eq!(statement.not_before, NOW);
    assert_eq!(statement.not_after, NOW + STATEMENT_LIFETIME_SECS);
    assert_eq!(statement.verify(&ik_pub, NODE, NOW, SEAL_GEN), Ok(()));
    assert_eq!(
        statement.verify(&ik_pub, "other-node", NOW, 0),
        Err(SealingKeyError::WrongNode)
    );
    assert_eq!(
        statement.verify(&ik_pub, NODE, statement.not_after, 0),
        Err(SealingKeyError::Expired)
    );
    assert_eq!(
        statement.verify(&ik_pub, NODE, NOW, SEAL_GEN + 1),
        Err(SealingKeyError::GenTooLow)
    );
    assert_eq!(
        statement.verify(&public(OTHER_IK), NODE, NOW, 0),
        Err(SealingKeyError::BadSignature)
    );
    let mut changed = statement.clone();
    changed.seal_pub[0] ^= 1;
    assert_eq!(
        changed.verify(&ik_pub, NODE, NOW, 0),
        Err(SealingKeyError::BadSignature)
    );
    let seal_pub = statement.seal_pub;
    let lifetime = |not_before, not_after| {
        SealingKeyStatement::sign(&ik(), NODE, &seal_pub, SEAL_GEN, not_before, not_after)
            .unwrap()
            .verify(&ik_pub, NODE, NOW, 0)
    };
    assert_eq!(lifetime(NOW, NOW + MAX_STATEMENT_LIFETIME_SECS), Ok(()));
    assert_eq!(
        lifetime(NOW, NOW + MAX_STATEMENT_LIFETIME_SECS + 1),
        Err(SealingKeyError::Lifetime)
    );
    assert_eq!(lifetime(NOW, NOW), Err(SealingKeyError::Lifetime));
    assert_eq!(
        SealingKeyStatement::sign(&ik(), NODE, &seal_pub, 0, NOW, NOW + 1),
        Err(SealingKeyError::Malformed)
    );
}

#[test]
fn sealing_key_statement_parsing_is_strict() {
    let statement = sealing_key().statement(&ik(), NODE).unwrap();
    let good = statement.to_json();
    assert_eq!(SealingKeyStatement::from_json(&good), Ok(statement));
    let mut extra = good.clone();
    extra["extra"] = json!(1);
    let mut version = good.clone();
    version["v"] = json!(2);
    let mut zero_gen = good.clone();
    zero_gen["gen"] = json!(0);
    let mut missing = good.clone();
    missing.as_object_mut().unwrap().remove("sig");
    let mut short_sig = good.clone();
    short_sig["sig"] = json!(wire::b64(&[0u8; 63]));
    for (value, error) in [
        (extra, SealingKeyError::Malformed),
        (version, SealingKeyError::Version),
        (zero_gen, SealingKeyError::Malformed),
        (missing, SealingKeyError::Malformed),
        (short_sig, SealingKeyError::Malformed),
    ] {
        assert_eq!(SealingKeyStatement::from_json(&value), Err(error));
    }
}

#[test]
fn sealing_key_file_and_debug() {
    let sealing = sealing_key();
    assert_eq!(sealing.public(), wire::x25519_public(&SEAL_SECRET));
    let bytes = sealing.to_file_bytes();
    assert_eq!(bytes.len(), SEALING_KEY_FILE_LEN);
    assert_eq!(SEALING_KEY_FILE_LEN, 44);
    assert_eq!(bytes[..4], SEAL_GEN.to_be_bytes());
    assert_eq!(bytes[4..12], NOW.to_be_bytes());
    assert_eq!(bytes[12..], SEAL_SECRET);
    // The creation time is in the file, so the statement is the same after
    // a restart.
    let back = SealingKey::from_file_bytes(&bytes).unwrap();
    assert_eq!(
        (back.gen(), back.public(), back.created_at()),
        (SEAL_GEN, sealing.public(), NOW)
    );
    assert_eq!(
        back.statement(&ik(), NODE).unwrap(),
        sealing.statement(&ik(), NODE).unwrap()
    );
    for short in [36, 43] {
        assert_eq!(
            SealingKey::from_file_bytes(&bytes[..short]).unwrap_err(),
            SealingKeyError::BadFile
        );
    }
    let mut longer = bytes.to_vec();
    longer.push(0);
    assert_eq!(
        SealingKey::from_file_bytes(&longer).unwrap_err(),
        SealingKeyError::BadFile
    );
    let mut zero_gen = bytes.to_vec();
    zero_gen[..4].copy_from_slice(&[0; 4]);
    assert_eq!(
        SealingKey::from_file_bytes(&zero_gen).unwrap_err(),
        SealingKeyError::BadFile
    );
    let debug = format!("{sealing:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("17, 17"));
    assert!(!debug.contains(&wire::b64(&SEAL_SECRET)));
    let (a, b) = (
        SealingKey::generate(1, NOW).unwrap(),
        SealingKey::generate(1, NOW).unwrap(),
    );
    assert_ne!(a.public(), b.public());
}

#[test]
fn sealing_keys_rotate_with_a_grace_window() {
    let start = Instant::now();
    let mut keys = SealingKeys::new(sealing_key(), SEAL_GEN).unwrap();
    let old = keys.current().public();
    assert!(!keys.needs_rotation(NOW + ROTATE_AFTER_SECS - 1));
    assert!(keys.needs_rotation(NOW + ROTATE_AFTER_SECS));
    let gen = keys.rotate(NOW + ROTATE_AFTER_SECS, start).unwrap().gen();
    assert_eq!(gen, SEAL_GEN + 1);
    assert_eq!(keys.highest_gen(), SEAL_GEN + 1);
    assert_ne!(keys.current().public(), old);
    assert_eq!(keys.current().created_at(), NOW + ROTATE_AFTER_SECS);
    assert!(!keys.needs_rotation(NOW + ROTATE_AFTER_SECS));
    let in_grace = start + PREVIOUS_KEY_GRACE - Duration::from_secs(1);
    let after = start + PREVIOUS_KEY_GRACE;
    assert_eq!(
        keys.key_for_gen(SEAL_GEN, in_grace).map(SealingKey::public),
        Some(old)
    );
    assert!(keys.key_for_gen(SEAL_GEN, after).is_none());
    assert!(keys.key_for_gen(SEAL_GEN - 1, start).is_none());
    assert_eq!(
        keys.key_for_gen(SEAL_GEN + 1, after).map(SealingKey::gen),
        Some(SEAL_GEN + 1)
    );
    keys.forget_expired(in_grace);
    assert!(keys.key_for_gen(SEAL_GEN, in_grace).is_some());
    keys.forget_expired(after);
    assert!(keys.key_for_gen(SEAL_GEN, start).is_none());
}

#[test]
fn sealing_key_generations_never_go_back() {
    assert_eq!(
        SealingKeys::new(sealing_key(), SEAL_GEN + 1).unwrap_err(),
        SealingKeyError::GenWentBack
    );
    let mut keys = SealingKeys::new(sealing_key(), SEAL_GEN).unwrap();
    let same_gen = SealingKey::from_secret(SEAL_GEN, [18; 32], NOW).unwrap();
    assert_eq!(
        keys.rotate_to(same_gen, Instant::now()).unwrap_err(),
        SealingKeyError::GenWentBack
    );
    assert_eq!(keys.highest_gen(), SEAL_GEN);
    // A start without a readable key file goes one generation up.
    let ephemeral = SealingKeys::ephemeral(7, NOW).unwrap();
    assert_eq!(ephemeral.highest_gen(), 8);
    assert_eq!(ephemeral.current().created_at(), NOW);
    assert_eq!(
        SealingKeys::ephemeral(u32::MAX, NOW).unwrap_err(),
        SealingKeyError::GenExhausted
    );
    assert_eq!(
        SealingKey::from_secret(0, [1; 32], NOW).unwrap_err(),
        SealingKeyError::BadFile
    );
}

#[test]
fn the_key_file_is_kept_at_start_up_only_while_it_is_current() {
    let file = || Some(sealing_key());
    // Young enough, and not below the stored generation: kept.
    let kept = startup_key(file(), SEAL_GEN, NOW + 60).unwrap();
    assert!(!kept.is_new);
    assert_eq!(kept.key.public(), sealing_key().public());
    // The stored generation is lower than the file's (a crash before the
    // database write): still the file's key, whose generation the
    // recorder then stores.
    assert!(!startup_key(file(), SEAL_GEN - 1, NOW + 60).unwrap().is_new);
    // The file is older than the stored generation (put back from an old
    // copy): a new key above both.
    let restored = startup_key(file(), SEAL_GEN + 4, NOW + 60).unwrap();
    assert!(restored.is_new);
    assert_eq!(restored.key.gen(), SEAL_GEN + 5);
    assert_ne!(restored.key.public(), sealing_key().public());
    assert_eq!(restored.key.created_at(), NOW + 60);
    // Due for rotation while the recorder was off, or its statement has
    // expired: a new key one generation up.
    let due = startup_key(file(), SEAL_GEN, NOW + ROTATE_AFTER_SECS).unwrap();
    assert!(due.is_new);
    assert_eq!(due.key.gen(), SEAL_GEN + 1);
    let expired = startup_key(file(), SEAL_GEN, NOW + STATEMENT_LIFETIME_SECS).unwrap();
    assert!(expired.is_new);
    assert_eq!(expired.key.gen(), SEAL_GEN + 1);
    // No file yet: the first key is generation 1, or one above the stored.
    let first = startup_key(None, 0, NOW).unwrap();
    assert!(first.is_new);
    assert_eq!(first.key.gen(), 1);
    assert_eq!(startup_key(None, 9, NOW).unwrap().key.gen(), 10);
    assert_eq!(
        startup_key(None, u32::MAX, NOW).unwrap_err(),
        SealingKeyError::GenExhausted
    );
}

// envelope

fn reply_key() -> [u8; 32] {
    wire::x25519_public(&REPLY_SCALAR)
}

fn fields(p: &str) -> SignedFields<'_> {
    SignedFields {
        id: REQUEST_ID,
        rn: RN,
        iat: NOW,
        exp: NOW + 60,
        reply_key: reply_key(),
        p,
    }
}

fn sign_to(device: &SigningKey, to: &Recipient<'_>, method: &str, p: &str) -> InnerRequest {
    InnerRequest::sign(device, to, method, &fields(p)).unwrap()
}

/// `p` signed by the device `seed` for `method` to this recorder.
fn sign(seed: u8, method: &str, p: &str) -> InnerRequest {
    let (ik_pub, seal_pub) = (ik_pub(), sealing_key().public());
    let to = Recipient {
        node_id: NODE,
        ik_pub: &ik_pub,
        seal_pub: &seal_pub,
    };
    sign_to(&key(seed), &to, method, p)
}

fn seal(inner_text: &str, method: &str) -> Value {
    let seal_pub = sealing_key().public();
    seal_request_with(
        &[3; 32], &[4; 12], &seal_pub, SEAL_GEN, NODE, method, inner_text,
    )
    .unwrap()
    .to_json()
}

fn open(envelope: &Value, method: &str, request_id: &str) -> Result<OpenedRequest, EnvelopeError> {
    let keys = SealingKeys::new(sealing_key(), SEAL_GEN).unwrap();
    let ik_pub = ik_pub();
    let ctx = OpenContext {
        node_id: NODE,
        ik_pub: &ik_pub,
        method,
        request_id,
    };
    open_request(&keys, Instant::now(), &ctx, envelope)
}

/// A verified request from the device `seed` with `id` and `rn`.
fn verified(seed: u8, id: &str, rn: [u8; 16]) -> VerifiedRequest {
    let (ik_pub, seal_pub) = (ik_pub(), sealing_key().public());
    let to = Recipient {
        node_id: NODE,
        ik_pub: &ik_pub,
        seal_pub: &seal_pub,
    };
    let signed = SignedFields {
        id,
        rn,
        ..fields("{}")
    };
    let inner = InnerRequest::sign(&key(seed), &to, "events.list", &signed).unwrap();
    open(&seal(&inner.to_text(), "events.list"), "events.list", id)
        .unwrap()
        .verify_signature()
        .unwrap()
}

#[test]
fn sealed_request_round_trip() {
    let inner = sign(OWNER, "camera.list", r#"{"camera_id":"cam-1"}"#);
    let envelope = seal(&inner.to_text(), "camera.list");
    let opened = open(&envelope, "camera.list", REQUEST_ID).unwrap();
    assert_eq!(opened.gen(), SEAL_GEN);
    assert_eq!(opened.method(), "camera.list");
    assert_eq!(opened.inner(), &inner);
    assert_eq!(opened.device(), &public(OWNER));
    assert_eq!(opened.request_id(), REQUEST_ID);
    let request = opened.verify_signature().unwrap();
    assert_eq!(request.method(), "camera.list");
    assert_eq!(request.request_id(), REQUEST_ID);
    assert_eq!(request.rn(), &RN);
    assert_eq!(request.reply_key(), &reply_key());
    assert_eq!((request.iat(), request.exp()), (NOW, NOW + 60));
    assert_eq!(request.params()["camera_id"], json!("cam-1"));
    let parsed = RequestEnvelope::parse_text(&envelope.to_string()).unwrap();
    assert_eq!(parsed.to_json(), envelope);
}

#[test]
fn debug_output_hides_parameters_reply_keys_results_and_macs() {
    let inner = sign(OWNER, "camera.add", r#"{"password":"hunter2-in-p"}"#);
    let reply_key = reply_key();
    let hidden = [
        "hunter2-in-p".to_owned(),
        wire::b64(&reply_key),
        format!("{reply_key:?}"),
        wire::hex(&reply_key),
    ];
    let envelope = seal(&inner.to_text(), "camera.add");
    let opened = open(&envelope, "camera.add", REQUEST_ID).unwrap();
    let opened_text = format!("{opened:?}");
    let verified = opened.verify_signature().unwrap();
    let to = ReplyTo {
        node_id: NODE,
        method: "camera.add",
        request_id: REQUEST_ID,
        reply_key: &reply_key,
    };
    let outcome = ReplyOutcome::Ok(json!({"password": "hunter2-in-p"}));
    let shown = [
        format!("{inner:?}"),
        opened_text,
        format!("{verified:?}"),
        format!("{:?}", inner.signed_fields()),
        format!("{to:?}"),
        format!("{outcome:?}"),
    ];
    for text in &shown {
        for secret in &hidden {
            assert!(!text.contains(secret.as_str()), "{text}");
        }
        assert!(text.contains("<redacted>"), "{text}");
    }
    // What is shown still says which request it was.
    let verified_text = format!("{verified:?}");
    assert!(verified_text.contains(REQUEST_ID) && verified_text.contains("camera.add"));
    assert!(verified_text.contains(&wire::device_id(&public(OWNER))));

    let secret = PairingSecret::from_bytes(CODE_BYTES);
    let request = pairing_request(&secret, 40, "Laptop", TENANT);
    let request_text = format!("{request:?}");
    for mac in [
        wire::b64(&request.mac),
        format!("{:?}", request.mac),
        wire::hex(&request.mac),
    ] {
        assert!(!request_text.contains(&mac), "{request_text}");
    }
    assert!(request_text.contains("<redacted>") && request_text.contains("Laptop"));
}

#[test]
fn sealed_request_is_bound_to_method_generation_and_key() {
    let inner = sign(OWNER, "camera.list", "{}");
    let envelope = seal(&inner.to_text(), "camera.list");
    // The method and generation are in the AAD.
    assert_eq!(
        open(&envelope, "camera.add", REQUEST_ID).unwrap_err(),
        EnvelopeError::Unopenable
    );
    let mut other_gen = envelope.clone();
    other_gen["gen"] = json!(SEAL_GEN + 1);
    assert_eq!(
        open(&other_gen, "camera.list", REQUEST_ID).unwrap_err(),
        EnvelopeError::SealingKeyChanged
    );
    let ik_pub = ik_pub();
    let ctx = OpenContext {
        node_id: NODE,
        ik_pub: &ik_pub,
        method: "camera.list",
        request_id: REQUEST_ID,
    };
    let parsed = RequestEnvelope::from_json(&envelope).unwrap();
    let other_key = SealingKey::from_secret(SEAL_GEN, [18; 32], NOW).unwrap();
    assert_eq!(
        open_request_with_key(&other_key, &ctx, &parsed).unwrap_err(),
        EnvelopeError::Unopenable
    );
    let other_node = OpenContext {
        node_id: "other-node",
        ..ctx
    };
    assert_eq!(
        open_request_with_key(&sealing_key(), &other_node, &parsed).unwrap_err(),
        EnvelopeError::Unopenable
    );
    // Any changed byte.
    for field in ["epk", "nonce", "ct"] {
        let mut bytes = wire::unb64(envelope[field].as_str().unwrap()).unwrap();
        bytes[0] ^= 1;
        let mut tampered = envelope.clone();
        tampered[field] = json!(wire::b64(&bytes));
        let error = open(&tampered, "camera.list", REQUEST_ID).unwrap_err();
        assert_eq!(error, EnvelopeError::Unopenable, "{field}");
        assert!(error.is_unopened());
        assert_eq!(error.plaintext_code(), "unopenable");
    }
    assert_eq!(
        EnvelopeError::SealingKeyChanged.plaintext_code(),
        "sealing_key_changed"
    );
    assert!(!EnvelopeError::BadSignature.is_unopened());
    // Strict envelope.
    let mut extra = envelope.clone();
    extra["requester"] = json!({"role": "owner"});
    let mut version = envelope.clone();
    version["v"] = json!(1);
    for bad in [extra, version] {
        assert_eq!(
            open(&bad, "camera.list", REQUEST_ID).unwrap_err(),
            EnvelopeError::Malformed
        );
    }
    let duplicate = format!("{{\"v\":2,{}", &envelope.to_string()[1..]);
    assert_eq!(
        RequestEnvelope::parse_text(&duplicate).unwrap_err(),
        EnvelopeError::Malformed
    );
    let huge = json!({
        "v": 2,
        "gen": SEAL_GEN,
        "epk": "",
        "nonce": "",
        "ct": "A".repeat(MAX_ENVELOPE_BYTES),
    });
    assert_eq!(
        open(&huge, "camera.list", REQUEST_ID).unwrap_err(),
        EnvelopeError::TooLarge
    );
}

#[test]
fn sealed_request_id_must_be_the_relayed_id() {
    let inner = sign(OWNER, "camera.list", "{}");
    let envelope = seal(&inner.to_text(), "camera.list");
    assert_eq!(
        open(&envelope, "camera.list", OTHER_REQUEST_ID).unwrap_err(),
        EnvelopeError::IdMismatch
    );
    assert_eq!(
        open(&envelope, "camera.list", "not-a-request-id").unwrap_err(),
        EnvelopeError::Malformed
    );
}

#[test]
fn the_device_signature_covers_the_recipient_and_the_method() {
    let device = key(OWNER);
    let (ik_pub, other_ik) = (ik_pub(), public(OTHER_IK));
    let (seal_pub, other_seal) = (sealing_key().public(), wire::x25519_public(&[18; 32]));
    let to = Recipient {
        node_id: NODE,
        ik_pub: &ik_pub,
        seal_pub: &seal_pub,
    };
    let for_other_ik = Recipient {
        ik_pub: &other_ik,
        ..to
    };
    let for_other_seal = Recipient {
        seal_pub: &other_seal,
        ..to
    };
    let for_other_node = Recipient {
        node_id: "other-node",
        ..to
    };
    let mut changed_after_signing = sign(OWNER, "camera.list", "{}");
    changed_after_signing.p = r#"{"camera_id":"cam-2"}"#.to_owned();
    let mut other_device = sign(OWNER, "camera.list", "{}");
    other_device.dev = public(ADMIN);
    let refused = [
        sign_to(&device, &for_other_ik, "camera.list", "{}"),
        sign_to(&device, &for_other_seal, "camera.list", "{}"),
        sign_to(&device, &for_other_node, "camera.list", "{}"),
        sign_to(&device, &to, "camera.add", "{}"),
        changed_after_signing,
        other_device,
    ];
    for inner in refused {
        let opened = open(
            &seal(&inner.to_text(), "camera.list"),
            "camera.list",
            REQUEST_ID,
        );
        assert_eq!(
            opened.unwrap().verify_signature().unwrap_err(),
            EnvelopeError::BadSignature
        );
    }
}

#[test]
fn inner_request_parsing_is_strict() {
    let parse =
        |inner: &InnerRequest| InnerRequest::parse(inner.to_text().as_bytes()).map(|(i, _)| i);
    let good = sign(OWNER, "camera.list", "{}");
    assert_eq!(parse(&good), Ok(good.clone()));
    let duplicate = format!("{{\"id\":\"{REQUEST_ID}\",{}", &good.to_text()[1..]);
    assert_eq!(
        InnerRequest::parse(duplicate.as_bytes()).unwrap_err(),
        EnvelopeError::DuplicateKey
    );
    let mut extra = good.to_json();
    extra["params"] = json!({});
    assert_eq!(
        InnerRequest::parse(extra.to_string().as_bytes()).unwrap_err(),
        EnvelopeError::InnerMalformed
    );
    assert_eq!(
        InnerRequest::parse(b"\xff").unwrap_err(),
        EnvelopeError::InnerMalformed
    );
    let with = |change: &dyn Fn(&mut InnerRequest)| {
        let mut inner = good.clone();
        change(&mut inner);
        parse(&inner)
    };
    assert!(with(&|i| i.exp = i.iat + MAX_REQUEST_LIFETIME_SECS).is_ok());
    let refused: [(&dyn Fn(&mut InnerRequest), EnvelopeError); 9] = [
        (
            &|i| i.exp = i.iat + MAX_REQUEST_LIFETIME_SECS + 1,
            EnvelopeError::Lifetime,
        ),
        (&|i| i.exp = i.iat, EnvelopeError::Lifetime),
        (
            &|i| i.id = REQUEST_ID.to_uppercase(),
            EnvelopeError::InnerMalformed,
        ),
        (&|i| i.reply_key = [0; 32], EnvelopeError::BadReplyKey),
        (
            &|i| i.reply_key = small_order_point(),
            EnvelopeError::BadReplyKey,
        ),
        (
            &|i| i.dev = small_order_point(),
            EnvelopeError::BadDeviceKey,
        ),
        (
            &|i| i.p = r#"{"a":1,"a":2}"#.to_owned(),
            EnvelopeError::DuplicateKey,
        ),
        (&|i| i.p = "[1]".to_owned(), EnvelopeError::InnerMalformed),
        (
            &|i| i.p = format!(r#"{{"a":"{}"}}"#, "x".repeat(MAX_PARAMS_BYTES)),
            EnvelopeError::ParamsTooLarge,
        ),
    ];
    for (change, error) in refused {
        assert_eq!(with(change), Err(error));
    }
}

#[test]
fn sealed_reply_round_trip() {
    let head = paired_log().head_statement(&ik(), NOW).unwrap();
    let reply_key = reply_key();
    let to = ReplyTo {
        node_id: NODE,
        method: "camera.list",
        request_id: REQUEST_ID,
        reply_key: &reply_key,
    };
    let outcome = ReplyOutcome::Ok(json!({"cameras": []}));
    let envelope = seal_reply(&to, &outcome, &head).unwrap().to_json();
    let reply = open_reply(&REPLY_SCALAR, NODE, "camera.list", REQUEST_ID, &envelope).unwrap();
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["result"], json!({"cameras": []}));
    let signed_head = HeadStatement::from_json(&reply["head"]).unwrap();
    assert_eq!(signed_head, head);
    assert_eq!(signed_head.verify(&ik_pub(), NODE), Ok(()));
    // A reply opens only for its own method, request and key.
    for (method, id) in [
        ("camera.add", REQUEST_ID),
        ("camera.list", OTHER_REQUEST_ID),
    ] {
        assert_eq!(
            open_reply(&REPLY_SCALAR, NODE, method, id, &envelope).unwrap_err(),
            EnvelopeError::Unopenable
        );
    }
    assert_eq!(
        open_reply(&[6; 32], NODE, "camera.list", REQUEST_ID, &envelope).unwrap_err(),
        EnvelopeError::Unopenable
    );
}

#[test]
fn a_stale_reply_carries_the_current_value() {
    let head = paired_log().head_statement(&ik(), NOW).unwrap();
    let outcome = ReplyOutcome::Err {
        error: "the request is stale".into(),
        code: "stale".into(),
        rn: Some([9; 16]),
    };
    let text = reply_plaintext(&outcome, &head);
    assert!(text.starts_with(r#"{"code":"stale","error":"the request is stale","head":{"#));
    assert!(text.ends_with(&format!(r#""ok":false,"rn":"{}"}}"#, wire::b64(&[9; 16]))));
    let reply_key = reply_key();
    let to = ReplyTo {
        node_id: NODE,
        method: "events.list",
        request_id: REQUEST_ID,
        reply_key: &reply_key,
    };
    let envelope = seal_reply(&to, &outcome, &head).unwrap().to_json();
    let reply = open_reply(&REPLY_SCALAR, NODE, "events.list", REQUEST_ID, &envelope).unwrap();
    assert_eq!(reply["rn"], json!(wire::b64(&[9; 16])));
    assert_eq!(reply["ok"], json!(false));
}

// freshness

/// `[1; 16]`, `[2; 16]`, ... in turn.
fn counter() -> impl FnMut() -> Result<[u8; 16], FreshnessError> {
    let mut next = 0u8;
    move || {
        next += 1;
        Ok([next; 16])
    }
}

#[test]
fn freshness_rotates_every_two_minutes_and_keeps_three() {
    let start = Instant::now();
    let mut values = counter();
    let mut freshness = Freshness::with_value([0; 16], start);
    let almost = start + RN_ROTATION - Duration::from_secs(1);
    assert_eq!(freshness.refresh_with(almost, &mut values), Ok(false));
    assert_eq!((freshness.epoch(), freshness.current()), (0, [0; 16]));
    assert_eq!(
        freshness.refresh_with(start + RN_ROTATION, &mut values),
        Ok(true)
    );
    assert_eq!((freshness.epoch(), freshness.current()), (1, [1; 16]));
    assert_eq!(
        freshness.refresh_with(start + RN_ROTATION * 2, &mut values),
        Ok(true)
    );
    assert_eq!(freshness.window(), vec![[0; 16], [1; 16], [2; 16]]);
    assert!(freshness.accepts(&[0; 16]));
    assert_eq!(
        freshness.refresh_with(start + RN_ROTATION * 3, &mut values),
        Ok(true)
    );
    assert_eq!(freshness.window(), vec![[1; 16], [2; 16], [3; 16]]);
    assert!(!freshness.accepts(&[0; 16]));
    assert_eq!(freshness.epoch_of(&[1; 16]), Some(1));
    assert_eq!(freshness.oldest_epoch(), 1);
    // After a long gap only values still in the window are made, and the
    // part of a period left over counts towards the next rotation.
    let gap = start + RN_ROTATION * 13 + Duration::from_secs(5);
    assert_eq!(freshness.refresh_with(gap, &mut values), Ok(true));
    assert_eq!(freshness.epoch(), 13);
    assert_eq!(freshness.window(), vec![[4; 16], [5; 16], [6; 16]]);
    let almost = start + RN_ROTATION * 14 - Duration::from_secs(1);
    assert_eq!(freshness.refresh_with(almost, &mut values), Ok(false));
    assert_eq!(
        freshness.refresh_with(start + RN_ROTATION * 14, &mut values),
        Ok(true)
    );
    assert_eq!(freshness.current(), [7; 16]);
}

/// An approved browser record for the key of `seed`.
fn approved(seed: u8) -> DeviceRecord {
    DeviceRecord {
        public: public(seed),
        device_id: wire::device_id(&public(seed)),
        kind: DeviceKind::Browser,
        role: Some(DeviceRole::Viewer),
        user_id: format!("user-{seed}"),
        label: "browser".into(),
        added_at: NOW,
        added_by: AddedBy {
            origin: LogOrigin::Local,
            approver: None,
            approver_user_id: None,
        },
        expires_at: None,
        first_added_at: NOW,
        policy: Value::Null,
    }
}

#[test]
fn the_replay_cache_admits_each_request_once() {
    let start = Instant::now();
    let mut freshness = Freshness::with_value(RN, start);
    let mut cache = ReplayCache::default();
    let request = verified(OWNER, REQUEST_ID, RN);
    assert_eq!(
        cache.admit(&request, &approved(OWNER), &mut freshness, start),
        Ok(())
    );
    assert_eq!(
        cache.admit(&request, &approved(OWNER), &mut freshness, start),
        Err(FreshnessError::Replayed)
    );
    // The same id from another device is another request.
    let other = verified(ADMIN, REQUEST_ID, RN);
    assert_eq!(
        cache.admit(&other, &approved(ADMIN), &mut freshness, start),
        Ok(())
    );
    assert_eq!(cache.len(), 2);
    // Made with a value this recorder never sent (or sent before it
    // restarted): stale, with the current value to retry with.
    let mut restarted = Freshness::with_value([9; 16], start);
    let stale = cache
        .admit(
            &verified(VIEWER, REQUEST_ID, RN),
            &approved(VIEWER),
            &mut restarted,
            start,
        )
        .unwrap_err();
    assert_eq!(stale, FreshnessError::Stale { current: [9; 16] });
    assert_eq!(stale.code(), "stale");
    assert_eq!(cache.len(), 2);
}

#[test]
fn the_replay_cache_only_takes_requests_of_the_approved_device_given() {
    let start = Instant::now();
    let mut freshness = Freshness::with_value(RN, start);
    let mut cache = ReplayCache::default();
    // A key that is not the approved record's never gets an entry, so
    // unknown keys cannot fill the cache.
    let refused = cache.admit(
        &verified(UNKNOWN, REQUEST_ID, RN),
        &approved(OWNER),
        &mut freshness,
        start,
    );
    assert_eq!(refused, Err(FreshnessError::NotApproved));
    assert_eq!(refused.unwrap_err().code(), "device_not_approved");
    assert!(cache.is_empty());
}

#[test]
fn the_replay_cache_brings_the_freshness_value_up_to_date_itself() {
    let start = Instant::now();
    let mut freshness = Freshness::with_value(RN, start);
    let mut cache = ReplayCache::default();
    // Nobody refreshed the value for ten minutes: admitting does, so the
    // old value is no longer accepted.
    let later = start + RN_ROTATION * 5;
    let refused = cache.admit(
        &verified(OWNER, REQUEST_ID, RN),
        &approved(OWNER),
        &mut freshness,
        later,
    );
    assert!(matches!(refused, Err(FreshnessError::Stale { .. })));
    assert_eq!(freshness.epoch(), 5);
    assert!(!freshness.accepts(&RN));
    assert!(cache.is_empty());
}

#[test]
fn the_replay_cache_limits_each_device() {
    let at = Instant::now();
    let mut freshness = Freshness::with_value(RN, at);
    let mut cache = ReplayCache::default();
    for n in 0..MAX_REPLAY_PER_DEVICE {
        let id = format!("{n:032x}");
        assert_eq!(
            cache.admit(
                &verified(OWNER, &id, RN),
                &approved(OWNER),
                &mut freshness,
                at
            ),
            Ok(())
        );
    }
    let next = format!("{MAX_REPLAY_PER_DEVICE:032x}");
    assert_eq!(
        cache.admit(
            &verified(OWNER, &next, RN),
            &approved(OWNER),
            &mut freshness,
            at
        ),
        Err(FreshnessError::DeviceBusy)
    );
    // Another device is not held up.
    assert_eq!(
        cache.admit(
            &verified(ADMIN, &next, RN),
            &approved(ADMIN),
            &mut freshness,
            at
        ),
        Ok(())
    );
    assert_eq!(cache.len_for(&public(OWNER)), MAX_REPLAY_PER_DEVICE);
}

#[test]
fn the_replay_cache_forgets_requests_once_their_value_is_gone() {
    let start = Instant::now();
    let mut values = counter();
    let mut freshness = Freshness::with_value(RN, start);
    let mut cache = ReplayCache::default();
    let owner = approved(OWNER);
    cache
        .admit(
            &verified(OWNER, REQUEST_ID, RN),
            &owner,
            &mut freshness,
            start,
        )
        .unwrap();
    let two = start + RN_ROTATION * 2;
    freshness.refresh_with(two, &mut values).unwrap();
    // Still accepted two rotations later, so still remembered.
    assert_eq!(
        cache.admit(
            &verified(OWNER, REQUEST_ID, RN),
            &owner,
            &mut freshness,
            two
        ),
        Err(FreshnessError::Replayed)
    );
    let three = start + RN_ROTATION * 3;
    freshness.refresh_with(three, &mut values).unwrap();
    assert!(matches!(
        cache.admit(
            &verified(OWNER, REQUEST_ID, RN),
            &owner,
            &mut freshness,
            three
        ),
        Err(FreshnessError::Stale { .. })
    ));
    let current = freshness.current();
    cache
        .admit(
            &verified(OWNER, OTHER_REQUEST_ID, current),
            &owner,
            &mut freshness,
            three,
        )
        .unwrap();
    assert_eq!(cache.len_for(&public(OWNER)), 1);
}

// ops

fn empty_state() -> DeviceState {
    DeviceState::new(NODE, &ik_pub(), TENANT, LIST)
}

fn local(state: &mut DeviceState, label: &str, target: Target) -> Result<OpOutcome, OpError> {
    state.apply_local_op(&op(label, OpSigner::Local, target).to_text(), NOW)
}

fn relay(state: &mut DeviceState, label: &str, target: Target) -> Result<OpOutcome, OpError> {
    state.apply_relay_op(&op(label, OpSigner::Relay, target).to_text(), NOW)
}

fn signed(
    state: &mut DeviceState,
    label: &str,
    seed: u8,
    target: Target,
) -> Result<OpOutcome, OpError> {
    let signed = op(label, device(seed), target).sign(&key(seed)).unwrap();
    state.apply_signed_op(&signed, NOW)
}

/// The change an accepted operation made (it must have made one).
fn changed(outcome: Result<OpOutcome, OpError>) -> Applied {
    match outcome {
        Ok(OpOutcome::Applied(applied)) => applied,
        other => panic!("expected a change, got {other:?}"),
    }
}

fn revoke(seed: u8) -> Target {
    Target::Revoke {
        public: public(seed),
    }
}

fn set_role(seed: u8, role: DeviceRole) -> Target {
    Target::SetRole {
        public: public(seed),
        role,
    }
}

/// An owner browser paired at the recorder, then an admin browser, a
/// viewer's browser and phone, and the recovery key, added by the owner.
fn base_state() -> DeviceState {
    use DeviceKind::{Browser, Phone, Recovery};
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = empty_state();
    let owner = add(OWNER, Browser, "user-owner", Some(Owner));
    local(&mut state, "base-owner", owner).unwrap();
    let devices = [
        ("base-admin", add(ADMIN, Browser, "user-admin", Some(Admin))),
        (
            "base-viewer",
            add(VIEWER, Browser, "user-viewer", Some(Viewer)),
        ),
        ("base-phone", add(PHONE, Phone, "user-viewer", Some(Viewer))),
        (
            "base-recovery",
            add(RECOVERY, Recovery, "org-recovery", None),
        ),
    ];
    for (label, target) in devices {
        signed(&mut state, label, OWNER, target).unwrap();
    }
    state
}

#[test]
fn operations_round_trip_and_parse_strictly() {
    let targets = [
        add(
            OWNER,
            DeviceKind::Browser,
            "user-owner",
            Some(DeviceRole::Owner),
        ),
        add(RECOVERY, DeviceKind::Recovery, "org-recovery", None),
        revoke(VIEWER),
        Target::RevokeUser {
            user_id: "user-viewer".into(),
        },
        set_role(VIEWER, DeviceRole::Admin),
        Target::SetPolicy {
            public: public(VIEWER),
            policy: json!({"cameras": ["cam-1"]}),
        },
        Target::Renew {
            public: public(VIEWER),
            expires_at: NOW + 60,
        },
        Target::SetBackupKey {
            x25519_pub: [8; 32],
            key_fp: "ABCDE-FGHJK-MNPQR-STVWX".into(),
        },
    ];
    for target in targets {
        for signer in [OpSigner::Local, OpSigner::Relay, device(OWNER)] {
            let operation = op("round-trip", signer, target.clone());
            assert_eq!(Operation::parse(&operation.to_text()), Ok(operation));
        }
    }

    let operation = op("strict", OpSigner::Local, revoke(VIEWER));
    let duplicate = format!("{{\"v\":1,{}", &operation.to_text()[1..]);
    assert_eq!(Operation::parse(&duplicate), Err(OpError::DuplicateKey));
    let mut extra = operation.to_json();
    extra["extra"] = json!(true);
    let mut version = operation.to_json();
    version["v"] = json!(2);
    let mut target_extra = operation.to_json();
    target_extra["target"]["role"] = json!("owner");
    let mut unknown_op = operation.to_json();
    unknown_op["op"] = json!("grow");
    for (value, error) in [
        (extra, OpError::Malformed),
        (version, OpError::Version),
        (target_extra, OpError::Malformed),
        (unknown_op, OpError::Malformed),
    ] {
        assert_eq!(Operation::parse(&value.to_string()), Err(error));
    }
    let mut long = add(
        VIEWER,
        DeviceKind::Browser,
        "user",
        Some(DeviceRole::Viewer),
    );
    if let Target::Add(target) = &mut long {
        target.label = "x".repeat(MAX_OP_BYTES);
    }
    let long = op("long", OpSigner::Local, long).to_text();
    assert_eq!(Operation::parse(&long), Err(OpError::Malformed));

    let signed = op("signed", device(OWNER), revoke(VIEWER))
        .sign(&key(OWNER))
        .unwrap();
    assert_eq!(
        SignedOp::parse_text(&signed.to_json().to_string()),
        Ok(signed.clone())
    );
    let bytes = SignedOp::signing_bytes(&signed.o);
    assert!(bytes.starts_with(wire::DEVICE_OP_LABEL));
    assert_eq!(bytes.len(), wire::DEVICE_OP_LABEL.len() + 32);
    assert_eq!(
        SignedOp::parse_text(r#"{"o":"x","o":"y","sig":""}"#),
        Err(OpError::DuplicateKey)
    );
    // Only the signer named in the operation can sign it.
    assert_eq!(
        op("not-mine", device(OWNER), revoke(VIEWER)).sign(&key(ADMIN)),
        Err(OpError::WrongOrigin)
    );
}

#[test]
fn operations_are_bound_to_this_recorder_and_their_origin() {
    let mut state = base_state();
    let mut other_node = op("other-node", OpSigner::Local, revoke(VIEWER));
    other_node.node = "other-node".into();
    let mut other_key = op("other-key", OpSigner::Local, revoke(VIEWER));
    other_key.node_key = ops::node_key(&public(OTHER_IK));
    let mut other_tenant = op("other-tenant", OpSigner::Local, revoke(VIEWER));
    other_tenant.tenant = "other-tenant".into();
    let mut other_list = op("other-list", OpSigner::Local, revoke(VIEWER));
    other_list.list = EARLIER_LIST;
    for (operation, error) in [
        (other_node, OpError::WrongNode),
        (other_key, OpError::WrongNodeKey),
        (other_tenant, OpError::WrongTenant),
        (other_list, OpError::WrongList),
    ] {
        assert_eq!(state.apply_local_op(&operation.to_text(), NOW), Err(error));
    }
    let as_relay = op("as-relay", OpSigner::Relay, revoke(VIEWER)).to_text();
    assert_eq!(
        state.apply_local_op(&as_relay, NOW),
        Err(OpError::WrongOrigin)
    );
    let as_local = op("as-local", OpSigner::Local, revoke(VIEWER)).to_text();
    assert_eq!(
        state.apply_relay_op(&as_local, NOW),
        Err(OpError::WrongOrigin)
    );
    let unsigned = SignedOp {
        o: as_local,
        sig: [0; 64],
    };
    assert_eq!(
        state.apply_signed_op(&unsigned, NOW),
        Err(OpError::WrongOrigin)
    );
    let mut forged = op("forged", device(OWNER), revoke(VIEWER))
        .sign(&key(OWNER))
        .unwrap();
    forged.sig[0] ^= 1;
    assert_eq!(
        state.apply_signed_op(&forged, NOW),
        Err(OpError::BadSignature)
    );
    assert_eq!(
        signed(&mut state, "unknown-signer", UNKNOWN, revoke(VIEWER)),
        Err(OpError::SignerNotApproved)
    );
    // Nothing was applied.
    assert_eq!(state.entries(), 5);
}

#[test]
fn operations_for_another_list_are_refused_from_every_origin() {
    let mut state = base_state();
    let for_list = |label: &str, signer: OpSigner, list| {
        let mut operation = op(label, signer, revoke(VIEWER));
        operation.list = list;
        operation
    };
    let signed_op = for_list("earlier-signed", device(OWNER), EARLIER_LIST)
        .sign(&key(OWNER))
        .unwrap();
    assert_eq!(
        state.apply_signed_op(&signed_op, NOW),
        Err(OpError::WrongList)
    );
    let recovery_op = for_list("earlier-recovery", device(RECOVERY), EARLIER_LIST)
        .sign(&key(RECOVERY))
        .unwrap();
    assert_eq!(
        state.apply_signed_op(&recovery_op, NOW),
        Err(OpError::WrongList)
    );
    let local_op = for_list("earlier-local", OpSigner::Local, EARLIER_LIST).to_text();
    assert_eq!(
        state.apply_local_op(&local_op, NOW),
        Err(OpError::WrongList)
    );
    let relay_op = for_list("earlier-relay", OpSigner::Relay, EARLIER_LIST).to_text();
    assert_eq!(
        state.apply_relay_op(&relay_op, NOW),
        Err(OpError::WrongList)
    );
    assert_eq!(state.entries(), 5);
    assert!(!state.knows_op_id(&op_id("earlier-signed")));
    // The same operations for the current list apply.
    let current = for_list("current-relay", OpSigner::Relay, LIST).to_text();
    assert!(changed(state.apply_relay_op(&current, NOW)).sig.is_empty());
    // `list` is required and is 16 bytes.
    let mut missing = for_list("no-list", OpSigner::Local, LIST).to_json();
    missing.as_object_mut().unwrap().remove("list");
    let mut short = for_list("short-list", OpSigner::Local, LIST).to_json();
    short["list"] = json!(wire::b64(&[0x1c; 15]));
    for value in [missing, short] {
        assert_eq!(
            Operation::parse(&wire::canonical_text(&value)),
            Err(OpError::Malformed)
        );
    }
}

#[test]
fn an_operation_signed_before_a_reset_never_applies_after_it() {
    use DeviceKind::Browser;
    use DeviceRole::{Owner, Viewer};
    // Before the reset: the owner signs the addition of a browser and
    // revokes it again; the cloud keeps the signed addition.
    let mut before = empty_state();
    local(
        &mut before,
        "before-owner",
        add(OWNER, Browser, "user-owner", Some(Owner)),
    )
    .unwrap();
    let held = op(
        "held-add",
        device(OWNER),
        add(50, Browser, "user-x", Some(Viewer)),
    )
    .sign(&key(OWNER))
    .unwrap();
    changed(before.apply_signed_op(&held, NOW));
    changed(signed(&mut before, "before-revoke", OWNER, revoke(50)));
    // A local reset makes a new list, and the same owner key is paired
    // again: the held addition is for the earlier list.
    let new_list = generate_list_id().unwrap();
    assert_ne!(new_list, LIST);
    let mut after = DeviceState::new(NODE, &ik_pub(), TENANT, new_list);
    let mut pairing = op(
        "after-owner",
        OpSigner::Local,
        add(OWNER, Browser, "user-owner", Some(Owner)),
    );
    pairing.list = new_list;
    changed(after.apply_local_op(&pairing.to_text(), NOW));
    assert_eq!(after.apply_signed_op(&held, NOW), Err(OpError::WrongList));
    assert!(after.lookup_active_device(&public(50), NOW).is_none());
    // A new list also has a new genesis.
    let created = DeviceLog::create(NODE, &ik_pub(), TENANT).unwrap();
    assert_ne!(created.list_id(), &LIST);
    assert_ne!(
        created.genesis(),
        genesis_hash(NODE, &ik_pub(), &LIST).unwrap()
    );
    assert_eq!(
        created.genesis(),
        genesis_hash(NODE, &ik_pub(), created.list_id()).unwrap()
    );
}

#[test]
fn reserved_operations_and_replayed_ids_are_refused() {
    let mut state = base_state();
    let backup = Target::SetBackupKey {
        x25519_pub: [8; 32],
        key_fp: "ABCDE-FGHJK-MNPQR-STVWX".into(),
    };
    assert_eq!(
        signed(&mut state, "backup", OWNER, backup.clone()),
        Err(OpError::Reserved)
    );
    assert_eq!(
        local(&mut state, "backup-local", backup),
        Err(OpError::Reserved)
    );
    // An assistant without a policy is refused for that, not reserved.
    let assistant = add(
        UNKNOWN,
        DeviceKind::Mcp,
        "user-owner",
        Some(DeviceRole::Viewer),
    );
    assert_eq!(
        signed(&mut state, "add-assistant", OWNER, assistant),
        Err(OpError::Policy)
    );
    changed(local(&mut state, "once", revoke(VIEWER)));
    assert!(state.knows_op_id(&op_id("once")));
    assert_eq!(
        local(&mut state, "once", revoke(PHONE)),
        Err(OpError::ReplayedOp)
    );
}

#[test]
fn applied_operations_report_their_change() {
    use DeviceKind::{Browser, Phone};
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = base_state();
    let viewer = public(VIEWER);
    let new_phone = add(UNKNOWN, Phone, "user-new", Some(Viewer));
    let added = changed(local(&mut state, "add-new", new_phone));
    assert_eq!(
        added.change,
        Change::Added {
            public: public(UNKNOWN)
        }
    );
    assert_eq!(added.origin, LogOrigin::Local);
    assert!(added.sig.is_empty());
    assert_eq!(added.applied_at, NOW);
    let raised = changed(signed(&mut state, "raise", OWNER, set_role(VIEWER, Admin)));
    assert_eq!(
        raised.change,
        Change::RoleChanged {
            public: viewer,
            from: Viewer,
            to: Admin
        }
    );
    assert_eq!(raised.origin, LogOrigin::Device);
    assert_eq!(raised.sig.len(), 64);
    // The role it already has: accepted, nothing logged.
    let entries = state.entries();
    assert_eq!(
        signed(&mut state, "same-role", OWNER, set_role(VIEWER, Admin)),
        Ok(OpOutcome::NoChange)
    );
    let revoked = changed(relay(&mut state, "revoke", revoke(VIEWER)));
    assert_eq!(
        revoked.change,
        Change::Revoked {
            publics: vec![viewer]
        }
    );
    assert_eq!(revoked.origin, LogOrigin::Relay);
    // Revoking twice is accepted, changes nothing and is not logged.
    let again = signed(&mut state, "revoke-again", OWNER, revoke(VIEWER)).unwrap();
    assert!(again.is_no_change());
    assert_eq!(again.code(), "no_change");
    assert_eq!(state.entries(), entries + 1);
    assert!(!state.knows_op_id(&op_id("same-role")));
    assert!(!state.knows_op_id(&op_id("revoke-again")));
    assert!(state.is_tombstoned(&viewer));
    assert!(state.lookup_active_device(&viewer, NOW).is_none());
    let back = add(VIEWER, Browser, "user-viewer", Some(Viewer));
    assert_eq!(local(&mut state, "re-add", back), Err(OpError::Tombstoned));
    assert_eq!(
        local(&mut state, "role-of-revoked", set_role(VIEWER, Owner)),
        Err(OpError::Tombstoned)
    );
    // A key never on the list: a local admin's revoke leaves a tombstone
    // (who else may is tested below).
    changed(local(&mut state, "revoke-unknown", revoke(OTHER_IK)));
    assert!(state.is_tombstoned(&public(OTHER_IK)));
    let twice = add(OWNER, Browser, "user-owner", Some(Owner));
    assert_eq!(
        local(&mut state, "add-twice", twice),
        Err(OpError::AlreadyActive)
    );
    let recovered = changed(signed(&mut state, "by-recovery", RECOVERY, revoke(PHONE)));
    assert_eq!(recovered.origin, LogOrigin::Recovery);
}

#[test]
fn operations_that_change_nothing_are_not_logged_counted_or_remembered() {
    use DeviceKind::Browser;
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = base_state();
    changed(local(&mut state, "revoked-first", revoke(PHONE)));
    let before = state.clone();
    let no_user = || Target::RevokeUser {
        user_id: "user-gone".into(),
    };
    let labels = ["n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8"];
    let outcomes = [
        signed(&mut state, "n1", OWNER, revoke(PHONE)),
        signed(&mut state, "n2", RECOVERY, revoke(PHONE)),
        local(&mut state, "n3", revoke(PHONE)),
        relay(&mut state, "n4", revoke(PHONE)),
        signed(&mut state, "n5", OWNER, no_user()),
        relay(&mut state, "n6", no_user()),
        local(&mut state, "n7", set_role(ADMIN, Admin)),
        signed(&mut state, "n8", OWNER, set_role(VIEWER, Viewer)),
    ];
    for (label, outcome) in labels.into_iter().zip(outcomes) {
        assert_eq!(outcome, Ok(OpOutcome::NoChange), "{label}");
        assert!(!state.knows_op_id(&op_id(label)), "{label}");
    }
    assert_eq!(state.entries(), before.entries());
    assert_eq!(state.active_count(), before.active_count());
    // The op_id was not used up: the same operation sent again gives the
    // same answer.
    assert_eq!(
        local(&mut state, "n3", revoke(PHONE)),
        Ok(OpOutcome::NoChange)
    );

    // In a log: no entry, the same head and seq, nothing counted.
    let mut log = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    let pairing = op(
        "log-owner",
        OpSigner::Local,
        add(OWNER, Browser, "user-owner", Some(Owner)),
    );
    appended(log.apply_local(&pairing.to_text(), NOW));
    let viewer = add(VIEWER, Browser, "user-viewer", Some(Viewer));
    let add_viewer = op("log-viewer", device(OWNER), viewer)
        .sign(&key(OWNER))
        .unwrap();
    appended(log.apply_signed(&add_viewer, NOW));
    let revoke_viewer = op("log-revoke", OpSigner::Relay, revoke(VIEWER));
    appended(log.apply_relay(&revoke_viewer.to_text(), NOW));
    let (seq, head) = (log.seq(), log.head());
    let again_signed = op("log-again-signed", device(OWNER), revoke(VIEWER))
        .sign(&key(OWNER))
        .unwrap();
    let again_local = op("log-again-local", OpSigner::Local, revoke(VIEWER));
    let again_relay = op("log-again-relay", OpSigner::Relay, revoke(VIEWER));
    let same_role = op("log-same", OpSigner::Local, set_role(OWNER, Owner));
    let outcomes = [
        log.apply_signed(&again_signed, NOW),
        log.apply_local(&again_local.to_text(), NOW),
        log.apply_relay(&again_relay.to_text(), NOW),
        log.apply_local(&same_role.to_text(), NOW),
    ];
    for outcome in outcomes {
        assert_eq!(outcome, Ok(LogOutcome::NoChange));
    }
    assert_eq!((log.seq(), log.head()), (seq, head));
    assert_eq!(log.state().entries(), 3);
    assert!(!log.state().knows_op_id(&op_id("log-again-signed")));
}

#[test]
fn who_may_add_devices() {
    use DeviceKind::{Browser, Phone, Recovery};
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = base_state();
    // An admin adds viewers for anyone, and its own user's devices up to
    // its own role.
    let cases = [
        (
            "admin-adds-viewer",
            ADMIN,
            add(40, Phone, "user-other", Some(Viewer)),
            None,
        ),
        (
            "admin-adds-own",
            ADMIN,
            add(41, Browser, "user-admin", Some(Admin)),
            None,
        ),
        (
            "admin-adds-admin",
            ADMIN,
            add(42, Browser, "user-other", Some(Admin)),
            Some(OpError::NotAllowed),
        ),
        (
            "admin-adds-own-owner",
            ADMIN,
            add(42, Browser, "user-admin", Some(Owner)),
            Some(OpError::NotAllowed),
        ),
        (
            "viewer-adds-own",
            VIEWER,
            add(43, Phone, "user-viewer", Some(Viewer)),
            None,
        ),
        (
            "viewer-adds-other",
            VIEWER,
            add(44, Phone, "user-other", Some(Viewer)),
            Some(OpError::NotAllowed),
        ),
        (
            "recovery-adds-owner",
            RECOVERY,
            add(45, Browser, "user-owner", Some(Owner)),
            None,
        ),
        (
            "recovery-with-role",
            OWNER,
            add(46, Recovery, "org-recovery", Some(Viewer)),
            Some(OpError::InvalidTarget),
        ),
    ];
    for (label, seed, target, error) in cases {
        let outcome = signed(&mut state, label, seed, target).map(|_| ()).err();
        assert_eq!(outcome, error, "{label}");
    }
    // Only browsers and phones are paired at the recorder; the relay adds
    // nothing.
    assert_eq!(
        local(&mut state, "local-recovery", add(46, Recovery, "org", None)),
        Err(OpError::NotAllowed)
    );
    assert_eq!(
        relay(
            &mut state,
            "relay-adds",
            add(46, Browser, "user-x", Some(Viewer))
        ),
        Err(OpError::NotAllowed)
    );
    // The target must be valid.
    let with = |change: &dyn Fn(&mut ops::AddTarget)| {
        let mut target = add(47, Browser, "user-x", Some(Viewer));
        if let Target::Add(added) = &mut target {
            change(added);
        }
        target
    };
    let refused: [(&str, Target, OpError); 9] = [
        ("no-role", with(&|t| t.role = None), OpError::InvalidTarget),
        (
            "empty-user",
            with(&|t| t.user_id.clear()),
            OpError::InvalidId,
        ),
        (
            "user-with-a-colon",
            with(&|t| t.user_id = "portal:user".into()),
            OpError::InvalidId,
        ),
        (
            "soft-hyphen-label",
            with(&|t| t.label = "Lap\u{ad}top".into()),
            OpError::Label,
        ),
        (
            "policy",
            with(&|t| t.policy = json!({"x": 1})),
            OpError::InvalidTarget,
        ),
        (
            "already-expired",
            with(&|t| t.expires_at = Some(NOW)),
            OpError::InvalidTarget,
        ),
        (
            "small-order-key",
            with(&|t| t.public = small_order_point()),
            OpError::BadKey,
        ),
        (
            "bidi-label",
            with(&|t| t.label = "photo\u{202e}gnp.exe".into()),
            OpError::Label,
        ),
        (
            "long-label",
            with(&|t| t.label = "x".repeat(65)),
            OpError::Label,
        ),
    ];
    for (label, target, error) in refused {
        assert_eq!(local(&mut state, label, target), Err(error), "{label}");
    }
    // A grant is valid for at most 30 days and not after it expires.
    let mut long = op("long-grant", OpSigner::Local, with(&|_| {}));
    long.exp = long.iat + MAX_GRANT_LIFETIME_SECS + 1;
    assert_eq!(
        state.apply_local_op(&long.to_text(), NOW),
        Err(OpError::Lifetime)
    );
    let old = op_at("old-grant", OpSigner::Local, with(&|_| {}), NOW - 3600);
    assert_eq!(
        state.apply_local_op(&old.to_text(), NOW),
        Err(OpError::Expired)
    );
    assert!(local(&mut state, "valid", with(&|_| {})).is_ok());
}

#[test]
fn who_may_revoke_devices() {
    let mut state = base_state();
    let cases = [
        (
            "admin-revokes-owner",
            ADMIN,
            OWNER,
            Some(OpError::NotAllowed),
        ),
        (
            "admin-revokes-recovery",
            ADMIN,
            RECOVERY,
            Some(OpError::NotAllowed),
        ),
        (
            "viewer-revokes-admin",
            VIEWER,
            ADMIN,
            Some(OpError::NotAllowed),
        ),
        ("viewer-revokes-own-phone", VIEWER, PHONE, None),
        ("admin-revokes-viewer", ADMIN, VIEWER, None),
    ];
    for (label, seed, target, error) in cases {
        let outcome = signed(&mut state, label, seed, revoke(target))
            .map(|_| ())
            .err();
        assert_eq!(outcome, error, "{label}");
    }
    // The cloud never removes the recovery key; a local admin may.
    assert_eq!(
        relay(&mut state, "relay-revokes-recovery", revoke(RECOVERY)),
        Err(OpError::NotAllowed)
    );
    assert!(local(&mut state, "local-revokes-recovery", revoke(RECOVERY)).is_ok());
}

#[test]
fn an_unknown_key_is_tombstoned_by_an_owner_the_recovery_key_or_a_local_admin() {
    use DeviceKind::Browser;
    use DeviceRole::Viewer;
    let mut state = base_state();
    let entries = state.entries();
    // Keys never on the list, one per revoker.
    let (by_owner, by_recovery, by_local) = (60u8, 61u8, 62u8);
    let outcomes = [
        (
            "owner-revokes-unknown",
            by_owner,
            signed(&mut state, "owner-revokes-unknown", OWNER, revoke(by_owner)),
        ),
        (
            "recovery-revokes-unknown",
            by_recovery,
            signed(
                &mut state,
                "recovery-revokes-unknown",
                RECOVERY,
                revoke(by_recovery),
            ),
        ),
        (
            "local-revokes-unknown",
            by_local,
            local(&mut state, "local-revokes-unknown", revoke(by_local)),
        ),
    ];
    for (label, seed, outcome) in outcomes {
        let applied = changed(outcome);
        assert_eq!(
            applied.change,
            Change::Revoked {
                publics: vec![public(seed)]
            },
            "{label}"
        );
        assert!(state.is_tombstoned(&public(seed)), "{label}");
        assert!(state.knows_op_id(&op_id(label)), "{label}");
    }
    assert_eq!(state.entries(), entries + 3);
    // A tombstoned key can never be added.
    assert_eq!(
        local(
            &mut state,
            "add-tombstoned",
            add(by_owner, Browser, "user-x", Some(Viewer))
        ),
        Err(OpError::Tombstoned)
    );
    assert_eq!(
        local(&mut state, "role-of-tombstoned", set_role(by_owner, Viewer)),
        Err(OpError::Tombstoned)
    );
    // Revoking it again changes nothing.
    assert_eq!(
        signed(&mut state, "owner-revokes-again", OWNER, revoke(by_owner)),
        Ok(OpOutcome::NoChange)
    );
    // The relay can only take away what is on the list; admins and viewers
    // may not make tombstones.
    let unknown = 63u8;
    assert_eq!(
        relay(&mut state, "relay-revokes-unknown", revoke(unknown)),
        Err(OpError::UnknownDevice)
    );
    assert_eq!(
        signed(&mut state, "admin-revokes-unknown", ADMIN, revoke(unknown)),
        Err(OpError::NotAllowed)
    );
    assert_eq!(
        signed(
            &mut state,
            "viewer-revokes-unknown",
            VIEWER,
            revoke(unknown)
        ),
        Err(OpError::NotAllowed)
    );
    assert!(!state.is_tombstoned(&public(unknown)));
    // A point that is not a usable key gets no tombstone.
    let small = Target::Revoke {
        public: small_order_point(),
    };
    assert_eq!(
        local(&mut state, "local-revokes-bad-key", small),
        Err(OpError::BadKey)
    );
    assert_eq!(state.entries(), entries + 3);
}

#[test]
fn a_grant_issued_more_than_a_day_ahead_is_refused() {
    use DeviceKind::Browser;
    use DeviceRole::{Admin, Viewer};
    let mut state = base_state();
    let target = || add(64, Browser, "user-x", Some(Viewer));
    let ahead = |label: &str, signer: OpSigner, target: Target, by: u64| {
        op_at(label, signer, target, NOW + by)
    };
    let too_far = ahead(
        "add-too-far",
        OpSigner::Local,
        target(),
        ops::MAX_FUTURE_IAT_SECS + 1,
    );
    let refused = state.apply_local_op(&too_far.to_text(), NOW);
    assert_eq!(refused, Err(OpError::FutureIat));
    assert_eq!(refused.unwrap_err().code(), "future_iat");
    let raise = ahead(
        "raise-too-far",
        device(OWNER),
        set_role(VIEWER, Admin),
        ops::MAX_FUTURE_IAT_SECS + 1,
    )
    .sign(&key(OWNER))
    .unwrap();
    assert_eq!(state.apply_signed_op(&raise, NOW), Err(OpError::FutureIat));
    // A day ahead is a clock that is off, and still accepted.
    let day = ahead(
        "add-a-day-ahead",
        OpSigner::Local,
        target(),
        ops::MAX_FUTURE_IAT_SECS,
    );
    changed(state.apply_local_op(&day.to_text(), NOW));
    // Taking rights away has no time limit.
    let lower = ahead(
        "lower-far-ahead",
        OpSigner::Relay,
        set_role(ADMIN, Viewer),
        10 * ops::MAX_FUTURE_IAT_SECS,
    );
    changed(state.apply_relay_op(&lower.to_text(), NOW));
}

#[test]
fn a_signed_raise_that_changed_nothing_is_checked_again_when_sent_later() {
    use DeviceRole::{Admin, Viewer};
    let mut state = base_state();
    // The owner raises the viewer to admin, which it already is: nothing
    // changes and the op_id is not used up.
    changed(local(&mut state, "raise-first", set_role(VIEWER, Admin)));
    let held = op("raise-held", device(OWNER), set_role(VIEWER, Admin))
        .sign(&key(OWNER))
        .unwrap();
    assert_eq!(state.apply_signed_op(&held, NOW), Ok(OpOutcome::NoChange));
    // The cloud lowers the viewer, then sends the held raise again. It is
    // checked as a new operation: the owner may raise, it is inside its
    // `exp`, so it applies (it can do no more than its signer could).
    changed(relay(&mut state, "relay-lowers", set_role(VIEWER, Viewer)));
    let mut later = state.clone();
    changed(later.apply_signed_op(&held, NOW + 60));
    assert_eq!(
        later
            .lookup_active_device(&public(VIEWER), NOW)
            .unwrap()
            .role,
        Some(Admin)
    );
    // Past its `exp` it is refused.
    let mut expired = state.clone();
    assert_eq!(
        expired.apply_signed_op(&held, NOW + 3600),
        Err(OpError::Expired)
    );
    // And once its signer is no longer an approved owner, too.
    let mut revoked = state.clone();
    changed(local(&mut revoked, "owner-gone", revoke(OWNER)));
    assert_eq!(
        revoked.apply_signed_op(&held, NOW + 60),
        Err(OpError::SignerNotApproved)
    );
    let mut lowered = state;
    changed(local(&mut lowered, "owner-lowered", set_role(OWNER, Admin)));
    assert_eq!(
        lowered.apply_signed_op(&held, NOW + 60),
        Err(OpError::NotAllowed)
    );
}

/// A stored local entry `o` after `prev` at `seq`, applied at `at`.
fn local_entry(prev: &[u8; 32], seq: u64, o: &str, at: u64) -> LogEntry {
    LogEntry {
        seq,
        origin: LogOrigin::Local,
        o: o.to_owned(),
        sig: Vec::new(),
        entry_hash: entry_hash(prev, seq, LogOrigin::Local, at, o.as_bytes(), &[]).unwrap(),
        applied_at: at,
    }
}

#[test]
fn a_stored_log_rebuilds_without_the_admission_policy() {
    use DeviceKind::Browser;
    use DeviceRole::{Owner, Viewer};
    // Entries the recorder stored under an earlier, looser policy: a long
    // label, a user id with a character no longer allowed, and a grant
    // whose `exp` has passed by the time of the rebuild.
    let mut long_label = add(OWNER, Browser, "user-owner", Some(Owner));
    if let Target::Add(added) = &mut long_label {
        added.label = "x".repeat(ops::MAX_LABEL_CHARS + 1);
    }
    let first = op("old-policy-label", OpSigner::Local, long_label).to_text();
    let mut odd_user = op(
        "old-policy-user",
        OpSigner::Local,
        add(VIEWER, Browser, "user.viewer", Some(Viewer)),
    );
    odd_user.iat = NOW - 40 * 86_400;
    odd_user.exp = odd_user.iat + 60;
    let second = odd_user.to_text();
    // Neither would be admitted now.
    let empty = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    assert_eq!(empty.prepare_local(&first, NOW).unwrap_err().code(), "op");
    assert!(matches!(
        empty.prepare_local(&first, NOW),
        Err(LogError::Op {
            error: OpError::Label,
            ..
        })
    ));
    assert!(matches!(
        empty.prepare_local(&second, NOW),
        Err(LogError::Op {
            error: OpError::InvalidId,
            ..
        })
    ));
    // But stored, they rebuild, at the time each was applied.
    let genesis = genesis_hash(NODE, &ik_pub(), &LIST).unwrap();
    let one = local_entry(&genesis, 1, &first, NOW - 30 * 86_400);
    let two = local_entry(&one.entry_hash, 2, &second, NOW - 30 * 86_400);
    let log =
        DeviceLog::rebuild(NODE, &ik_pub(), TENANT, LIST, &[one.clone(), two.clone()]).unwrap();
    assert_eq!(log.seq(), 2);
    assert_eq!(log.head(), two.entry_hash);
    assert!(log
        .state()
        .lookup_active_device(&public(VIEWER), NOW)
        .is_some());
    // The replay rules still hold: the signer table, transitions, the
    // binding, and the time never going back.
    let again = local_entry(&two.entry_hash, 3, &first, NOW);
    assert!(matches!(
        DeviceLog::rebuild(
            NODE,
            &ik_pub(),
            TENANT,
            LIST,
            &[one.clone(), two.clone(), again]
        ),
        Err(LogError::Op {
            seq: 3,
            error: OpError::ReplayedOp
        })
    ));
    let relay_add = op(
        "relay-adds-stored",
        OpSigner::Relay,
        add(PHONE, Browser, "user-x", Some(Viewer)),
    )
    .to_text();
    let relay_entry = LogEntry {
        seq: 3,
        origin: LogOrigin::Relay,
        o: relay_add.clone(),
        sig: Vec::new(),
        entry_hash: entry_hash(
            &two.entry_hash,
            3,
            LogOrigin::Relay,
            NOW,
            relay_add.as_bytes(),
            &[],
        )
        .unwrap(),
        applied_at: NOW,
    };
    assert!(matches!(
        DeviceLog::rebuild(
            NODE,
            &ik_pub(),
            TENANT,
            LIST,
            &[one.clone(), two.clone(), relay_entry]
        ),
        Err(LogError::Op {
            seq: 3,
            error: OpError::NotAllowed
        })
    ));
    let revoke_viewer = op("revoke-earlier", OpSigner::Local, revoke(VIEWER)).to_text();
    let back_in_time = local_entry(&two.entry_hash, 3, &revoke_viewer, NOW - 31 * 86_400);
    let refused = DeviceLog::rebuild(NODE, &ik_pub(), TENANT, LIST, &[one, two, back_in_time]);
    assert_eq!(refused.unwrap_err(), LogError::AppliedAt { seq: 3 });
}

#[test]
fn a_change_is_prepared_then_committed_once_stored() {
    use DeviceKind::Browser;
    use DeviceRole::{Owner, Viewer};
    let mut log = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    let (seq, head) = (log.seq(), log.head());
    let pairing = op(
        "prepared-owner",
        OpSigner::Local,
        add(OWNER, Browser, "user-owner", Some(Owner)),
    );
    let Prepared::Append(pending) = log.prepare_local(&pairing.to_text(), NOW).unwrap() else {
        panic!("a pairing changes the list");
    };
    // Preparing changes nothing: a crash before the database commit loses
    // nothing that was promised.
    assert_eq!((log.seq(), log.head()), (seq, head));
    assert!(log
        .state()
        .lookup_active_device(&public(OWNER), NOW)
        .is_none());
    assert_eq!(pending.entry().seq, 1);
    assert_eq!(pending.log().head(), pending.entry().entry_hash);
    assert_eq!(
        pending.change(),
        &Change::Added {
            public: public(OWNER)
        }
    );
    let stale = pending.clone();
    let entry = log.commit(*pending).unwrap();
    assert_eq!(entry.seq, 1);
    assert_eq!(log.head(), entry.entry_hash);
    assert!(log
        .state()
        .lookup_active_device(&public(OWNER), NOW)
        .is_some());
    // A change prepared against an earlier head is never committed.
    assert_eq!(log.commit(*stale), Err(LogError::Stale));
    assert_eq!(log.seq(), 1);
    // An operation that changes nothing prepares nothing.
    let same = op("prepared-same", OpSigner::Local, set_role(OWNER, Owner));
    assert!(matches!(
        log.prepare_local(&same.to_text(), NOW),
        Ok(Prepared::NoChange)
    ));
    // The committed log is the one a rebuild gives.
    let viewer = op(
        "prepared-viewer",
        device(OWNER),
        add(VIEWER, Browser, "u", Some(Viewer)),
    )
    .sign(&key(OWNER))
    .unwrap();
    let Prepared::Append(pending) = log.prepare_signed(&viewer, NOW).unwrap() else {
        panic!("an addition changes the list");
    };
    let second = log.commit(*pending).unwrap();
    let rebuilt = DeviceLog::rebuild(NODE, &ik_pub(), TENANT, LIST, &[entry, second]).unwrap();
    assert_eq!((rebuilt.seq(), rebuilt.head()), (log.seq(), log.head()));
}

#[test]
fn role_changes_follow_the_signer_rules() {
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = base_state();
    assert_eq!(
        signed(&mut state, "self-raise", ADMIN, set_role(ADMIN, Owner)),
        Err(OpError::RaisesOwnRole)
    );
    assert_eq!(
        signed(&mut state, "admin-sets", ADMIN, set_role(VIEWER, Viewer)),
        Err(OpError::NotAllowed)
    );
    assert_eq!(
        relay(&mut state, "relay-raises", set_role(VIEWER, Admin)),
        Err(OpError::NotAllowed)
    );
    assert!(relay(&mut state, "relay-lowers", set_role(ADMIN, Viewer)).is_ok());
    assert_eq!(
        local(&mut state, "recovery-role", set_role(RECOVERY, Owner)),
        Err(OpError::InvalidTarget)
    );
    assert!(local(&mut state, "local-raises", set_role(VIEWER, Admin)).is_ok());
    // An owner may lower itself, leaving no owner.
    assert!(signed(
        &mut state,
        "owner-lowers-self",
        OWNER,
        set_role(OWNER, Admin)
    )
    .is_ok());
    assert!(!state.has_active_owner(NOW));
}

#[test]
fn revoking_a_user_keeps_the_recovery_key() {
    let mut state = base_state();
    let recovery_of_user = add(49, DeviceKind::Recovery, "user-viewer", None);
    signed(&mut state, "user-recovery", OWNER, recovery_of_user).unwrap();
    let target = || Target::RevokeUser {
        user_id: "user-viewer".into(),
    };
    assert_eq!(
        signed(&mut state, "admin-revokes-user", ADMIN, target()),
        Err(OpError::NotAllowed)
    );
    assert_eq!(
        local(&mut state, "local-revokes-user", target()),
        Err(OpError::NotAllowed)
    );
    let applied = changed(signed(&mut state, "owner-revokes-user", OWNER, target()));
    let mut publics = vec![public(VIEWER), public(PHONE)];
    publics.sort();
    assert_eq!(applied.change, Change::Revoked { publics });
    assert!(state.lookup_active_device(&public(49), NOW).is_some());
    // Only the recovery key is left for the user: nothing to log.
    assert_eq!(
        relay(&mut state, "relay-revokes-user", target()),
        Ok(OpOutcome::NoChange)
    );
}

#[test]
fn device_caps_per_user_and_per_recorder() {
    let mut state = empty_state();
    let viewer = |n: u32, user: &str| {
        add_key(
            numbered_public(n),
            DeviceKind::Browser,
            user,
            Some(DeviceRole::Viewer),
        )
    };
    let per_user = u32::try_from(MAX_ACTIVE_PER_USER).unwrap();
    for n in 0..per_user {
        local(&mut state, &format!("user-cap-{n}"), viewer(n, "user-0")).unwrap();
    }
    assert_eq!(
        local(&mut state, "user-cap-over", viewer(10_000, "user-0")),
        Err(OpError::UserCap)
    );
    let mut n = per_user;
    while state.active_count() < MAX_ACTIVE_PER_RECORDER {
        let user = format!("user-{}", n / per_user);
        local(&mut state, &format!("recorder-cap-{n}"), viewer(n, &user)).unwrap();
        n += 1;
    }
    assert_eq!(
        local(&mut state, "recorder-cap-over", viewer(n, "user-new")),
        Err(OpError::RecorderCap)
    );
    let first = Target::Revoke {
        public: numbered_public(0),
    };
    assert!(local(&mut state, "cap-revoke", first).is_ok());
    assert!(local(&mut state, "cap-add", viewer(n, "user-new")).is_ok());
}

#[test]
fn a_full_list_still_accepts_removals_and_lower_roles() {
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = empty_state();
    let first = add(VIEWER, DeviceKind::Browser, "user-viewer", Some(Viewer));
    local(&mut state, "full-add", first).unwrap();
    let mut role = Viewer;
    while state.entries() < MAX_LOG_ENTRIES {
        role = if role == Viewer { Admin } else { Viewer };
        let label = format!("toggle-{}", state.entries());
        local(&mut state, &label, set_role(VIEWER, role)).unwrap();
    }
    assert_eq!(role, Admin);
    let more = add(UNKNOWN, DeviceKind::Browser, "user-x", Some(Viewer));
    assert_eq!(
        local(&mut state, "full-add-more", more),
        Err(OpError::LogFull)
    );
    assert_eq!(
        local(&mut state, "full-raise", set_role(VIEWER, Owner)),
        Err(OpError::LogFull)
    );
    // At the cap, operations that change nothing are still answered and
    // still add nothing.
    let gone = || Target::RevokeUser {
        user_id: "user-gone".into(),
    };
    for n in 0..3 {
        let label = format!("full-same-{n}");
        assert_eq!(
            local(&mut state, &label, set_role(VIEWER, Admin)),
            Ok(OpOutcome::NoChange)
        );
        let label = format!("full-nobody-{n}");
        assert_eq!(relay(&mut state, &label, gone()), Ok(OpOutcome::NoChange));
        assert!(!state.knows_op_id(&op_id(&label)));
    }
    assert_eq!(state.entries(), MAX_LOG_ENTRIES);
    changed(local(&mut state, "full-lower", set_role(VIEWER, Viewer)));
    changed(local(&mut state, "full-revoke", revoke(VIEWER)));
    assert_eq!(state.entries(), MAX_LOG_ENTRIES + 2);
    // Revoked again: no entry.
    assert_eq!(
        relay(&mut state, "full-revoke-again", revoke(VIEWER)),
        Ok(OpOutcome::NoChange)
    );
    assert_eq!(state.entries(), MAX_LOG_ENTRIES + 2);
}

#[test]
fn the_clock_never_goes_back_for_grants() {
    use DeviceKind::Browser;
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = empty_state();
    let mut expiring = add(VIEWER, Browser, "user-viewer", Some(Viewer));
    if let Target::Add(added) = &mut expiring {
        added.expires_at = Some(NOW + 100);
    }
    local(&mut state, "expiring", expiring).unwrap();
    assert!(state
        .lookup_active_device(&public(VIEWER), NOW + 99)
        .is_some());
    assert!(state
        .lookup_active_device(&public(VIEWER), NOW + 100)
        .is_none());
    state.observe_time(NOW + 200);
    assert_eq!(state.clock(NOW), NOW + 200);
    // A clock set back revives neither the grant nor an expired operation.
    assert!(state.lookup_active_device(&public(VIEWER), NOW).is_none());
    let owner = add(OWNER, Browser, "user-owner", Some(Owner));
    let late = changed(local(&mut state, "late", owner));
    assert_eq!(late.applied_at, NOW + 200);
    state.observe_time(NOW + 3600);
    let admin = add(ADMIN, Browser, "user-admin", Some(Admin));
    assert_eq!(local(&mut state, "too-late", admin), Err(OpError::Expired));
    // An expired device is still listed so it can be revoked, but it
    // cannot sign.
    assert_eq!(state.devices().count(), 2);
    assert_eq!(
        signed(&mut state, "by-expired", VIEWER, revoke(OWNER)),
        Err(OpError::SignerNotApproved)
    );
    assert!(local(&mut state, "revoke-expired", revoke(VIEWER)).is_ok());
}

#[test]
fn a_signer_revoked_before_its_operation_arrives_is_refused() {
    let mut state = base_state();
    let new_viewer = add(50, DeviceKind::Browser, "user-x", Some(DeviceRole::Viewer));
    let pending = op("pending", device(ADMIN), new_viewer)
        .sign(&key(ADMIN))
        .unwrap();
    signed(&mut state, "revoke-admin", OWNER, revoke(ADMIN)).unwrap();
    assert_eq!(
        state.apply_signed_op(&pending, NOW),
        Err(OpError::SignerNotApproved)
    );
}

#[test]
fn an_assistant_device_may_not_change_the_list() {
    use DeviceKind::Browser;
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = base_state();
    state.insert_for_test(DeviceRecord {
        public: public(UNKNOWN),
        device_id: wire::device_id(&public(UNKNOWN)),
        kind: DeviceKind::Mcp,
        role: Some(Owner),
        user_id: "user-owner".into(),
        label: "assistant".into(),
        added_at: NOW,
        added_by: AddedBy {
            origin: LogOrigin::Local,
            approver: None,
            approver_user_id: None,
        },
        expires_at: None,
        first_added_at: NOW,
        policy: Value::Null,
    });
    let refused = [
        (
            "assistant-adds",
            add(51, Browser, "user-owner", Some(Viewer)),
        ),
        ("assistant-revokes", revoke(VIEWER)),
        (
            "assistant-revokes-user",
            Target::RevokeUser {
                user_id: "user-viewer".into(),
            },
        ),
        ("assistant-sets-role", set_role(VIEWER, Admin)),
    ];
    for (label, target) in refused {
        assert_eq!(
            signed(&mut state, label, UNKNOWN, target),
            Err(OpError::NotAllowed),
            "{label}"
        );
    }
    let record = state.lookup_active_device(&public(UNKNOWN), NOW).unwrap();
    let actor = PortalActor::from_record(record, TENANT);
    assert!(state.list_for_actor(&actor).is_empty());
    // It can be removed, by the relay too.
    assert!(relay(&mut state, "relay-revokes-assistant", revoke(UNKNOWN)).is_ok());
}

#[test]
fn what_each_actor_sees_in_the_list() {
    let state = base_state();
    let actor = |seed| {
        let record = state.lookup_active_device(&public(seed), NOW).unwrap();
        PortalActor::from_record(record, TENANT)
    };
    for (seed, seen) in [
        (OWNER, 5),
        (ADMIN, 5),
        (RECOVERY, 5),
        (VIEWER, 2),
        (PHONE, 2),
    ] {
        assert_eq!(state.list_for_actor(&actor(seed)).len(), seen);
    }
    let viewer = actor(VIEWER);
    assert_eq!(viewer.device_id, wire::device_id(&public(VIEWER)));
    assert_eq!(viewer.user_id, "user-viewer");
    assert_eq!(viewer.tenant, TENANT);
    assert_eq!(
        (viewer.role, viewer.kind),
        (Some(DeviceRole::Viewer), DeviceKind::Browser)
    );
    let owner = state.lookup_active_device(&public(OWNER), NOW).unwrap();
    let owner = owner.to_json();
    assert_eq!(owner["added_by"]["origin"], json!("local"));
    assert_eq!(owner["added_by"]["device_id"], Value::Null);
    let admin = state.lookup_active_device(&public(ADMIN), NOW).unwrap();
    let admin = admin.to_json();
    assert_eq!(admin["added_by"]["origin"], json!("device"));
    assert_eq!(
        admin["added_by"]["device_id"],
        json!(wire::device_id(&public(OWNER)))
    );
    assert_eq!(admin["added_by"]["user_id"], json!("user-owner"));
    assert!(state.has_active_owner(NOW));
}

// log

/// The entry an operation that changed the list appended.
fn appended(outcome: Result<LogOutcome, LogError>) -> LogEntry {
    match outcome {
        Ok(LogOutcome::Appended(entry)) => entry,
        other => panic!("expected an entry, got {other:?}"),
    }
}

/// A log of five entries, one of each origin.
fn log_with_entries() -> (DeviceLog, Vec<LogEntry>) {
    use DeviceKind::{Browser, Recovery};
    use DeviceRole::{Admin, Owner, Viewer};
    let mut log = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    let mut entries = Vec::new();
    let owner = add(OWNER, Browser, "user-owner", Some(Owner));
    let pairing = op("log-owner", OpSigner::Local, owner);
    entries.push(appended(log.apply_local(&pairing.to_text(), NOW)));
    let signed_by = |seed: u8, label: &str, target: Target| {
        op(label, device(seed), target).sign(&key(seed)).unwrap()
    };
    let admin = add(ADMIN, Browser, "user-admin", Some(Admin));
    let recovery = add(RECOVERY, Recovery, "org-recovery", None);
    let viewer = add(VIEWER, Browser, "user-viewer", Some(Viewer));
    for (seed, label, target) in [
        (OWNER, "log-admin", admin),
        (OWNER, "log-recovery", recovery),
        (RECOVERY, "log-by-recovery", viewer),
    ] {
        let signed = signed_by(seed, label, target);
        entries.push(appended(log.apply_signed(&signed, NOW)));
    }
    let lower = op("log-lower", OpSigner::Relay, set_role(ADMIN, Viewer));
    entries.push(appended(log.apply_relay(&lower.to_text(), NOW)));
    (log, entries)
}

/// Recompute every hash, as someone rewriting the database could.
fn rehash(entries: &mut [LogEntry]) {
    let mut prev = genesis_hash(NODE, &ik_pub(), &LIST).unwrap();
    for entry in entries.iter_mut() {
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
}

fn rebuild(entries: &[LogEntry]) -> Result<DeviceLog, LogError> {
    DeviceLog::rebuild(NODE, &ik_pub(), TENANT, LIST, entries)
}

#[test]
fn the_log_rebuilds_from_its_entries() {
    let (log, entries) = log_with_entries();
    assert_eq!(log.seq(), 5);
    let origins: Vec<LogOrigin> = entries.iter().map(|entry| entry.origin).collect();
    assert_eq!(
        origins,
        [
            LogOrigin::Local,
            LogOrigin::Device,
            LogOrigin::Device,
            LogOrigin::Recovery,
            LogOrigin::Relay
        ]
    );
    let rebuilt = rebuild(&entries).unwrap();
    assert_eq!((rebuilt.seq(), rebuilt.head()), (log.seq(), log.head()));
    assert_eq!(rebuilt.state().active_count(), 4);
    assert_eq!(rebuilt.state().entries(), 5);
    assert_eq!(rebuilt.hash_at(0), Some(log.genesis()));
    assert_eq!(rebuilt.hash_at(3), Some(entries[2].entry_hash));
    assert_eq!(rebuilt.hash_at(6), None);
    for entry in &entries {
        assert_eq!(LogEntry::from_json(&entry.to_json()).as_ref(), Ok(entry));
    }
    // Another identity key means another genesis.
    assert_eq!(
        DeviceLog::rebuild(NODE, &public(OTHER_IK), TENANT, LIST, &entries).unwrap_err(),
        LogError::HashMismatch { seq: 1 }
    );
    // So does another list.
    assert_eq!(
        DeviceLog::rebuild(NODE, &ik_pub(), TENANT, EARLIER_LIST, &entries).unwrap_err(),
        LogError::HashMismatch { seq: 1 }
    );
    assert_eq!(rebuilt.list_id(), &LIST);
}

#[test]
fn a_changed_log_is_refused() {
    let (_, entries) = log_with_entries();
    let mut changed = entries.clone();
    changed[1].o = changed[1].o.replace("user-admin", "user-other");
    assert_eq!(
        rebuild(&changed).unwrap_err(),
        LogError::HashMismatch { seq: 2 }
    );
    // Rehashed, the change breaks the device's signature instead.
    rehash(&mut changed);
    assert_eq!(
        rebuild(&changed).unwrap_err(),
        LogError::Op {
            seq: 2,
            error: OpError::BadSignature
        }
    );
    let mut skipped = entries.clone();
    skipped.remove(1);
    assert_eq!(
        rebuild(&skipped).unwrap_err(),
        LogError::Sequence {
            expected: 2,
            found: 3
        }
    );
    let mut signed_local = entries.clone();
    signed_local[0].sig = vec![0; 64];
    rehash(&mut signed_local);
    assert_eq!(
        rebuild(&signed_local).unwrap_err(),
        LogError::Signature { seq: 1 }
    );
    let mut short_sig = entries.clone();
    short_sig[1].sig.pop();
    rehash(&mut short_sig);
    assert_eq!(
        rebuild(&short_sig).unwrap_err(),
        LogError::Signature { seq: 2 }
    );
    let mut relabelled = entries.clone();
    relabelled[3].origin = LogOrigin::Device;
    rehash(&mut relabelled);
    assert_eq!(
        rebuild(&relabelled).unwrap_err(),
        LogError::OriginMismatch { seq: 4 }
    );
    let mut as_local = entries.clone();
    as_local[4].origin = LogOrigin::Local;
    rehash(&mut as_local);
    assert_eq!(
        rebuild(&as_local).unwrap_err(),
        LogError::Op {
            seq: 5,
            error: OpError::WrongOrigin
        }
    );
}

#[test]
fn the_entry_hash_covers_when_an_entry_was_applied() {
    let (_, entries) = log_with_entries();
    let first = &entries[0];
    let genesis = genesis_hash(NODE, &ik_pub(), &LIST).unwrap();
    let hash = |applied_at| {
        entry_hash(
            &genesis,
            1,
            first.origin,
            applied_at,
            first.o.as_bytes(),
            &first.sig,
        )
        .unwrap()
    };
    assert_eq!(hash(first.applied_at), first.entry_hash);
    assert_ne!(hash(first.applied_at + 1), first.entry_hash);
    // A changed time alone breaks the chain.
    let mut moved = entries.clone();
    moved[2].applied_at += 1;
    assert_eq!(
        rebuild(&moved).unwrap_err(),
        LogError::HashMismatch { seq: 3 }
    );
    // The genesis covers the list id.
    assert_ne!(
        genesis_hash(NODE, &ik_pub(), &EARLIER_LIST).unwrap(),
        genesis
    );
}

#[test]
fn a_stored_entry_that_changes_nothing_is_refused() {
    let (mut log, mut entries) = log_with_entries();
    // The relay lowered the admin to a viewer; a local admin doing the
    // same again changes nothing.
    let again = op(
        "log-lower-again",
        OpSigner::Local,
        set_role(ADMIN, DeviceRole::Viewer),
    );
    let before = (log.seq(), log.head());
    assert!(log
        .apply_local(&again.to_text(), NOW)
        .unwrap()
        .is_no_change());
    assert_eq!((log.seq(), log.head()), before);
    assert!(!log.state().knows_op_id(&op_id("log-lower-again")));
    // Written into the database by hand, it does not rebuild.
    entries.push(LogEntry {
        seq: 6,
        origin: LogOrigin::Local,
        o: again.to_text(),
        sig: Vec::new(),
        entry_hash: [0; 32],
        applied_at: NOW,
    });
    rehash(&mut entries);
    assert_eq!(
        rebuild(&entries).unwrap_err(),
        LogError::NoChange { seq: 6 }
    );
}

#[test]
fn a_refused_operation_leaves_the_log_unchanged() {
    let (mut log, _) = log_with_entries();
    let before = (log.seq(), log.head(), log.state().active_count());
    let new_viewer = add(
        UNKNOWN,
        DeviceKind::Browser,
        "user-x",
        Some(DeviceRole::Viewer),
    );
    let by_relay = op("relay-add", OpSigner::Relay, new_viewer);
    assert_eq!(
        log.apply_relay(&by_relay.to_text(), NOW).unwrap_err(),
        LogError::Op {
            seq: 6,
            error: OpError::NotAllowed
        }
    );
    assert_eq!((log.seq(), log.head(), log.state().active_count()), before);
    assert!(!log.state().knows_op_id(&op_id("relay-add")));
}

#[test]
fn the_anchor_detects_a_rolled_back_list() {
    use AnchorComparison::{DbAhead, Match, RolledBack};
    let empty = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    assert_eq!(empty.compare_anchor(None), DbAhead);
    assert_eq!(empty.compare_anchor(Some(&empty.anchor())), Match);
    let (log, entries) = log_with_entries();
    // Entries without any anchor: the anchor file was lost or removed.
    assert_eq!(log.compare_anchor(None), RolledBack);
    let anchor = log.anchor();
    assert_eq!(log.compare_anchor(Some(&anchor)), Match);
    assert_eq!(
        Anchor::parse_text(&anchor.to_json().to_string()),
        Ok(anchor.clone())
    );
    assert!(Anchor::parse_text(r#"{"node_id":"a","node_id":"b","seq":0,"head":""}"#).is_err());
    let mut without_list = anchor.to_json();
    without_list.as_object_mut().unwrap().remove("list");
    assert!(Anchor::from_json(&without_list).is_err());
    // An older copy of the database is behind its anchor.
    let older = rebuild(&entries[..3]).unwrap();
    assert_eq!(older.compare_anchor(Some(&anchor)), RolledBack);
    // A crash after the commit, before the anchor was written.
    assert_eq!(log.compare_anchor(Some(&older.anchor())), DbAhead);
    let forked = Anchor {
        head: [1; 32],
        ..anchor.clone()
    };
    assert_eq!(log.compare_anchor(Some(&forked)), RolledBack);
    let other_link = Anchor {
        node_id: "other-node".into(),
        ..anchor.clone()
    };
    assert_eq!(log.compare_anchor(Some(&other_link)), RolledBack);
    // A list from before a reset, even at the same seq and head.
    let earlier_list = Anchor {
        list: EARLIER_LIST,
        ..anchor
    };
    assert_eq!(log.compare_anchor(Some(&earlier_list)), RolledBack);
    let reset = DeviceLog::new(NODE, &ik_pub(), TENANT, EARLIER_LIST).unwrap();
    assert_eq!(reset.compare_anchor(Some(&empty.anchor())), RolledBack);
    assert_eq!(DbAhead.as_str(), "db_ahead");
}

#[test]
fn head_statements_and_proofs_verify() {
    let (log, _) = log_with_entries();
    let head = log.head_statement(&ik(), NOW).unwrap();
    assert_eq!((head.seq, head.head, head.signed_at), (5, log.head(), NOW));
    assert_eq!(head.list, LIST);
    assert_eq!(head.verify(&ik_pub(), NODE), Ok(()));
    let bytes = head_signing_bytes(NODE, &LIST, 5, &log.head(), NOW).unwrap();
    let mut expected = b"nw-device-head-v1\0".to_vec();
    expected.extend_from_slice(&u16::try_from(NODE.len()).unwrap().to_be_bytes());
    expected.extend_from_slice(NODE.as_bytes());
    expected.extend_from_slice(&LIST);
    expected.extend_from_slice(&5u64.to_be_bytes());
    expected.extend_from_slice(&log.head());
    expected.extend_from_slice(&NOW.to_be_bytes());
    assert_eq!(bytes, expected);
    assert!(wire::verify_ed25519(&ik_pub(), &bytes, &head.sig).is_ok());
    let other_list = HeadStatement {
        list: EARLIER_LIST,
        ..head.clone()
    };
    assert_eq!(
        other_list.verify(&ik_pub(), NODE),
        Err(LogError::BadSignature)
    );
    let mut without_list = head.to_json();
    without_list.as_object_mut().unwrap().remove("list");
    assert!(HeadStatement::from_json(&without_list).is_err());
    assert_eq!(
        head.verify(&ik_pub(), "other-node"),
        Err(LogError::BadSignature)
    );
    assert_eq!(
        head.verify(&public(OTHER_IK), NODE),
        Err(LogError::BadSignature)
    );
    let older = HeadStatement {
        seq: 4,
        ..head.clone()
    };
    assert_eq!(older.verify(&ik_pub(), NODE), Err(LogError::BadSignature));
    assert_eq!(HeadStatement::from_json(&head.to_json()), Ok(head.clone()));
    let proof = DeviceTrustProof {
        rn: RN,
        sealing: sealing_key().statement(&ik(), NODE).unwrap(),
        head,
    };
    let parsed = DeviceTrustProof::from_json(&proof.to_json()).unwrap();
    assert_eq!(parsed, proof);
    assert_eq!(parsed.list_id(), &LIST);
    assert_eq!(parsed.verify(&ik_pub(), NODE, NOW, SEAL_GEN), Ok(()));
    assert_eq!(
        parsed.verify(&ik_pub(), NODE, NOW, SEAL_GEN + 1),
        Err(LogError::Sealing(SealingKeyError::GenTooLow))
    );
    let mut extra = proof.to_json();
    extra["requester"] = json!(1);
    assert_eq!(
        DeviceTrustProof::from_json(&extra),
        Err(LogError::Malformed)
    );
}

#[test]
fn log_origins() {
    for origin in [
        LogOrigin::Device,
        LogOrigin::Recovery,
        LogOrigin::Local,
        LogOrigin::Relay,
    ] {
        assert_eq!(LogOrigin::from_u8(origin.as_u8()), Some(origin));
    }
    assert_eq!(LogOrigin::from_u8(0), None);
    assert_eq!(LogOrigin::from_u8(5), None);
    assert!(LogOrigin::Device.is_signed() && LogOrigin::Recovery.is_signed());
    assert!(!LogOrigin::Local.is_signed() && !LogOrigin::Relay.is_signed());
}

// pairing

fn pairing_request(secret: &PairingSecret, seed: u8, label: &str, tenant: &str) -> PairingRequest {
    let device = PairingDevice {
        public: public(seed),
        label: label.into(),
        user_id: "user-new".into(),
        tenant: tenant.into(),
    };
    let dr = device_record_bytes(&device).unwrap();
    let mac = pairing_mac(secret, NODE, &ik_pub(), &device.public, &dr).unwrap();
    PairingRequest { device, mac }
}

/// Check `request` sent as `method` and signed by `signer`.
fn check_sent(
    codes: &mut PairingCodeState,
    signer: &SigningKey,
    method: &str,
    request: &PairingRequest,
    at: Instant,
) -> Result<PairingGrant, PairingError> {
    let p = wire::canonical_text(&request.to_json());
    let verified = verified_request(signer, method, &p);
    codes.check(&verified, NODE, &ik_pub(), TENANT, at)
}

/// Check `request` as the device of seed 40 (every request here names
/// it) sends it.
fn check(
    codes: &mut PairingCodeState,
    request: &PairingRequest,
    at: Instant,
) -> Result<PairingGrant, PairingError> {
    check_sent(codes, &key(40), PAIR_METHOD, request, at)
}

#[test]
fn pairing_codes_read_back_however_they_are_typed() {
    let secret = PairingSecret::from_bytes(CODE_BYTES);
    let code = secret.code();
    let compact = secret.compact();
    assert_eq!(code.len(), 19);
    assert_eq!(code.matches('-').count(), 3);
    assert_eq!(compact.len(), PAIRING_CODE_CHARS);
    assert_eq!(code.replace('-', ""), compact.as_str());
    let typed = [
        code.as_str().to_owned(),
        compact.to_lowercase(),
        format!(" {} ", code.replace('-', " ")),
        compact.replace('0', "O").replace('1', "l"),
    ];
    for typed in typed {
        let parsed = PairingSecret::parse(&typed).unwrap();
        assert_eq!(parsed.as_bytes(), &CODE_BYTES, "{typed}");
    }
    let refused = [
        compact[..15].to_owned(),
        format!("{}0", compact.as_str()),
        format!("U{}", &compact[1..]),
    ];
    for bad in refused {
        assert_eq!(
            PairingSecret::parse(&bad).unwrap_err(),
            PairingError::Malformed,
            "{bad}"
        );
    }
    assert_eq!(format!("{secret:?}"), "PairingSecret(<redacted>)");
    let url = secret.qr_url(NODE, &ik_pub()).unwrap();
    let expected = format!(
        "{PAIR_URL}#v=2&n={NODE}&k={}&s={}",
        wire::b64(&ik_pub()),
        compact.as_str()
    );
    assert_eq!(url.as_str(), expected);
}

#[test]
fn qr_addresses_only_take_node_ids() {
    let secret = PairingSecret::from_bytes(CODE_BYTES);
    let too_long = "n".repeat(65);
    let refused = [
        "",
        "node&s=AAAA",
        "node#s=AAAA",
        "node=1",
        "node/x",
        "node%26s",
        "node x",
        "n\u{00e9}",
        too_long.as_str(),
    ];
    for node in refused {
        assert_eq!(
            secret.qr_url(node, &ik_pub()).unwrap_err(),
            PairingError::InvalidId,
            "{node}"
        );
    }
    let longest = "n".repeat(64);
    assert!(secret.qr_url(&longest, &ik_pub()).is_ok());
    assert!(secret.qr_url("Node_1-a", &ik_pub()).is_ok());
}

#[test]
fn pairing_qr_codes() {
    let url = PairingSecret::from_bytes(CODE_BYTES)
        .qr_url(NODE, &ik_pub())
        .unwrap();
    assert!(qr_svg(&url).unwrap().contains("<svg"));
    let text = qr_unicode(&url).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let width = lines[0].chars().count();
    assert!(lines.iter().all(|line| line.chars().count() == width));
    assert_eq!(lines.len(), width.div_ceil(2));
    // The quiet zone is light, drawn as full blocks.
    assert!(lines[0].chars().all(|c| c == '\u{2588}'));
    for line in &lines[..lines.len() - 1] {
        assert!(line.starts_with("\u{2588}\u{2588}") && line.ends_with("\u{2588}\u{2588}"));
    }
}

#[test]
fn pairing_flow() {
    let start = Instant::now();
    let mut codes = PairingCodeState::default();
    let secret = PairingSecret::from_bytes(CODE_BYTES);
    let code = codes
        .create_with(secret.clone(), None, DeviceKind::Phone, false, start)
        .unwrap();
    assert_eq!(
        (code.role(), code.kind(), code.failures()),
        (DeviceRole::Owner, DeviceKind::Phone, 0)
    );
    let request = pairing_request(&secret, 40, "My phone", TENANT);
    let params = json!({
        "device": {
            "pub": wire::b64(&request.device.public),
            "label": "My phone",
            "user_id": "user-new",
            "tenant": TENANT,
        },
        "mac": wire::b64(&request.mac),
    });
    let params = params.as_object().unwrap();
    assert_eq!(PairingRequest::from_params(params), Ok(request.clone()));
    let mut extra = params.clone();
    extra.insert("role".into(), json!("owner"));
    assert_eq!(
        PairingRequest::from_params(&extra),
        Err(PairingError::Malformed)
    );

    assert_eq!(request.to_json(), Value::Object(params.clone()));
    assert!(!format!("{request:?}").contains(&wire::b64(&request.mac)));

    let grant = check(&mut codes, &request, start + Duration::from_secs(60)).unwrap();
    assert_eq!(
        (grant.role, grant.kind),
        (DeviceRole::Owner, DeviceKind::Phone)
    );
    assert_eq!(grant.device, request.device);
    let (ik_pub, head) = (ik_pub(), [3u8; 32]);
    let confirm = grant.confirm(NODE, &ik_pub, &public(40), 1, &head).unwrap();
    assert_eq!(
        confirm,
        confirm_mac(&secret, NODE, &ik_pub, &public(40), 1, &head).unwrap()
    );
    assert_ne!(
        confirm,
        grant.confirm(NODE, &ik_pub, &public(40), 2, &head).unwrap()
    );
    assert!(!format!("{grant:?}").contains(secret.compact().as_str()));
    // The code is used up.
    assert!(codes.active(start).is_none());
    assert_eq!(
        check(&mut codes, &request, start).unwrap_err(),
        PairingError::NoCode
    );
}

#[test]
fn pairing_code_roles_and_kinds() {
    let start = Instant::now();
    let mut codes = PairingCodeState::default();
    let secret = || PairingSecret::from_bytes(CODE_BYTES);
    let later = codes
        .create_with(secret(), None, DeviceKind::Browser, true, start)
        .unwrap();
    assert_eq!(later.role(), DeviceRole::Viewer);
    let chosen = codes
        .create_with(
            secret(),
            Some(DeviceRole::Admin),
            DeviceKind::Browser,
            false,
            start,
        )
        .unwrap();
    assert_eq!(chosen.role(), DeviceRole::Admin);
    for kind in [DeviceKind::Recovery, DeviceKind::Mcp] {
        assert_eq!(
            codes
                .create_with(secret(), None, kind, false, start)
                .unwrap_err(),
            PairingError::BadKind
        );
    }
    let made = *codes
        .create(None, DeviceKind::Browser, false, start)
        .unwrap()
        .secret()
        .as_bytes();
    assert_ne!(made, CODE_BYTES);
    codes.cancel();
    assert!(codes.active(start).is_none());
}

#[test]
fn a_pairing_code_ends_after_five_wrong_tries() {
    let start = Instant::now();
    let secret = PairingSecret::from_bytes(CODE_BYTES);
    let wrong = PairingSecret::from_bytes([1; 10]);
    let bad = pairing_request(&wrong, 40, "Laptop", TENANT);
    let good = pairing_request(&secret, 40, "Laptop", TENANT);
    let mut codes = PairingCodeState::default();
    codes
        .create_with(secret.clone(), None, DeviceKind::Browser, false, start)
        .unwrap();
    for tries in 1..MAX_PAIRING_FAILURES {
        assert_eq!(
            check(&mut codes, &bad, start).unwrap_err(),
            PairingError::WrongMac
        );
        assert_eq!(codes.active(start).map(PairingCode::failures), Some(tries));
    }
    // Four wrong tries leave the code usable.
    assert!(check(&mut codes, &good, start).is_ok());
    codes
        .create_with(secret.clone(), None, DeviceKind::Browser, false, start)
        .unwrap();
    for _ in 1..MAX_PAIRING_FAILURES {
        assert!(check(&mut codes, &bad, start).is_err());
    }
    assert_eq!(
        check(&mut codes, &bad, start).unwrap_err(),
        PairingError::TooManyFailures
    );
    assert_eq!(
        check(&mut codes, &good, start).unwrap_err(),
        PairingError::NoCode
    );
}

#[test]
fn a_pairing_code_expires_is_replaced_and_checks_the_device() {
    let start = Instant::now();
    let first = PairingSecret::from_bytes(CODE_BYTES);
    let second = PairingSecret::from_bytes([2; 10]);
    let mut codes = PairingCodeState::default();
    codes
        .create_with(first.clone(), None, DeviceKind::Browser, false, start)
        .unwrap();
    let end = start + PAIRING_CODE_LIFETIME;
    assert!(codes.active(end - Duration::from_secs(1)).is_some());
    assert!(codes.active(end).is_none());
    let request = pairing_request(&first, 40, "Laptop", TENANT);
    assert_eq!(
        check(&mut codes, &request, end).unwrap_err(),
        PairingError::Expired
    );
    assert_eq!(
        check(&mut codes, &request, start).unwrap_err(),
        PairingError::NoCode
    );
    // A new code replaces the active one.
    codes
        .create_with(first, None, DeviceKind::Browser, false, start)
        .unwrap();
    codes
        .create_with(second.clone(), None, DeviceKind::Browser, false, start)
        .unwrap();
    assert_eq!(
        check(&mut codes, &request, start).unwrap_err(),
        PairingError::WrongMac
    );
    // A device of another organisation, or one with a bad label or key,
    // uses no try.
    let other_tenant = pairing_request(&second, 40, "Laptop", "other-tenant");
    assert_eq!(
        check(&mut codes, &other_tenant, start).unwrap_err(),
        PairingError::WrongTenant
    );
    let bad_label = pairing_request(&second, 40, "Laptop\u{202e}", TENANT);
    assert_eq!(
        check(&mut codes, &bad_label, start).unwrap_err(),
        PairingError::BadDevice
    );
    let mut bad_user = pairing_request(&second, 40, "Laptop", TENANT);
    bad_user.device.user_id = "user:new".into();
    assert_eq!(
        check(&mut codes, &bad_user, start).unwrap_err(),
        PairingError::BadDevice
    );
    // A small-order key cannot have signed the request.
    let mut small_order = pairing_request(&second, 40, "Laptop", TENANT);
    small_order.device.public = small_order_point();
    assert_eq!(
        check(&mut codes, &small_order, start).unwrap_err(),
        PairingError::WrongSigner
    );
    assert_eq!(codes.active(start).map(PairingCode::failures), Some(1));
    let good = pairing_request(&second, 40, "Laptop", TENANT);
    assert!(check(&mut codes, &good, start).is_ok());
}

#[test]
fn a_pairing_request_is_signed_by_the_device_it_adds() {
    let start = Instant::now();
    let secret = PairingSecret::from_bytes(CODE_BYTES);
    let mut codes = PairingCodeState::default();
    codes
        .create_with(secret.clone(), None, DeviceKind::Browser, false, start)
        .unwrap();
    // A request with the right code for device 40, signed by device 41:
    // refused before the code is looked at, using no try.
    let request = pairing_request(&secret, 40, "Laptop", TENANT);
    for _ in 0..MAX_PAIRING_FAILURES {
        assert_eq!(
            check_sent(&mut codes, &key(41), PAIR_METHOD, &request, start).unwrap_err(),
            PairingError::WrongSigner
        );
    }
    assert_eq!(codes.active(start).map(PairingCode::failures), Some(0));
    // Another method's parameters are never a pairing request.
    assert_eq!(
        check_sent(&mut codes, &key(40), VIEWER_METHODS[0], &request, start).unwrap_err(),
        PairingError::WrongMethod
    );
    let grant = check_sent(&mut codes, &key(40), PAIR_METHOD, &request, start).unwrap();
    assert_eq!(grant.device.public, public(40));
}

// roles

#[test]
fn the_role_map_has_no_duplicates() {
    let all: Vec<&str> = all_mapped_methods().collect();
    let unique: BTreeSet<&str> = all.iter().copied().collect();
    assert_eq!(all.len(), unique.len());
    assert_eq!(VIEWER_METHODS.len(), 19);
    assert_eq!(ADMIN_METHODS.len(), 73);
    assert_eq!(OWNER_METHODS.len(), 2);
    assert!(!unique.contains(PAIR_METHOD));
    for method in RECOVERY_METHODS {
        assert_eq!(min_role_for_method(method), Some(DeviceRole::Viewer));
    }
}

#[test]
fn methods_need_their_role() {
    let actor = |kind, role| PortalActor {
        device_id: "device".into(),
        user_id: "user".into(),
        tenant: TENANT.into(),
        role,
        kind,
        mcp: None,
    };
    let viewer = actor(DeviceKind::Browser, Some(DeviceRole::Viewer));
    let admin = actor(DeviceKind::Phone, Some(DeviceRole::Admin));
    let owner = actor(DeviceKind::Browser, Some(DeviceRole::Owner));
    let recovery = actor(DeviceKind::Recovery, None);
    let assistant = actor(DeviceKind::Mcp, Some(DeviceRole::Owner));
    let viewer_assistant = actor(DeviceKind::Mcp, Some(DeviceRole::Viewer));
    let roleless = actor(DeviceKind::Browser, None);
    for method in VIEWER_METHODS {
        assert!(allowed_for_actor(&viewer, method), "{method}");
        assert!(allowed_for_actor(&admin, method), "{method}");
        assert!(allowed_for_actor(&owner, method), "{method}");
    }
    for method in ADMIN_METHODS {
        assert!(!allowed_for_actor(&viewer, method), "{method}");
        assert!(allowed_for_actor(&admin, method), "{method}");
        assert!(allowed_for_actor(&owner, method), "{method}");
    }
    for method in OWNER_METHODS {
        assert!(!allowed_for_actor(&viewer, method), "{method}");
        assert!(!allowed_for_actor(&admin, method), "{method}");
        assert!(allowed_for_actor(&owner, method), "{method}");
        assert!(!allowed_for_actor(&recovery, method), "{method}");
    }
    for method in crate::cloud::mcp_policy::ASSISTANT_METHODS {
        assert!(min_role_for_method(method).is_some(), "{method}");
    }
    for method in all_mapped_methods() {
        // An assistant: only the assistant methods, and only those its
        // role allows.
        assert_eq!(
            allowed_for_actor(&assistant, method),
            crate::cloud::mcp_policy::ASSISTANT_METHODS.contains(&method),
            "{method}"
        );
        assert_eq!(
            allowed_for_actor(&viewer_assistant, method),
            crate::cloud::mcp_policy::ASSISTANT_METHODS.contains(&method)
                && min_role_for_method(method) == Some(DeviceRole::Viewer),
            "{method}"
        );
        assert!(!allowed_for_actor(&roleless, method), "{method}");
        assert_eq!(
            allowed_for_actor(&recovery, method),
            RECOVERY_METHODS.contains(&method),
            "{method}"
        );
    }
    for method in [
        PAIR_METHOD,
        "camera.local_devices",
        "auth.login",
        "events",
        "",
    ] {
        assert_eq!(min_role_for_method(method), None, "{method}");
        assert!(!allowed_for_actor(&owner, method), "{method}");
    }
}

/// `text` from `start` up to (not including) the first `end` after it.
fn section<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let from = text
        .find(start)
        .unwrap_or_else(|| panic!("{start:?} is gone"));
    let rest = &text[from..];
    let to = rest[start.len()..]
        .find(end)
        .unwrap_or_else(|| panic!("the end of {start:?} is gone"));
    &rest[..start.len() + to]
}

/// The method names matched in the portal's request dispatcher and the
/// functions it hands PTZ, discovery and official-plugin methods to.
fn relayed_methods() -> BTreeSet<String> {
    let source = include_str!("../../remote_config.rs");
    let production = source.split("\n#[cfg(test)]").next().unwrap();
    let regions = [
        section(
            production,
            "async fn execute_shown(",
            "\n    async fn call(",
        ),
        section(production, "async fn discovery(", "\n    }\n"),
        section(production, "\nfn ptz_params(", "\n}\n"),
        section(production, "\nfn official_request(", "\n}\n"),
    ];
    let mut methods = BTreeSet::new();
    for region in regions {
        for line in region.lines().map(str::trim_start) {
            let Some((pattern, _)) = line.split_once("=>") else {
                continue;
            };
            if !pattern.starts_with('"') {
                continue;
            }
            for (index, part) in pattern.split('"').enumerate() {
                let method = part.contains('.')
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_');
                if index % 2 == 1 && method {
                    methods.insert(part.to_owned());
                }
            }
        }
    }
    methods
}

#[test]
fn every_relayed_method_has_a_role_and_every_role_entry_is_relayed() {
    let relayed = relayed_methods();
    let mapped: BTreeSet<String> = all_mapped_methods()
        .filter(|method| !method.starts_with("devices."))
        .map(str::to_owned)
        .collect();
    assert_eq!(relayed, mapped);
    assert_eq!(relayed.len(), 92);
}

// The parameters and results of the `devices.*` methods.

fn listed_owner() -> ListedDevice {
    let log = paired_log();
    let record = log
        .state()
        .lookup_active_device(&public(OWNER), NOW)
        .unwrap();
    ListedDevice::from_record(record)
}

fn object(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn listed_devices_round_trip_and_parse_strictly() {
    let listed = listed_owner();
    assert_eq!(listed.device_id, wire::device_id(&public(OWNER)));
    assert_eq!(listed.public, public(OWNER));
    let value = listed.to_json();
    assert_eq!(ListedDevice::from_json(&value).unwrap(), listed);

    let mutations: [fn(&mut Value); 8] = [
        |v| v["device_id"] = json!(wire::device_id(&public(VIEWER))),
        |v| v["extra"] = json!(1),
        |v| {
            v.as_object_mut().unwrap().remove("label");
        },
        |v| v["role"] = json!("root"),
        |v| v["kind"] = json!("tablet"),
        |v| v["added_by"]["extra"] = Value::Null,
        |v| v["expires_at"] = json!("soon"),
        |v| v["pub"] = json!(wire::b64(&[1; 31])),
    ];
    for (index, mutate) in mutations.iter().enumerate() {
        let mut changed = value.clone();
        mutate(&mut changed);
        assert!(ListedDevice::from_json(&changed).is_err(), "{index}");
    }
}

#[test]
fn pair_results_round_trip_and_parse_strictly() {
    let result = PairResult {
        confirm: [9; 32],
        sealing: sealing_key().statement(&ik(), NODE).unwrap(),
        device: listed_owner(),
    };
    let value = result.to_json();
    assert_eq!(PairResult::from_json(&value).unwrap(), result);

    let mutations: [fn(&mut Value); 4] = [
        |v| v["head"] = json!({}),
        |v| v["confirm"] = json!(wire::b64(&[9; 31])),
        |v| v["device"]["pub"] = json!(wire::b64(&public(VIEWER))),
        |v| {
            v.as_object_mut().unwrap().remove("sealing");
        },
    ];
    for (index, mutate) in mutations.iter().enumerate() {
        let mut changed = value.clone();
        mutate(&mut changed);
        assert!(PairResult::from_json(&changed).is_err(), "{index}");
    }
}

#[test]
fn apply_params_take_one_to_sixteen_operations_of_the_right_shape() {
    let signed = SignedOp {
        o: "{}".into(),
        sig: [3; 64],
    };
    let item = signed.to_json();
    let params = object(json!({"ops": [item.clone()]}));
    let parsed = ApplyParams::from_params(&params, true).unwrap();
    assert_eq!(parsed.ops, vec![ApplyItem::Signed(signed)]);
    assert_eq!(parsed.to_json(), Value::Object(params.clone()));

    let relay = object(json!({"ops": [{"o": "{}"}]}));
    let parsed = ApplyParams::from_params(&relay, false).unwrap();
    assert_eq!(parsed.ops, vec![ApplyItem::Relay("{}".into())]);
    assert_eq!(parsed.ops[0].o(), "{}");
    // Each shape only where it belongs: no signature from the relay, and a
    // sealed request's operations are always signed.
    assert!(ApplyParams::from_params(&relay, true).is_err());
    assert!(ApplyParams::from_params(&params, false).is_err());

    let full = object(json!({"ops": vec![item.clone(); MAX_APPLY_OPS]}));
    assert_eq!(
        ApplyParams::from_params(&full, true).unwrap().ops.len(),
        MAX_APPLY_OPS
    );
    for bad in [
        json!({"ops": []}),
        json!({"ops": vec![item.clone(); MAX_APPLY_OPS + 1]}),
        json!({"ops": [item.clone()], "extra": 1}),
        json!({}),
        json!({"ops": item.clone()}),
        json!({"ops": [{"o": "{}", "sig": wire::b64(&[3; 63])}]}),
    ] {
        assert!(
            ApplyParams::from_params(&object(bad.clone()), true).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn apply_results_name_each_operation_by_its_id() {
    let operation = op("apply-result", OpSigner::Local, revoke(VIEWER));
    let read = OpResult::for_op(&operation.to_text(), "accept");
    assert_eq!(read.op_id, Some(operation.op_id));
    let unread = OpResult::for_op("not an operation", "malformed");
    assert_eq!(unread.op_id, None);
    assert_eq!(
        unread.to_json(),
        json!({"op_id": null, "result": "malformed"})
    );

    let result = ApplyResult {
        results: vec![read, unread],
    };
    assert_eq!(ApplyResult::from_json(&result.to_json()).unwrap(), result);
    for bad in [
        json!({"results": [{"op_id": null}]}),
        json!({"results": [{"op_id": null, "result": "accept", "extra": 1}]}),
        json!({"results": [{"op_id": wire::b64(&[1; 15]), "result": "accept"}]}),
        json!({"results": [], "extra": 1}),
    ] {
        assert!(ApplyResult::from_json(&bad).is_err(), "{bad}");
    }
}

#[test]
fn list_results_round_trip_and_the_list_takes_no_parameters() {
    let result = ListResult {
        devices: vec![listed_owner()],
        head: paired_log().head_statement(&ik(), NOW).unwrap(),
    };
    let value = result.to_json();
    assert_eq!(ListResult::from_json(&value).unwrap(), result);
    let mut headless = value.clone();
    headless.as_object_mut().unwrap().remove("head");
    assert!(ListResult::from_json(&headless).is_err());

    assert!(check_list_params(&object(json!({}))).is_ok());
    assert!(check_list_params(&object(json!({"user_id": "u"}))).is_err());
}

// Operations kept by the cloud.

/// A pull answer with these signed and relay items.
fn pull_answer(signed: Vec<Value>, relay: Vec<Value>) -> Value {
    json!({"signed": signed, "relay": relay})
}

#[test]
fn a_pull_answer_is_read_item_by_item_with_each_op_id() {
    use super::queue::{op_id_of, PulledOps, MAX_PULLED_OPS};
    let revoke = op(
        "queue-revoke",
        device(OWNER),
        Target::Revoke {
            public: public(VIEWER),
        },
    )
    .sign(&key(OWNER))
    .unwrap();
    let relay = op(
        "queue-relay",
        OpSigner::Relay,
        Target::RevokeUser {
            user_id: "user-viewer".into(),
        },
    )
    .to_text();
    let unreadable_sig = json!({"o": revoke.o, "sig": "AAAA"});
    let extra_key = json!({"o": relay, "sig": wire::b64(&[0; 64])});
    let answer = pull_answer(
        vec![
            revoke.to_json(),
            unreadable_sig,
            json!({"o": "{\"op_id\":7}", "sig": wire::b64(&[1; 64])}),
            json!("not an item"),
        ],
        vec![json!({ "o": relay }), extra_key, json!({"o": 7})],
    );
    let pulled = PulledOps::from_json(&answer).unwrap();
    assert_eq!(pulled.len(), 7);
    assert!(!pulled.is_full());
    /// An item's `op_id`, and its `o` or the code it is answered with.
    type Read<'a> = (Option<[u8; 16]>, Result<&'a str, &'static str>);
    let order: Vec<Read<'_>> = pulled
        .in_order()
        .map(|queued| {
            (
                queued.op_id,
                queued
                    .item
                    .as_ref()
                    .map(ApplyItem::o)
                    .map_err(OpError::code),
            )
        })
        .collect();
    let revoke_id = Some(op_id("queue-revoke"));
    let relay_id = Some(op_id("queue-relay"));
    assert_eq!(
        order,
        [
            (revoke_id, Ok(revoke.o.as_str())),
            (revoke_id, Err("malformed")),
            // `o` is read later, as `devices.apply` reads it; no op_id in it.
            (None, Ok("{\"op_id\":7}")),
            (None, Err("malformed")),
            (relay_id, Ok(relay.as_str())),
            // The relay's items carry no signature.
            (relay_id, Err("malformed")),
            (None, Err("malformed")),
        ]
    );
    assert_eq!(op_id_of(&revoke.o), revoke_id);
    assert_eq!(op_id_of("{\"op_id\":\"short\"}"), None);
    assert_eq!(op_id_of("not JSON"), None);
    // Written back, only the readable items, as sent.
    assert_eq!(
        PulledOps::from_json(&pulled.to_json()).unwrap().len(),
        3,
        "{}",
        pulled.to_json()
    );

    // A newer portal's extra keys are ignored; anything else about the
    // answer's shape refuses it whole.
    let mut extra = pull_answer(vec![], vec![]);
    extra["next"] = json!(true);
    assert!(PulledOps::from_json(&extra).unwrap().is_empty());
    let full: Vec<Value> = (0..MAX_PULLED_OPS).map(|_| json!({ "o": relay })).collect();
    assert!(PulledOps::from_json(&pull_answer(vec![], full.clone()))
        .unwrap()
        .is_full());
    assert!(PulledOps::from_json(&pull_answer(full.clone(), vec![]))
        .unwrap()
        .is_full());
    let mut too_many = full;
    too_many.push(json!({ "o": relay }));
    for bad in [
        pull_answer(too_many.clone(), vec![]),
        pull_answer(vec![], too_many),
        json!({"signed": []}),
        json!({"relay": []}),
        json!({"signed": {}, "relay": []}),
        json!([]),
        Value::Null,
    ] {
        assert_eq!(PulledOps::from_json(&bad), Err(OpError::Malformed), "{bad}");
    }
}

/// An `o` longer than [`MAX_OP_BYTES`] names no `op_id`: it is refused by
/// its length before it is parsed, even when it is valid JSON with a
/// readable `op_id` (one at the limit is still read). Pulled, such an item
/// is kept to be answered `malformed`, without an `op_id`.
#[test]
fn an_oversized_o_is_not_parsed_for_its_op_id() {
    use super::queue::{op_id_of, PulledOps};
    let id = wire::b64(&[5; 16]);
    let text = |len: usize| {
        let head = format!("{{\"op_id\":\"{id}\",\"pad\":\"");
        format!("{head}{}\"}}", "x".repeat(len - head.len() - 2))
    };
    let at_limit = text(MAX_OP_BYTES);
    assert_eq!(at_limit.len(), MAX_OP_BYTES);
    assert_eq!(op_id_of(&at_limit), Some([5; 16]));
    let over = text(MAX_OP_BYTES + 1);
    assert_eq!(over.len(), MAX_OP_BYTES + 1);
    assert!(serde_json::from_str::<Value>(&over).is_ok());
    assert_eq!(op_id_of(&over), None);
    assert_eq!(op_id_of(&"[".repeat(4 * MAX_OP_BYTES)), None);

    let pulled = PulledOps::from_json(&pull_answer(
        vec![json!({"o": over, "sig": wire::b64(&[0; 64])})],
        vec![json!({ "o": over })],
    ))
    .unwrap();
    assert_eq!(pulled.len(), 2);
    assert!(pulled.in_order().all(|queued| queued.op_id.is_none()));
    assert_eq!(Operation::parse(&over), Err(OpError::Malformed));
}

#[test]
fn results_are_sent_as_the_portal_reads_them() {
    use super::queue::{is_result_code, results_from_json, results_json, MAX_RESULTS};
    let results = vec![
        OpResult {
            op_id: Some([3; 16]),
            result: "accept".into(),
        },
        OpResult {
            op_id: None,
            result: "malformed".into(),
        },
    ];
    let value = results_json(&results).unwrap();
    assert_eq!(
        value,
        json!([
            {"op_id": wire::b64(&[3; 16]), "result": "accept"},
            {"op_id": null, "result": "malformed"},
        ])
    );
    assert_eq!(value[0]["op_id"].as_str().unwrap().len(), 22);
    assert_eq!(results_from_json(&value).unwrap(), results);

    // Every answer the rules give is a code the portal takes.
    let errors = [
        OpError::Malformed,
        OpError::DuplicateKey,
        OpError::Version,
        OpError::WrongNode,
        OpError::WrongNodeKey,
        OpError::WrongTenant,
        OpError::WrongList,
        OpError::InvalidId,
        OpError::Reserved,
        OpError::BadSignature,
        OpError::BadKey,
        OpError::ReplayedOp,
        OpError::Expired,
        OpError::Lifetime,
        OpError::SignerNotApproved,
        OpError::NotAllowed,
        OpError::RaisesOwnRole,
        OpError::Tombstoned,
        OpError::AlreadyActive,
        OpError::UnknownDevice,
        OpError::InvalidTarget,
        OpError::Label,
        OpError::UserCap,
        OpError::RecorderCap,
        OpError::LogFull,
        OpError::WrongOrigin,
        OpError::FutureIat,
        OpError::Policy,
        OpError::Expiry,
        OpError::TooLate,
    ];
    let longest = "x".repeat(64);
    let mut codes: Vec<&str> = errors.iter().map(OpError::code).collect();
    codes.extend([
        "accept",
        "no_change",
        "stale",
        "store_failed",
        "unavailable",
        "no_randomness",
        "a",
        &longest,
    ]);
    for code in codes {
        assert!(is_result_code(code), "{code}");
    }
    let too_long = "x".repeat(65);
    for code in ["", "Accept", "1st", "no-change", "_x", "é", &too_long] {
        assert!(!is_result_code(code), "{code}");
        let bad = [OpResult {
            op_id: None,
            result: code.to_owned(),
        }];
        assert_eq!(results_json(&bad), None, "{code}");
    }
    assert_eq!(results_json(&[]), None);
    let most = vec![results[0].clone(); MAX_RESULTS];
    assert!(results_json(&most).is_some());
    let too_many = vec![results[0].clone(); MAX_RESULTS + 1];
    assert_eq!(results_json(&too_many), None);
}
