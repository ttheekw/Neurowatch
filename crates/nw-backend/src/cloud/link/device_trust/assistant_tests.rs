//! Assistant devices (`kind: "mcp"`) on the device list: `add` with a
//! policy and an expiry, `set_policy`, `renew`, and who may sign each.

use serde_json::{json, Value};

use super::log::LogOrigin;
use super::ops::{
    AddTarget, AddedBy, Change, DeviceRecord, DeviceState, OpError, OpOutcome, OpSigner, Target,
};
use super::vectors::{add, device, ik_pub, key, op, op_at, public, LIST, NODE, NOW, TENANT};
use super::vectors::{ADMIN, OWNER, PHONE, RECOVERY, UNKNOWN, VIEWER};
use super::wire;
use super::{DeviceKind, DeviceRole, ListedDevice};
use crate::cloud::mcp_policy::{
    McpPolicy, MAX_ASSISTANT_LIFETIME_SECS, MAX_ASSISTANT_TOTAL_SECS, RENEW_GRACE_SECS,
};

const DAY: u64 = 86_400;
/// The assistant's key seed.
const ASSISTANT: u8 = 30;
const OTHER_ASSISTANT: u8 = 31;

fn base() -> DeviceState {
    use DeviceKind::{Browser, Phone, Recovery};
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = DeviceState::new(NODE, &ik_pub(), TENANT, LIST);
    local(
        &mut state,
        "owner",
        add(OWNER, Browser, "user-owner", Some(Owner)),
    )
    .unwrap();
    for (label, target) in [
        ("admin", add(ADMIN, Browser, "user-admin", Some(Admin))),
        ("viewer", add(VIEWER, Browser, "user-viewer", Some(Viewer))),
        ("phone", add(PHONE, Phone, "user-viewer", Some(Viewer))),
        ("recovery", add(RECOVERY, Recovery, "org-recovery", None)),
    ] {
        signed(&mut state, label, OWNER, target).unwrap();
    }
    state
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

fn change(outcome: Result<OpOutcome, OpError>) -> Change {
    match outcome {
        Ok(OpOutcome::Applied(applied)) => applied.change,
        other => panic!("expected a change, got {other:?}"),
    }
}

fn policy(methods: &[&str], pictures: bool, cameras: Option<&[&str]>) -> Value {
    json!({"v": 1, "methods": methods, "allow_pictures": pictures, "camera_ids": cameras})
}

fn wide() -> Value {
    policy(
        &[
            "camera.list",
            "events.list",
            "events.thumbnail",
            "alerts.get",
        ],
        true,
        None,
    )
}

fn narrow() -> Value {
    policy(&["camera.list", "events.list"], false, Some(&["front"]))
}

fn assistant(seed: u8, user: &str, role: DeviceRole, policy: Value, expires_at: u64) -> Target {
    Target::Add(AddTarget {
        public: public(seed),
        kind: DeviceKind::Mcp,
        user_id: user.to_owned(),
        role: Some(role),
        label: "Home assistant".into(),
        policy,
        expires_at: Some(expires_at),
    })
}

fn record(state: &DeviceState, seed: u8) -> DeviceRecord {
    state.lookup_listed_device(&public(seed)).unwrap().clone()
}

/// The viewer's assistant, approved by the viewer's browser.
fn with_assistant() -> DeviceState {
    let mut state = base();
    let target = assistant(
        ASSISTANT,
        "user-viewer",
        DeviceRole::Viewer,
        wide(),
        NOW + DAY,
    );
    change(signed(&mut state, "add-assistant", VIEWER, target));
    state
}

/// An assistant put on the list as `record` says, approved by the viewer.
fn insert(state: &mut DeviceState, first_added_at: u64, expires_at: u64) {
    state.insert_for_test(DeviceRecord {
        public: public(OTHER_ASSISTANT),
        device_id: wire::device_id(&public(OTHER_ASSISTANT)),
        kind: DeviceKind::Mcp,
        role: Some(DeviceRole::Viewer),
        user_id: "user-viewer".into(),
        label: "assistant".into(),
        added_at: first_added_at,
        added_by: AddedBy {
            origin: LogOrigin::Device,
            approver: Some(public(VIEWER)),
            approver_user_id: Some("user-viewer".into()),
        },
        expires_at: Some(expires_at),
        first_added_at,
        policy: McpPolicy::from_value(&wide()).unwrap().to_value(),
    });
}

fn renew(seed: u8, expires_at: u64) -> Target {
    Target::Renew {
        public: public(seed),
        expires_at,
    }
}

fn set_policy(seed: u8, policy: Value) -> Target {
    Target::SetPolicy {
        public: public(seed),
        policy,
    }
}

#[test]
fn an_assistant_is_added_with_its_policy_expiry_and_approver() {
    let state = with_assistant();
    let added = record(&state, ASSISTANT);
    assert_eq!(added.kind, DeviceKind::Mcp);
    assert_eq!(added.expires_at, Some(NOW + DAY));
    assert_eq!(added.first_added_at, NOW);
    assert_eq!(added.added_by.approver, Some(public(VIEWER)));
    assert_eq!(
        added.added_by.approver_user_id.as_deref(),
        Some("user-viewer")
    );
    // Stored as the canonical policy (sorted methods).
    assert_eq!(
        added.policy,
        McpPolicy::from_value(&wide()).unwrap().to_value()
    );
    // Listed with its policy and first approval; other kinds are not.
    let listed = ListedDevice::from_record(&added).to_json();
    assert_eq!(listed["policy"], added.policy);
    assert_eq!(listed["first_added_at"], NOW);
    assert_eq!(ListedDevice::from_json(&listed).unwrap().to_json(), listed);
    let browser = ListedDevice::from_record(&record(&state, VIEWER)).to_json();
    assert!(browser.get("policy").is_none() && browser.get("first_added_at").is_none());
    let mut with_policy = browser.clone();
    with_policy["policy"] = Value::Null;
    assert_eq!(
        ListedDevice::from_json(&with_policy),
        Err(OpError::Malformed)
    );
    let mut without_policy = listed;
    without_policy
        .as_object_mut()
        .unwrap()
        .remove("first_added_at");
    assert_eq!(
        ListedDevice::from_json(&without_policy),
        Err(OpError::Malformed)
    );
}

#[test]
fn an_assistant_needs_a_valid_policy_role_and_expiry() {
    let mut state = base();
    let cases = [
        (
            "null-policy",
            assistant(
                ASSISTANT,
                "user-owner",
                DeviceRole::Viewer,
                Value::Null,
                NOW + DAY,
            ),
            OpError::Policy,
        ),
        (
            "version",
            assistant(
                ASSISTANT,
                "user-owner",
                DeviceRole::Viewer,
                json!({"v": 2, "methods": [], "allow_pictures": false, "camera_ids": null}),
                NOW + DAY,
            ),
            OpError::Policy,
        ),
        (
            "unknown-method",
            assistant(
                ASSISTANT,
                "user-owner",
                DeviceRole::Viewer,
                policy(&["config.set"], false, None),
                NOW + DAY,
            ),
            OpError::Policy,
        ),
        (
            "extra-key",
            assistant(
                ASSISTANT,
                "user-owner",
                DeviceRole::Viewer,
                json!({"v": 1, "methods": [], "allow_pictures": false, "camera_ids": null, "x": 1}),
                NOW + DAY,
            ),
            OpError::Policy,
        ),
        (
            "past",
            assistant(ASSISTANT, "user-owner", DeviceRole::Viewer, wide(), NOW),
            OpError::Expiry,
        ),
        (
            "too-long",
            assistant(
                ASSISTANT,
                "user-owner",
                DeviceRole::Viewer,
                wide(),
                NOW + MAX_ASSISTANT_LIFETIME_SECS + 1,
            ),
            OpError::Expiry,
        ),
    ];
    for (label, target, error) in cases {
        assert_eq!(
            signed(&mut state, label, OWNER, target),
            Err(error),
            "{label}"
        );
    }
    let mut no_expiry = assistant(ASSISTANT, "user-owner", DeviceRole::Viewer, wide(), NOW);
    if let Target::Add(add) = &mut no_expiry {
        add.expires_at = None;
    }
    assert_eq!(
        signed(&mut state, "no-expiry", OWNER, no_expiry),
        Err(OpError::InvalidTarget)
    );
    let mut no_role = assistant(
        ASSISTANT,
        "user-owner",
        DeviceRole::Viewer,
        wide(),
        NOW + DAY,
    );
    if let Target::Add(add) = &mut no_role {
        add.role = None;
    }
    assert_eq!(
        signed(&mut state, "no-role", OWNER, no_role),
        Err(OpError::InvalidTarget)
    );
    // A browser never has a policy.
    let mut browser = add(
        UNKNOWN,
        DeviceKind::Browser,
        "user-owner",
        Some(DeviceRole::Viewer),
    );
    if let Target::Add(add) = &mut browser {
        add.policy = wide();
    }
    assert_eq!(
        signed(&mut state, "browser-policy", OWNER, browser),
        Err(OpError::InvalidTarget)
    );
    // The longest approval is accepted.
    let longest = assistant(
        ASSISTANT,
        "user-owner",
        DeviceRole::Viewer,
        wide(),
        NOW + MAX_ASSISTANT_LIFETIME_SECS,
    );
    change(signed(&mut state, "longest", OWNER, longest));
}

#[test]
fn who_may_add_an_assistant() {
    use DeviceRole::{Admin, Owner, Viewer};
    let target = |user: &str, role| assistant(ASSISTANT, user, role, wide(), NOW + DAY);
    let refused = [
        // Another user's, or above the signer's own role.
        ("viewer-other-user", VIEWER, target("user-owner", Viewer)),
        ("viewer-raises", VIEWER, target("user-viewer", Admin)),
        // The admin rule is for viewer browsers and phones only.
        ("admin-other-user", ADMIN, target("user-viewer", Viewer)),
        ("recovery-adds", RECOVERY, target("user-owner", Viewer)),
    ];
    let mut state = base();
    for (label, seed, target) in refused {
        assert_eq!(
            signed(&mut state, label, seed, target),
            Err(OpError::NotAllowed),
            "{label}"
        );
    }
    assert_eq!(
        relay(&mut state, "relay-adds", target("user-owner", Viewer)),
        Err(OpError::NotAllowed)
    );
    for (label, seed, target) in [
        ("phone-own", PHONE, target("user-viewer", Viewer)),
        ("admin-own", ADMIN, target("user-admin", Admin)),
        ("owner-any", OWNER, target("user-admin", Owner)),
    ] {
        let mut state = base();
        change(signed(&mut state, label, seed, target));
    }
    let mut state = base();
    change(local(&mut state, "local-adds", target("local", Admin)));
    assert_eq!(record(&state, ASSISTANT).added_by.origin, LogOrigin::Local);
}

#[test]
fn an_assistant_signs_nothing() {
    let mut state = with_assistant();
    let refused = [
        (
            "adds",
            add(
                UNKNOWN,
                DeviceKind::Browser,
                "user-viewer",
                Some(DeviceRole::Viewer),
            ),
        ),
        (
            "revokes",
            Target::Revoke {
                public: public(PHONE),
            },
        ),
        ("narrows", set_policy(ASSISTANT, narrow())),
        ("renews", renew(ASSISTANT, NOW + 2 * DAY)),
    ];
    for (label, target) in refused {
        assert_eq!(
            signed(&mut state, label, ASSISTANT, target),
            Err(OpError::NotAllowed),
            "{label}"
        );
    }
}

#[test]
fn a_policy_is_narrowed_by_its_user_and_widened_by_an_owner_or_locally() {
    let mut state = with_assistant();
    // Its user's other device may narrow it.
    assert_eq!(
        change(signed(
            &mut state,
            "narrow",
            PHONE,
            set_policy(ASSISTANT, narrow())
        )),
        Change::PolicyChanged {
            public: public(ASSISTANT)
        }
    );
    assert_eq!(
        record(&state, ASSISTANT).policy,
        McpPolicy::from_value(&narrow()).unwrap().to_value()
    );
    // The same policy again changes nothing.
    assert_eq!(
        signed(&mut state, "same", VIEWER, set_policy(ASSISTANT, narrow())),
        Ok(OpOutcome::NoChange)
    );
    // Wider: not by its user, an admin, the recovery key or the relay.
    for (label, seed) in [
        ("viewer-widens", VIEWER),
        ("admin-widens", ADMIN),
        ("recovery-widens", RECOVERY),
    ] {
        assert_eq!(
            signed(&mut state, label, seed, set_policy(ASSISTANT, wide())),
            Err(OpError::NotAllowed),
            "{label}"
        );
    }
    assert_eq!(
        relay(&mut state, "relay-widens", set_policy(ASSISTANT, wide())),
        Err(OpError::NotAllowed)
    );
    // An admin may not narrow another user's assistant either.
    let narrower = policy(&["camera.list"], false, Some(&["front"]));
    assert_eq!(
        signed(
            &mut state,
            "admin-narrows",
            ADMIN,
            set_policy(ASSISTANT, narrower)
        ),
        Err(OpError::NotAllowed)
    );
    change(signed(
        &mut state,
        "owner-widens",
        OWNER,
        set_policy(ASSISTANT, wide()),
    ));
    change(local(
        &mut state,
        "local-narrows",
        set_policy(ASSISTANT, narrow()),
    ));
    change(local(
        &mut state,
        "local-widens",
        set_policy(ASSISTANT, wide()),
    ));
    // Only assistants have a policy, and only a valid one.
    assert_eq!(
        local(&mut state, "browser", set_policy(VIEWER, narrow())),
        Err(OpError::InvalidTarget)
    );
    assert_eq!(
        local(&mut state, "unknown", set_policy(UNKNOWN, narrow())),
        Err(OpError::UnknownDevice)
    );
    assert_eq!(
        local(
            &mut state,
            "invalid",
            set_policy(ASSISTANT, json!({"v": 1}))
        ),
        Err(OpError::Policy)
    );
    change(local(
        &mut state,
        "revoke",
        Target::Revoke {
            public: public(ASSISTANT),
        },
    ));
    assert_eq!(
        local(&mut state, "revoked", set_policy(ASSISTANT, narrow())),
        Err(OpError::Tombstoned)
    );
}

#[test]
fn a_wider_policy_from_a_device_is_a_grant_with_a_time_limit() {
    let mut state = with_assistant();
    change(local(&mut state, "narrow", set_policy(ASSISTANT, narrow())));
    // Issued more than a day ahead of the recorder's clock.
    let ahead = op_at(
        "owner-widens-ahead",
        device(OWNER),
        set_policy(ASSISTANT, wide()),
        NOW + 2 * DAY,
    )
    .sign(&key(OWNER))
    .unwrap();
    assert_eq!(state.apply_signed_op(&ahead, NOW), Err(OpError::FutureIat));
}

#[test]
fn an_assistant_is_renewed_by_its_approvers_user_only() {
    let mut state = with_assistant();
    let to = NOW + 20 * DAY;
    assert_eq!(
        change(signed(&mut state, "renew", PHONE, renew(ASSISTANT, to))),
        Change::Renewed {
            public: public(ASSISTANT),
            from: Some(NOW + DAY),
            to
        }
    );
    assert_eq!(record(&state, ASSISTANT).expires_at, Some(to));
    assert_eq!(
        signed(&mut state, "again", VIEWER, renew(ASSISTANT, to)),
        Ok(OpOutcome::NoChange)
    );
    // Not by another user, even an owner; never locally or by the relay.
    for (label, seed) in [
        ("owner-renews", OWNER),
        ("admin-renews", ADMIN),
        ("recovery-renews", RECOVERY),
    ] {
        assert_eq!(
            signed(&mut state, label, seed, renew(ASSISTANT, to + DAY)),
            Err(OpError::NotAllowed),
            "{label}"
        );
    }
    assert_eq!(
        local(&mut state, "local-renews", renew(ASSISTANT, to + DAY)),
        Err(OpError::NotAllowed)
    );
    assert_eq!(
        relay(&mut state, "relay-renews", renew(ASSISTANT, to + DAY)),
        Err(OpError::NotAllowed)
    );
    assert_eq!(
        signed(&mut state, "browser", VIEWER, renew(PHONE, to)),
        Err(OpError::InvalidTarget)
    );
    // At most 30 days ahead, and after now.
    assert_eq!(
        signed(
            &mut state,
            "too-far",
            VIEWER,
            renew(ASSISTANT, NOW + MAX_ASSISTANT_LIFETIME_SECS + 1)
        ),
        Err(OpError::Expiry)
    );
    assert_eq!(
        signed(&mut state, "past", VIEWER, renew(ASSISTANT, NOW)),
        Err(OpError::Expiry)
    );
}

#[test]
fn a_renewal_stays_within_the_grace_and_the_total() {
    let mut state = base();
    // Expired 8 days ago: too late.
    insert(&mut state, NOW - 20 * DAY, NOW - RENEW_GRACE_SECS - DAY);
    assert_eq!(
        signed(
            &mut state,
            "late",
            VIEWER,
            renew(OTHER_ASSISTANT, NOW + DAY)
        ),
        Err(OpError::TooLate)
    );
    // Expired 6 days ago: renewed.
    let mut state = base();
    insert(&mut state, NOW - 20 * DAY, NOW - RENEW_GRACE_SECS + DAY);
    change(signed(
        &mut state,
        "in-grace",
        VIEWER,
        renew(OTHER_ASSISTANT, NOW + DAY),
    ));
    // First added 175 days ago: at most 5 more days.
    let mut state = base();
    let first = NOW - 175 * DAY;
    insert(&mut state, first, NOW + DAY);
    let last = first + MAX_ASSISTANT_TOTAL_SECS;
    assert_eq!(
        signed(
            &mut state,
            "past-total",
            VIEWER,
            renew(OTHER_ASSISTANT, last + 1)
        ),
        Err(OpError::Expiry)
    );
    change(signed(
        &mut state,
        "to-total",
        VIEWER,
        renew(OTHER_ASSISTANT, last),
    ));
}

#[test]
fn an_expired_assistant_stays_listed_and_can_be_revoked() {
    let mut state = base();
    insert(&mut state, NOW - 20 * DAY, NOW - DAY);
    assert!(state
        .lookup_active_device(&public(OTHER_ASSISTANT), NOW)
        .is_none());
    assert!(state
        .lookup_listed_device(&public(OTHER_ASSISTANT))
        .is_some());
    change(relay(
        &mut state,
        "relay-revokes",
        Target::Revoke {
            public: public(OTHER_ASSISTANT),
        },
    ));
}

#[test]
fn only_set_backup_key_is_reserved() {
    let mut state = base();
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
}

/// A second owner (`user-second`), who approves an admin assistant for
/// another user, and later an assistant of its own.
const SECOND_OWNER: u8 = 41;
const OWN_ASSISTANT: u8 = 42;

#[test]
fn a_viewer_cannot_renew_an_admin_assistant_it_approved() {
    use DeviceRole::{Admin, Owner, Viewer};
    let mut state = base();
    change(signed(
        &mut state,
        "second-owner",
        OWNER,
        add(
            SECOND_OWNER,
            DeviceKind::Browser,
            "user-second",
            Some(Owner),
        ),
    ));
    let target = assistant(OTHER_ASSISTANT, "user-viewer", Admin, wide(), NOW + DAY);
    change(signed(&mut state, "approve", SECOND_OWNER, target));
    // As an owner it renews the admin assistant it approved.
    change(signed(
        &mut state,
        "renew-as-owner",
        SECOND_OWNER,
        renew(OTHER_ASSISTANT, NOW + 2 * DAY),
    ));
    // Lowered to viewer, its browser may no longer keep it going.
    change(signed(
        &mut state,
        "lower",
        OWNER,
        Target::SetRole {
            public: public(SECOND_OWNER),
            role: Viewer,
        },
    ));
    let refused = signed(
        &mut state,
        "renew-as-viewer",
        SECOND_OWNER,
        renew(OTHER_ASSISTANT, NOW + 3 * DAY),
    );
    assert_eq!(refused, Err(OpError::NotAllowed));
    assert_eq!(refused.unwrap_err().code(), "not_allowed");
    assert_eq!(
        record(&state, OTHER_ASSISTANT).expires_at,
        Some(NOW + 2 * DAY)
    );
    // An assistant at its own role (viewer) it still renews.
    let own = assistant(OWN_ASSISTANT, "user-second", Viewer, narrow(), NOW + DAY);
    change(signed(&mut state, "own-assistant", SECOND_OWNER, own));
    change(signed(
        &mut state,
        "renew-own-assistant",
        SECOND_OWNER,
        renew(OWN_ASSISTANT, NOW + 2 * DAY),
    ));
}

#[test]
fn a_renewal_admitted_before_the_signer_was_lowered_still_rebuilds() {
    use super::log::{DeviceLog, LogEntry};
    use DeviceRole::{Admin, Owner, Viewer};
    let mut log = DeviceLog::new(NODE, &ik_pub(), TENANT, LIST).unwrap();
    let mut entries: Vec<LogEntry> = Vec::new();
    let pair = op_at(
        "pair-owner",
        OpSigner::Local,
        add(OWNER, DeviceKind::Browser, "user-owner", Some(Owner)),
        NOW - 500,
    );
    entries.push(
        log.apply_local(&pair.to_text(), NOW - 500)
            .unwrap()
            .entry()
            .unwrap(),
    );
    let steps = [
        (
            "add-admin",
            OWNER,
            add(ADMIN, DeviceKind::Browser, "user-admin", Some(Admin)),
            NOW - 400,
        ),
        (
            "admin-adds-assistant",
            ADMIN,
            assistant(ASSISTANT, "user-admin", Admin, wide(), NOW + DAY),
            NOW - 300,
        ),
        (
            "admin-renews",
            ADMIN,
            renew(ASSISTANT, NOW + 2 * DAY),
            NOW - 200,
        ),
        (
            "admin-lowered",
            OWNER,
            Target::SetRole {
                public: public(ADMIN),
                role: Viewer,
            },
            NOW - 100,
        ),
    ];
    for (label, seed, target, at) in steps {
        let signed = op_at(label, device(seed), target, at)
            .sign(&key(seed))
            .unwrap();
        entries.push(log.apply_signed(&signed, at).unwrap().entry().unwrap());
    }
    // Now a viewer, the same browser can no longer renew it.
    let late = op_at(
        "viewer-renews",
        device(ADMIN),
        renew(ASSISTANT, NOW + 3 * DAY),
        NOW,
    )
    .sign(&key(ADMIN))
    .unwrap();
    assert!(log.apply_signed(&late, NOW).is_err());
    // The stored renewal was checked against the role the list gave its
    // signer then: the log rebuilds to the same list.
    let rebuilt = DeviceLog::rebuild(NODE, &ik_pub(), TENANT, LIST, &entries).unwrap();
    assert_eq!(rebuilt.head(), log.head());
    let renewed = rebuilt
        .state()
        .lookup_listed_device(&public(ASSISTANT))
        .unwrap();
    assert_eq!(renewed.expires_at, Some(NOW + 2 * DAY));
    assert_eq!(
        rebuilt
            .state()
            .lookup_listed_device(&public(ADMIN))
            .unwrap()
            .role,
        Some(Viewer)
    );
}

/// Policies only today's admission refuses: a method no longer (or not
/// yet) offered, a camera id outside today's rule, more cameras than
/// today's cap.
fn beyond_admission() -> [Value; 3] {
    let many: Vec<String> = (0..=crate::cloud::mcp_policy::MAX_POLICY_CAMERAS)
        .map(|n| format!("cam-{n}"))
        .collect();
    [
        policy(
            &["camera.list", "events.list", "camera.retired"],
            true,
            None,
        ),
        policy(
            &["camera.list", "events.list"],
            false,
            Some(&["front door", "x.y"]),
        ),
        json!({"v": 1, "methods": ["camera.list"], "allow_pictures": false, "camera_ids": many}),
    ]
}

#[test]
fn a_stored_policy_beyond_todays_admission_rules_still_rebuilds() {
    use DeviceRole::Viewer;
    for (n, stored) in beyond_admission().into_iter().enumerate() {
        let parsed = McpPolicy::from_stored_v1(&stored).unwrap();
        // Admission refuses the add.
        let add = assistant(ASSISTANT, "user-viewer", Viewer, stored.clone(), NOW + DAY);
        let added = op_at(&format!("add-{n}"), device(VIEWER), add, NOW - 300)
            .sign(&key(VIEWER))
            .unwrap();
        assert_eq!(
            base().apply_signed_op(&added, NOW - 300),
            Err(OpError::Policy),
            "{stored}"
        );
        // Rebuilding a log that holds it accepts it, stored as admission
        // stores a policy (sorted sets).
        let mut state = base();
        change(state.replay_op(LogOrigin::Device, &added.o, &added.sig, NOW - 300));
        assert_eq!(record(&state, ASSISTANT).policy, parsed.to_stored_v1());
        // A narrower one from the viewer's own browser, also beyond
        // today's rules: refused on admission, rebuilt on replay.
        let mut narrower = parsed.clone();
        narrower.allow_pictures = false;
        if let Some(first) = narrower.methods.iter().next().cloned() {
            narrower.methods.remove(&first);
        }
        let narrowed = op_at(
            &format!("narrow-{n}"),
            device(PHONE),
            set_policy(ASSISTANT, narrower.to_stored_v1()),
            NOW - 200,
        )
        .sign(&key(PHONE))
        .unwrap();
        let mut admitted = state.clone();
        assert_eq!(
            admitted.apply_signed_op(&narrowed, NOW - 200),
            Err(OpError::Policy)
        );
        change(state.replay_op(LogOrigin::Device, &narrowed.o, &narrowed.sig, NOW - 200));
        assert_eq!(record(&state, ASSISTANT).policy, narrower.to_stored_v1());
        // Wider again from the same browser: refused on replay too, by the
        // frozen comparison.
        let widened = op_at(
            &format!("widen-{n}"),
            device(PHONE),
            set_policy(ASSISTANT, stored.clone()),
            NOW - 100,
        )
        .sign(&key(PHONE))
        .unwrap();
        assert_eq!(
            state.replay_op(LogOrigin::Device, &widened.o, &widened.sig, NOW - 100),
            Err(OpError::NotAllowed)
        );
    }
    // The shape is still checked on replay.
    let mut state = base();
    let malformed = assistant(
        ASSISTANT,
        "user-viewer",
        Viewer,
        json!({"v": 1, "methods": "camera.list", "allow_pictures": false, "camera_ids": null}),
        NOW + DAY,
    );
    let added = op_at("malformed", device(VIEWER), malformed, NOW - 300)
        .sign(&key(VIEWER))
        .unwrap();
    assert_eq!(
        state.replay_op(LogOrigin::Device, &added.o, &added.sig, NOW - 300),
        Err(OpError::Policy)
    );
}
