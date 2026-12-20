//! `device-log-assistant-v1.json`: a stored device log with assistant
//! entries (an `add` of an assistant, a `set_policy` that narrows its
//! policy, one that widens it, and a `renew`), followed by a lower role for
//! the user who approved and renewed it.
//!
//! Like `device-log-v1.json`, it stands for logs recorders have stored:
//! every later version must rebuild it to the same head and the same list,
//! whatever its admission policy (the methods an assistant may be given,
//! the camera id rule and cap, who may renew) becomes. The file is the
//! test: it is never regenerated. A change to the replay rules needs a new
//! operation version instead.

use serde_json::{json, Value};

use super::log::{DeviceLog, LogEntry};
use super::ops::{OpSigner, Target};
use super::vectors::{
    add, add_assistant, assistant_policy, device, fixture_path, ik_pub, key, op_at, public,
    read_fixture, LIST, NODE, NOW, TENANT,
};
use super::wire;
use super::{DeviceKind, DeviceRole};

const FIXTURE: &str = "device-log-assistant-v1.json";
const DAY: u64 = 86_400;

// Key seeds.
const OWNER: u8 = 71;
const MEMBER: u8 = 72;
const ASSISTANT: u8 = 73;

/// The policy the member approves the assistant with.
fn approved() -> Value {
    json!({
        "v": 1,
        "methods": ["events.list", "camera.list", "events.get", "events.thumbnail"],
        "allow_pictures": true,
        "camera_ids": ["yard", "front"],
    })
}

/// The member narrows it: fewer methods, no pictures, one camera.
fn narrowed() -> Value {
    json!({
        "v": 1,
        "methods": ["events.list", "camera.list"],
        "allow_pictures": false,
        "camera_ids": ["front"],
    })
}

/// The owner widens it: every camera, pictures, alert rules too.
fn widened() -> Value {
    assistant_policy(
        &[
            "alerts.get",
            "camera.list",
            "events.get",
            "events.list",
            "events.thumbnail",
        ],
        true,
    )
}

/// The log as this release writes it: what the fixture was made from.
fn generate() -> (DeviceLog, Vec<LogEntry>) {
    use DeviceRole::{Admin, Owner, Viewer};
    let mut log = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    let mut entries = Vec::new();
    let pairing = op_at(
        "assistant-log-pair-owner",
        OpSigner::Local,
        add(OWNER, DeviceKind::Browser, "user-owner", Some(Owner)),
        NOW - 1000,
    );
    entries.push(
        log.apply_local(&pairing.to_text(), NOW - 1000)
            .unwrap()
            .entry()
            .unwrap(),
    );
    let signed = [
        (
            "assistant-log-add-member",
            OWNER,
            add(MEMBER, DeviceKind::Browser, "user-member", Some(Admin)),
            NOW - 900,
        ),
        (
            "assistant-log-add-assistant",
            MEMBER,
            add_assistant(
                ASSISTANT,
                "user-member",
                Admin,
                approved(),
                NOW - 800 + 10 * DAY,
            ),
            NOW - 800,
        ),
        (
            "assistant-log-narrow",
            MEMBER,
            Target::SetPolicy {
                public: public(ASSISTANT),
                policy: narrowed(),
            },
            NOW - 700,
        ),
        (
            "assistant-log-widen",
            OWNER,
            Target::SetPolicy {
                public: public(ASSISTANT),
                policy: widened(),
            },
            NOW - 600,
        ),
        (
            "assistant-log-renew",
            MEMBER,
            Target::Renew {
                public: public(ASSISTANT),
                expires_at: NOW - 500 + 20 * DAY,
            },
            NOW - 500,
        ),
        (
            "assistant-log-lower-member",
            OWNER,
            Target::SetRole {
                public: public(MEMBER),
                role: Viewer,
            },
            NOW - 400,
        ),
    ];
    for (label, seed, target, at) in signed {
        let op = op_at(label, device(seed), target, at)
            .sign(&key(seed))
            .unwrap();
        entries.push(log.apply_signed(&op, at).unwrap().entry().unwrap());
    }
    (log, entries)
}

fn fixture_of(log: &DeviceLog, entries: &[LogEntry]) -> Value {
    let assistant = log
        .state()
        .lookup_listed_device(&public(ASSISTANT))
        .unwrap();
    json!({
        "description": "A stored device log with assistant entries: a local admin pairs an \
            owner browser; the owner adds a member browser (admin); the member approves an \
            assistant (kind mcp, role admin) with a version 1 policy; the member narrows its \
            policy; the owner widens it; the member renews it; the owner lowers the member to \
            viewer. Every later version must rebuild these entries to head, with the assistant \
            as listed in assistant (its policy stored as on admission, sorted) and the member \
            a viewer, whatever its admission rules become. Never regenerated.",
        "node_id": NODE,
        "tenant": TENANT,
        "list_id": wire::b64(&LIST),
        "ik_public": wire::b64(&ik_pub()),
        "entries": entries.iter().map(LogEntry::to_json).collect::<Vec<_>>(),
        "seq": log.seq(),
        "head": wire::b64(&log.head()),
        "assistant": {
            "pub": wire::b64(&assistant.public),
            "user_id": assistant.user_id,
            "role": assistant.role.map(DeviceRole::as_str),
            "policy": assistant.policy,
            "expires_at": assistant.expires_at,
            "first_added_at": assistant.first_added_at,
            "approver": assistant.added_by.approver.map(|key| wire::b64(&key)),
        },
        "member": {
            "pub": wire::b64(&public(MEMBER)),
            "role": "viewer",
        },
    })
}

/// Writes the fixture once. It refuses to replace an existing file: the
/// entries stand for logs already stored and must never change.
#[test]
#[ignore = "writes the assistant device-log fixture once"]
fn write_assistant_log_fixture() {
    let path = fixture_path(FIXTURE);
    assert!(
        !path.exists(),
        "{FIXTURE} exists and must never be regenerated"
    );
    let (log, entries) = generate();
    let text = serde_json::to_string_pretty(&fixture_of(&log, &entries)).unwrap() + "\n";
    std::fs::write(path, text).unwrap();
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is not a string"))
}

fn rebuild_fixture() -> (Value, DeviceLog) {
    let v = read_fixture(FIXTURE);
    let entries: Vec<LogEntry> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| LogEntry::from_json(entry).unwrap())
        .collect();
    let log = DeviceLog::rebuild(
        text(&v, "node_id"),
        &wire::unb64_array(text(&v, "ik_public")).unwrap(),
        text(&v, "tenant"),
        wire::unb64_array(text(&v, "list_id")).unwrap(),
        &entries,
    )
    .unwrap();
    (v, log)
}

#[test]
fn the_stored_assistant_log_always_rebuilds() {
    let (v, log) = rebuild_fixture();
    assert_eq!(wire::b64(&log.head()), text(&v, "head"));
    assert_eq!(Some(log.seq()), v["seq"].as_u64());
    let expected = &v["assistant"];
    let public: [u8; 32] = wire::unb64_array(text(expected, "pub")).unwrap();
    let assistant = log.state().lookup_listed_device(&public).unwrap();
    assert_eq!(assistant.kind, DeviceKind::Mcp);
    assert_eq!(assistant.user_id, text(expected, "user_id"));
    assert_eq!(
        assistant.role.map(DeviceRole::as_str),
        expected["role"].as_str()
    );
    // The policy the owner widened it to, stored as admission stored it.
    assert_eq!(assistant.policy, expected["policy"]);
    // The expiry of the renewal, which its signer could make while it was
    // an admin, though it is a viewer now.
    assert_eq!(assistant.expires_at, expected["expires_at"].as_u64());
    assert_eq!(
        Some(assistant.first_added_at),
        expected["first_added_at"].as_u64()
    );
    let member: [u8; 32] = wire::unb64_array(text(&v["member"], "pub")).unwrap();
    assert_eq!(
        log.state()
            .lookup_listed_device(&member)
            .unwrap()
            .role
            .map(DeviceRole::as_str),
        v["member"]["role"].as_str()
    );
    assert_eq!(
        assistant
            .added_by
            .approver
            .map(|key| wire::b64(&key))
            .as_deref(),
        expected["approver"].as_str()
    );
}

#[test]
fn the_assistant_log_fixture_holds_every_assistant_operation() {
    let v = read_fixture(FIXTURE);
    let ops: Vec<String> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let o: Value = serde_json::from_str(entry["o"].as_str().unwrap()).unwrap();
            let kind = o["target"]["kind"].as_str().unwrap_or_default();
            format!(
                "{}{}",
                o["op"].as_str().unwrap(),
                if kind == "mcp" { ":mcp" } else { "" }
            )
        })
        .collect();
    assert_eq!(
        ops,
        [
            "add",
            "add",
            "add:mcp",
            "set_policy",
            "set_policy",
            "renew",
            "set_role"
        ]
    );
}

#[test]
fn rebuilding_gives_the_list_admission_made() {
    // Today's admission and the replay of its entries agree, policies
    // included, byte for byte.
    let (live, entries) = generate();
    let rebuilt = DeviceLog::rebuild(NODE, &ik_pub(), TENANT, LIST, &entries).unwrap();
    assert_eq!(rebuilt.head(), live.head());
    let records = |log: &DeviceLog| log.state().devices().cloned().collect::<Vec<_>>();
    assert_eq!(records(&rebuilt), records(&live));
}
