//! Device-list operations kept by the cloud for an offline recorder: the
//! pull and results exchange, the rules each operation is applied under,
//! and what the recorder does around them (audit, head statement, resets,
//! a list it cannot use).

use super::*;
use std::collections::VecDeque;

use device_trust::{DeviceKind, DeviceRole, ListId, OpSigner, PulledOps, SignedOp, Target};

const DEVICE_OP_FIXTURE: &str = include_str!("fixtures/device-op-v1.json");
/// Another user of the organisation.
const OTHER_USER: &str = "5d0c7a3e-1f2b-4c6d-8e9f-0a1b2c3d4e5f";
/// The organisation's recovery key belongs to this user id.
const RECOVERY_USER: &str = "organisation-recovery";

type Batches = StdArc<StdMutex<VecDeque<(u16, Value)>>>;

/// A cloud whose queue hands out what the test puts in `batches`, one
/// answer per pull (an empty batch when there is none), and takes every
/// result. Anything else is unknown here (404).
fn serve_queue() -> (String, SeenRequests, Batches) {
    let batches: Batches = StdArc::new(StdMutex::new(VecDeque::new()));
    let queue = StdArc::clone(&batches);
    let (endpoint, seen) = serve_routes(move |path, _| {
        if path.ends_with("/device-operations/pull") {
            return queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| (200, json!({"signed": [], "relay": []})));
        }
        if path.ends_with("/device-operations/results") {
            return (204, Value::Null);
        }
        (404, json!({}))
    });
    (endpoint, seen, batches)
}

fn hand_out(batches: &Batches, signed: &[SignedOp], relay: &[String]) {
    let signed: Vec<Value> = signed.iter().map(SignedOp::to_json).collect();
    let relay: Vec<Value> = relay.iter().map(|o| json!({ "o": o })).collect();
    batches
        .lock()
        .unwrap()
        .push_back((200, json!({"signed": signed, "relay": relay})));
}

/// A linked node talking to `endpoint`, its device list in a database the
/// test holds.
fn queue_node(
    name: &str,
    endpoint: &str,
    audit: Option<StdArc<crate::audit::AuditLog>>,
) -> (CloudNode, PathBuf, SharedDb) {
    let dir = temp_dir(name);
    let mut node = CloudNode::open(dir.clone()).unwrap();
    let db = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    node.attach_devices(StdArc::clone(&db), audit).unwrap();
    node.install_linked_for_test(endpoint, TENANT, NODE, 3)
        .unwrap();
    (node, dir, db)
}

fn current_list(node: &CloudNode) -> ListId {
    node.with_devices(|devices, _, _, _| *devices.log().unwrap().list_id())
        .unwrap()
}

fn list_seq(node: &CloudNode) -> u64 {
    node.with_devices(|devices, _, _, _| devices.log().unwrap().seq())
        .unwrap()
}

fn record_of(node: &CloudNode, key: &SigningKey) -> Option<device_trust::DeviceRecord> {
    node.with_devices(|devices, _, now, _| {
        devices
            .log()
            .unwrap()
            .state()
            .lookup_active_device(&public_of(key), now)
            .cloned()
    })
    .unwrap()
}

fn role_of(node: &CloudNode, key: &SigningKey) -> Option<DeviceRole> {
    record_of(node, key).and_then(|record| record.role)
}

fn operation(
    node: &CloudNode,
    list: ListId,
    op_id: u8,
    iat: u64,
    exp: u64,
    signer: OpSigner,
    target: Target,
) -> device_trust::Operation {
    device_trust::Operation {
        op_id: [op_id; 16],
        node: NODE.into(),
        node_key: device_trust::ops::node_key(&identity_public(node)),
        tenant: TENANT.into(),
        list,
        iat,
        exp,
        signer,
        target,
    }
}

/// An operation for `list` signed by `signer`, valid for ten minutes (the
/// portal's online grants) unless `exp` says otherwise.
fn signed_for(
    node: &CloudNode,
    signer: &SigningKey,
    list: ListId,
    op_id: u8,
    target: Target,
) -> SignedOp {
    let now = system_secs();
    operation(
        node,
        list,
        op_id,
        now - 60,
        now + 600,
        OpSigner::Device(public_of(signer)),
        target,
    )
    .sign(signer)
    .unwrap()
}

/// The relay's own operation for `list`, as the portal writes it: valid
/// for 30 days "for the format only" (a removal never expires).
fn relay_for(node: &CloudNode, list: ListId, op_id: u8, iat: u64, target: Target) -> String {
    operation(
        node,
        list,
        op_id,
        iat,
        iat + 30 * DAY_SECS,
        OpSigner::Relay,
        target,
    )
    .to_text()
}

fn add(public: [u8; 32], kind: DeviceKind, user: &str, role: Option<DeviceRole>) -> Target {
    Target::Add(device_trust::AddTarget {
        public,
        kind,
        user_id: user.into(),
        role,
        label: format!("{kind} of {user}"),
        policy: Value::Null,
        expires_at: None,
    })
}

fn revoke(key: &SigningKey) -> Target {
    Target::Revoke {
        public: public_of(key),
    }
}

fn set_role(key: &SigningKey, role: DeviceRole) -> Target {
    Target::SetRole {
        public: public_of(key),
        role,
    }
}

/// Whether `notify` holds a wake-up (taking it).
async fn woken(notify: &tokio::sync::Notify) -> bool {
    tokio::time::timeout(Duration::ZERO, notify.notified())
        .await
        .is_ok()
}

fn b64_id(op_id: u8) -> String {
    device_trust::wire::b64(&[op_id; 16])
}

/// The bodies the cloud received at paths ending in `suffix`.
fn bodies(seen: &SeenRequests, suffix: &str) -> Vec<Value> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.ends_with(suffix))
        .map(|(_, body)| body.clone())
        .collect()
}

/// Every result reported, in order: `(op_id, result)`.
fn reported(seen: &SeenRequests) -> Vec<(Value, String)> {
    bodies(seen, "/device-operations/results")
        .iter()
        .flat_map(|body| body["results"].as_array().unwrap().clone())
        .map(|item| {
            (
                item["op_id"].clone(),
                item["result"].as_str().unwrap().into(),
            )
        })
        .collect()
}

fn answer(op_id: u8, result: &str) -> (Value, String) {
    (json!(b64_id(op_id)), result.to_owned())
}

/// A body is exactly the portal's signed node proof plus `fields`, signed
/// by the recorder's identity key over everything but the signature.
fn assert_node_proof(node: &CloudNode, body: &Value, fields: &[&str]) {
    let mut keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected = vec![
        "audience",
        "auth_epoch",
        "challenge",
        "expires_at",
        "issued_at",
        "node_id",
        "protocol_version",
        "signature",
        "tenant_id",
    ];
    expected.extend_from_slice(fields);
    expected.sort_unstable();
    assert_eq!(keys, expected, "{body}");
    assert_eq!(body["protocol_version"], 1);
    assert_eq!(body["audience"], NODE_AUDIENCE);
    assert_eq!(
        (&body["tenant_id"], &body["node_id"]),
        (&json!(TENANT), &json!(NODE))
    );
    assert_eq!(body["auth_epoch"], 3);
    assert_eq!(body["challenge"], "routes-challenge-00000001");
    let public = URL_SAFE_NO_PAD.encode(identity_public(node));
    assert!(verify_signed(
        &public,
        body["signature"].as_str().unwrap(),
        &without_signature(body)
    ));
}

/// Operations signed by approved devices while the recorder was offline
/// are pulled for its current list, applied in order exactly as
/// `devices.apply` would, and each answered with its own outcome; the
/// requests are the portal's signed node proofs, byte for byte.
#[tokio::test]
async fn queued_signed_operations_are_pulled_applied_and_answered() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-signed", &endpoint, None);
    let owner = browser_key(110);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let viewer = browser_key(111);
    let never = browser_key(112);
    let list = current_list(&node);
    let now = system_secs();
    let mut tampered = signed_for(&node, &owner, list, 6, revoke(&viewer));
    tampered.sig[0] ^= 1;
    let elsewhere = {
        let mut op = operation(
            &node,
            list,
            7,
            now - 60,
            now + 600,
            OpSigner::Device(public_of(&owner)),
            revoke(&viewer),
        );
        op.tenant = "another-organisation".into();
        op.sign(&owner).unwrap()
    };
    let expired = operation(
        &node,
        list,
        8,
        now - 7200,
        now - 60,
        OpSigner::Device(public_of(&owner)),
        add(
            public_of(&never),
            DeviceKind::Browser,
            OTHER_USER,
            Some(DeviceRole::Viewer),
        ),
    )
    .sign(&owner)
    .unwrap();
    let signed = [
        signed_for(
            &node,
            &owner,
            list,
            1,
            add(
                public_of(&viewer),
                DeviceKind::Phone,
                OTHER_USER,
                Some(DeviceRole::Viewer),
            ),
        ),
        // Already approved.
        signed_for(
            &node,
            &owner,
            list,
            2,
            add(
                public_of(&viewer),
                DeviceKind::Phone,
                OTHER_USER,
                Some(DeviceRole::Admin),
            ),
        ),
        // The role it has.
        signed_for(
            &node,
            &owner,
            list,
            3,
            set_role(&viewer, DeviceRole::Viewer),
        ),
        // A key never on the list is kept out for good.
        signed_for(&node, &owner, list, 4, revoke(&never)),
        // Signed by a key that is not approved.
        signed_for(&node, &never, list, 5, revoke(&viewer)),
        tampered,
        elsewhere,
        expired,
    ];
    // An item whose `o` cannot be read is answered without an `op_id`; one
    // whose signature cannot be read, with the `op_id` its `o` names.
    batches.lock().unwrap().push_back((
        200,
        json!({
            "signed": signed.iter().map(SignedOp::to_json)
                .chain([
                    json!({"o": "not an operation", "sig": device_trust::wire::b64(&[0; 64])}),
                    json!({"o": signed[0].o.replace(&b64_id(1), &b64_id(9)), "sig": "short"}),
                ])
                .collect::<Vec<_>>(),
            "relay": [],
            "later": "a newer portal's extra key is ignored"
        }),
    ));
    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!(
        (pass.pulls, pass.received, pass.reported, pass.held),
        (1, 10, 10, 0)
    );
    assert!(pass.changed && !pass.more);
    assert_eq!(
        reported(&seen),
        [
            answer(1, "accept"),
            answer(2, "already_active"),
            answer(3, "no_change"),
            answer(4, "accept"),
            answer(5, "signer_not_approved"),
            answer(6, "bad_signature"),
            answer(7, "wrong_tenant"),
            answer(8, "expired"),
            (Value::Null, "malformed".to_owned()),
            answer(9, "malformed"),
        ]
    );
    assert_eq!(role_of(&node, &viewer), Some(DeviceRole::Viewer));
    assert_eq!(record_of(&node, &viewer).unwrap().kind, DeviceKind::Phone);
    assert!(node
        .with_devices(|devices, _, _, _| devices
            .log()
            .unwrap()
            .state()
            .is_tombstoned(&public_of(&never)))
        .unwrap());
    assert_eq!(list_seq(&node), 3, "the pairing and two changes");

    let pulls = bodies(&seen, "/device-operations/pull");
    assert_eq!(
        pulls.len(),
        1,
        "a batch that was not full is not pulled again"
    );
    assert_node_proof(&node, &pulls[0], &["list", "device_trust"]);
    assert_eq!(pulls[0]["list"], device_trust::wire::b64(&list));
    assert_eq!(pulls[0]["list"].as_str().unwrap().len(), 22);
    let results = bodies(&seen, "/device-operations/results");
    assert_eq!(results.len(), 1);
    assert_node_proof(&node, &results[0], &["results", "device_trust"]);
    for item in results[0]["results"].as_array().unwrap() {
        assert_eq!(
            item.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["op_id", "result"]
        );
        assert!(device_trust::queue::is_result_code(
            item["result"].as_str().unwrap()
        ));
        assert!(item["op_id"].is_null() || item["op_id"].as_str().unwrap().len() == 22);
    }
    fs::remove_dir_all(dir).unwrap();
}

/// The relay's own operations may only take rights away: remove a browser
/// or phone, remove a user's devices, lower a role. Adding, raising and
/// anything about the recovery key are refused and answered so; a removal
/// written long ago still applies.
#[tokio::test]
async fn queued_relay_operations_only_take_rights_away() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-relay", &endpoint, None);
    let owner = browser_key(120);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let admin = browser_key(121);
    let phone = browser_key(122);
    let other = browser_key(123);
    let other_phone = browser_key(124);
    let recovery = browser_key(125);
    let stranger = browser_key(126);
    let list = current_list(&node);
    let setup = [
        add(
            public_of(&admin),
            DeviceKind::Browser,
            BROWSER_USER,
            Some(DeviceRole::Admin),
        ),
        add(
            public_of(&phone),
            DeviceKind::Phone,
            BROWSER_USER,
            Some(DeviceRole::Viewer),
        ),
        add(
            public_of(&other),
            DeviceKind::Browser,
            OTHER_USER,
            Some(DeviceRole::Admin),
        ),
        add(
            public_of(&other_phone),
            DeviceKind::Phone,
            OTHER_USER,
            Some(DeviceRole::Viewer),
        ),
        add(public_of(&recovery), DeviceKind::Recovery, OTHER_USER, None),
    ];
    let setup: Vec<SignedOp> = setup
        .into_iter()
        .enumerate()
        .map(|(n, target)| signed_for(&node, &owner, list, 20 + n as u8, target))
        .collect();
    hand_out(&batches, &setup, &[]);
    node.sync_device_operations().await.unwrap();
    assert_eq!(list_seq(&node), 6);

    let long_ago = system_secs() - 90 * DAY_SECS;
    let iat = system_secs();
    let relay = [
        // Allowed: a removal written 90 days ago (its `exp` long past).
        relay_for(&node, list, 31, long_ago, revoke(&phone)),
        relay_for(&node, list, 32, iat, set_role(&admin, DeviceRole::Viewer)),
        relay_for(
            &node,
            list,
            33,
            iat,
            Target::RevokeUser {
                user_id: OTHER_USER.into(),
            },
        ),
        relay_for(&node, list, 34, iat, set_role(&owner, DeviceRole::Admin)),
        // Refused: never add, raise, touch the recovery key or a key that
        // is not on the list.
        relay_for(
            &node,
            list,
            35,
            iat,
            add(
                public_of(&stranger),
                DeviceKind::Browser,
                BROWSER_USER,
                Some(DeviceRole::Viewer),
            ),
        ),
        relay_for(&node, list, 36, iat, set_role(&admin, DeviceRole::Owner)),
        relay_for(&node, list, 37, iat, revoke(&recovery)),
        relay_for(&node, list, 38, iat, revoke(&stranger)),
        // Already removed; the role it has.
        relay_for(&node, list, 39, iat, revoke(&phone)),
        relay_for(&node, list, 40, iat, set_role(&admin, DeviceRole::Viewer)),
        // Reserved, and a signed operation passed off as the relay's.
        relay_for(
            &node,
            list,
            41,
            iat,
            Target::SetBackupKey {
                x25519_pub: [9; 32],
                key_fp: "AAAAA-BBBBB-CCCCC-DDDDD".into(),
            },
        ),
        signed_for(&node, &owner, list, 42, revoke(&admin)).o,
    ];
    hand_out(&batches, &[], &relay);
    let pass = node.sync_device_operations().await.unwrap();
    assert!(pass.changed);
    let answers = reported(&seen);
    assert_eq!(
        answers[answers.len() - relay.len()..],
        [
            answer(31, "accept"),
            answer(32, "accept"),
            answer(33, "accept"),
            answer(34, "accept"),
            answer(35, "not_allowed"),
            answer(36, "not_allowed"),
            answer(37, "not_allowed"),
            answer(38, "unknown_device"),
            answer(39, "no_change"),
            // The relay only ever sets a strictly lower role.
            answer(40, "not_allowed"),
            answer(41, "reserved"),
            answer(42, "wrong_origin"),
        ]
    );
    assert_eq!(role_of(&node, &owner), Some(DeviceRole::Admin));
    assert_eq!(role_of(&node, &admin), Some(DeviceRole::Viewer));
    assert!(record_of(&node, &phone).is_none());
    assert!(record_of(&node, &other).is_none());
    assert!(record_of(&node, &other_phone).is_none());
    assert!(record_of(&node, &stranger).is_none());
    let kept = record_of(&node, &recovery).expect("the recovery key stays");
    assert_eq!(kept.kind, DeviceKind::Recovery);
    fs::remove_dir_all(dir).unwrap();
}

/// The organisation's recovery key, approved through the queue, signs
/// additions and removals that reach the recorder through it too; the
/// backup key operation is not taken yet.
#[tokio::test]
async fn recovery_key_operations_arrive_through_the_queue() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-recovery", &endpoint, None);
    let owner = browser_key(130);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let recovery = browser_key(131);
    let rescued = browser_key(132);
    let list = current_list(&node);
    hand_out(
        &batches,
        &[signed_for(
            &node,
            &owner,
            list,
            50,
            add(
                public_of(&recovery),
                DeviceKind::Recovery,
                RECOVERY_USER,
                None,
            ),
        )],
        &[],
    );
    node.sync_device_operations().await.unwrap();
    hand_out(
        &batches,
        &[
            signed_for(
                &node,
                &recovery,
                list,
                51,
                add(
                    public_of(&rescued),
                    DeviceKind::Browser,
                    OTHER_USER,
                    Some(DeviceRole::Owner),
                ),
            ),
            signed_for(&node, &recovery, list, 52, revoke(&owner)),
            signed_for(
                &node,
                &recovery,
                list,
                53,
                Target::SetBackupKey {
                    x25519_pub: [9; 32],
                    key_fp: "AAAAA-BBBBB-CCCCC-DDDDD".into(),
                },
            ),
            // A recovery key has no role to raise or lower.
            signed_for(
                &node,
                &rescued,
                list,
                54,
                set_role(&recovery, DeviceRole::Viewer),
            ),
        ],
        &[],
    );
    node.sync_device_operations().await.unwrap();
    assert_eq!(
        reported(&seen),
        [
            answer(50, "accept"),
            answer(51, "accept"),
            answer(52, "accept"),
            answer(53, "reserved"),
            answer(54, "invalid_target"),
        ]
    );
    let rescued_record = record_of(&node, &rescued).unwrap();
    assert_eq!(rescued_record.role, Some(DeviceRole::Owner));
    assert_eq!(
        rescued_record.added_by.origin,
        device_trust::LogOrigin::Recovery
    );
    assert!(record_of(&node, &owner).is_none());
    fs::remove_dir_all(dir).unwrap();
}

/// An operation the cloud sends again (its answer was lost) changes
/// nothing a second time and is answered `no_change`; another operation
/// that reuses a spent `op_id` is refused as replayed.
#[tokio::test]
async fn an_operation_sent_again_is_applied_once() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, db) = queue_node("queue-again", &endpoint, None);
    let owner = browser_key(140);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let viewer = browser_key(141);
    let list = current_list(&node);
    let grant = signed_for(
        &node,
        &owner,
        list,
        60,
        add(
            public_of(&viewer),
            DeviceKind::Browser,
            OTHER_USER,
            Some(DeviceRole::Admin),
        ),
    );
    let lower = relay_for(
        &node,
        list,
        61,
        system_secs(),
        set_role(&viewer, DeviceRole::Viewer),
    );
    hand_out(
        &batches,
        std::slice::from_ref(&grant),
        std::slice::from_ref(&lower),
    );
    hand_out(
        &batches,
        std::slice::from_ref(&grant),
        std::slice::from_ref(&lower),
    );
    // The same op_id on a different operation.
    let reused = relay_for(&node, list, 60, system_secs(), revoke(&viewer));
    hand_out(&batches, &[], &[reused]);
    for _ in 0..3 {
        node.sync_device_operations().await.unwrap();
    }
    assert_eq!(
        reported(&seen),
        [
            answer(60, "accept"),
            answer(61, "accept"),
            answer(60, "no_change"),
            answer(61, "no_change"),
            answer(60, "replayed_op"),
        ]
    );
    assert_eq!(stored_entries(&db), 3, "the pairing and two changes, once");
    assert_eq!(role_of(&node, &viewer), Some(DeviceRole::Viewer));
    fs::remove_dir_all(dir).unwrap();
}

/// After a local reset the pull names the new list: operations signed for
/// the old one are refused with `wrong_list` and answered, so the cloud
/// stops sending them, and the relay's, written for the new list, apply.
#[tokio::test]
async fn after_a_reset_the_pull_names_the_new_list() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-reset", &endpoint, None);
    let owner = browser_key(150);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let old = current_list(&node);
    let stale = signed_for(
        &node,
        &owner,
        old,
        70,
        add(
            public_of(&browser_key(151)),
            DeviceKind::Browser,
            OTHER_USER,
            Some(DeviceRole::Viewer),
        ),
    );
    let stale_relay = relay_for(
        &node,
        old,
        71,
        system_secs(),
        set_role(&owner, DeviceRole::Viewer),
    );

    let signals = Arc::clone(&node.signals);
    let _ = woken(&signals.device_ops).await;
    reset_list(&node).unwrap();
    let new = current_list(&node);
    assert_ne!(new, old);
    assert!(
        woken(&signals.device_ops).await,
        "a new list takes the operations kept for it at once"
    );
    // The owner pairs again at the recorder.
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let lower = relay_for(
        &node,
        new,
        72,
        system_secs(),
        set_role(&owner, DeviceRole::Admin),
    );
    hand_out(&batches, &[stale], &[stale_relay, lower]);
    node.sync_device_operations().await.unwrap();
    let pulls = bodies(&seen, "/device-operations/pull");
    assert_eq!(pulls[0]["list"], device_trust::wire::b64(&new));
    assert_eq!(
        reported(&seen),
        [
            answer(70, "wrong_list"),
            answer(71, "wrong_list"),
            answer(72, "accept"),
        ]
    );
    assert_eq!(role_of(&node, &owner), Some(DeviceRole::Admin));

    // A batch pulled for a list that was reset before it could be applied
    // is neither applied nor answered: it comes back for the new list.
    let pulled = PulledOps::from_json(&json!({
        "signed": [],
        "relay": [{"o": relay_for(&node, new, 73, system_secs(), revoke(&owner))}],
    }))
    .unwrap();
    reset_list(&node).unwrap();
    let outcome = node
        .with_devices(|devices, link, now, at| devices.apply_queued(link, &new, &pulled, now, at))
        .unwrap();
    assert_eq!((outcome.results.len(), outcome.held), (0, 1));
    fs::remove_dir_all(dir).unwrap();
}

/// A full batch is followed by another pull in the same pass, but never
/// more than the bound, however many the cloud keeps sending.
#[tokio::test]
async fn full_batches_are_drained_within_a_bound() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-drain", &endpoint, None);
    let owner = browser_key(160);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let list = current_list(&node);
    // Removing users without devices: valid, changes nothing.
    let full = |round: u8| -> Vec<String> {
        (0..device_trust::MAX_PULLED_OPS as u8)
            .map(|n| {
                relay_for(
                    &node,
                    list,
                    round * 16 + n,
                    system_secs(),
                    Target::RevokeUser {
                        user_id: format!("gone-{round}-{n}"),
                    },
                )
            })
            .collect()
    };
    for round in 0..10 {
        hand_out(&batches, &[], &full(round));
    }
    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!(pass.pulls, device_ops::MAX_PULLS_PER_PASS);
    assert!(pass.more, "more may wait: the loop comes back soon");
    assert_eq!(pass.reported, device_ops::MAX_PULLS_PER_PASS * 16);
    assert!(reported(&seen)
        .iter()
        .all(|(_, result)| result == "no_change"));

    // A batch that is not full ends the pass.
    batches.lock().unwrap().clear();
    hand_out(&batches, &[], &full(11));
    hand_out(&batches, &[], &full(12)[..3]);
    hand_out(&batches, &[], &full(13));
    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!((pass.pulls, pass.received, pass.more), (2, 19, false));
    fs::remove_dir_all(dir).unwrap();
}

/// A cloud without the queue (404 or 405) or out of reach changes
/// nothing: the error says which, and the link is not marked refused.
#[tokio::test]
async fn a_cloud_without_the_queue_or_out_of_reach_changes_nothing() {
    let (endpoint, _seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-missing", &endpoint, None);
    let owner = browser_key(170);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    for status in [404, 405] {
        batches.lock().unwrap().push_back((status, json!({})));
        let error = node.sync_device_operations().await.unwrap_err();
        assert!(device_ops::is_unsupported(&error), "{status}: {error}");
    }
    // An answer that is not a batch.
    batches
        .lock()
        .unwrap()
        .push_back((200, json!({"signed": "everything"})));
    let error = node.sync_device_operations().await.unwrap_err();
    assert!(!device_ops::is_unsupported(&error));
    assert_eq!(list_seq(&node), 1);
    assert!(node.report().unwrap().cloud_problem.is_none());

    // Nobody listens there.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/", listener.local_addr().unwrap())
    };
    let (offline, offline_dir, _db) = queue_node("queue-offline", &closed, None);
    let error = offline.sync_device_operations().await.unwrap_err();
    assert!(matches!(error, CloudError::Network(_)), "{error}");
    assert!(!device_ops::is_unsupported(&error));
    assert!(offline.report().unwrap().cloud_problem.is_none());
    fs::remove_dir_all(offline_dir).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

/// The loop takes the queue when it starts and whenever the portal wakes
/// the recorder with `config_pull`, and leaves a cloud without the queue
/// alone until its retry, wake-ups or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_loop_pulls_at_start_and_when_the_portal_wakes_it() {
    let missing = StdArc::new(std::sync::atomic::AtomicBool::new(false));
    let gone = StdArc::clone(&missing);
    let (endpoint, seen) = serve_routes(move |path, _| {
        if path.ends_with("/device-operations/pull") {
            if gone.load(std::sync::atomic::Ordering::SeqCst) {
                return (404, json!({}));
            }
            return (200, json!({"signed": [], "relay": []}));
        }
        (404, json!({}))
    });
    let (node, dir, _db) = queue_node("queue-loop", &endpoint, None);
    let pacing = device_ops::Pacing {
        min_gap: Duration::from_millis(50),
        fallback: Duration::from_secs(3600),
        unsupported_retry: Duration::from_secs(3600),
        budget: Duration::from_secs(10),
    };
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(device_ops::run_loop(node.shared(), stopped, pacing));
    let pulls = |seen: &[(String, Value)]| seen_count(seen, "/device-operations/pull");
    until_seen(&seen, |seen| pulls(seen) >= 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(pulls(&seen.lock().unwrap()), 1, "then it waits");

    assert_eq!(
        node.signals.wake(CONFIG_PULL_OPERATION),
        Some(CONFIG_PULL_OPERATION)
    );
    until_seen(&seen, |seen| pulls(seen) >= 2).await;

    missing.store(true, std::sync::atomic::Ordering::SeqCst);
    node.signals.wake(CONFIG_PULL_OPERATION);
    until_seen(&seen, |seen| pulls(seen) >= 3).await;
    for _ in 0..3 {
        node.signals.wake(CONFIG_PULL_OPERATION);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(pulls(&seen.lock().unwrap()), 3, "backs off");
    stop.send(true).unwrap();
    task.await.unwrap();
    fs::remove_dir_all(dir).unwrap();
}

/// The scheduler runs the loop only when asked to (as the recorder does,
/// with the portal's requests), and then takes the queue as it starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scheduler_takes_the_queue_when_asked_to() {
    let (endpoint, seen) = serve_routes(|path, _| {
        if path.ends_with("/device-operations/pull") {
            return (200, json!({"signed": [], "relay": []}));
        }
        (404, json!({}))
    });
    let (node, dir, _db) = queue_node("queue-scheduler", &endpoint, None);
    let pulls = |seen: &[(String, Value)]| seen_count(seen, "/device-operations/pull");
    let scheduler = |node: &CloudNode| {
        CloudScheduler::new(node.shared(), Duration::from_secs(3600), Arc::default())
    };

    let without = scheduler(&node).spawn();
    tokio::time::sleep(Duration::from_millis(500)).await;
    without.shutdown().await;
    assert_eq!(pulls(&seen.lock().unwrap()), 0);

    let with = scheduler(&node).with_device_ops().spawn();
    until_seen(&seen, |seen| pulls(seen) >= 1).await;
    with.shutdown().await;
    fs::remove_dir_all(dir).unwrap();
}

/// A list that went back (or cannot be used) takes nothing from the queue:
/// nothing is pulled, applied or answered, so no operation is reported
/// accepted that was not. A batch that cannot be stored stops at the
/// first change: it and the rest are left for the cloud to send again.
#[tokio::test]
async fn a_list_that_cannot_be_used_takes_nothing_and_answers_nothing() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, db) = queue_node("queue-unusable", &endpoint, None);
    let owner = browser_key(180);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let viewer = browser_key(181);
    let list = current_list(&node);

    // The store refuses every new entry.
    db.lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_device_log BEFORE INSERT ON device_log \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    hand_out(
        &batches,
        &[],
        &[
            relay_for(&node, list, 80, system_secs(), revoke(&viewer)),
            relay_for(&node, list, 81, system_secs(), revoke(&owner)),
            relay_for(&node, list, 82, system_secs(), revoke(&browser_key(183))),
        ],
    );
    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!((pass.reported, pass.held), (1, 2));
    assert_eq!(reported(&seen), [answer(80, "unknown_device")]);
    assert!(record_of(&node, &owner).is_some());
    db.lock()
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_device_log;")
        .unwrap();

    // A database put back without the list the anchor names.
    let restored: SharedDb = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    node.attach_devices(restored, None).unwrap();
    assert_eq!(node.report().unwrap().devices["problem"], "rolled_back");
    hand_out(
        &batches,
        &[],
        &[relay_for(&node, list, 84, system_secs(), revoke(&owner))],
    );
    let before = seen.lock().unwrap().len();
    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!(pass.skipped, Some(devices::ROLLED_BACK));
    assert_eq!((pass.pulls, pass.reported), (0, 0));
    assert_eq!(seen.lock().unwrap().len(), before, "nothing is pulled");
    // Even a batch already pulled is neither applied nor answered.
    let pulled = PulledOps::from_json(&json!({
        "signed": [],
        "relay": [{"o": relay_for(&node, list, 85, system_secs(), revoke(&owner))}],
    }))
    .unwrap();
    let outcome = node
        .with_devices(|devices, link, now, at| devices.apply_queued(link, &list, &pulled, now, at))
        .unwrap();
    assert_eq!(
        outcome,
        devices::QueueOutcome {
            results: Vec::new(),
            held: 1,
            changed: false,
            stopped: true,
        }
    );
    fs::remove_dir_all(dir).unwrap();
}

/// Every change taken from the queue is audited as who made it, marked
/// queued: a device's or the recovery key's as that key's user and device,
/// the relay's as the portal. Refusals and repeats change nothing and are
/// not audited.
#[tokio::test]
async fn queued_changes_are_audited_as_who_made_them() {
    let audit_db: SharedDb = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    let audit = StdArc::new(crate::audit::AuditLog::new(StdArc::clone(&audit_db)));
    let (endpoint, _seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-audit", &endpoint, Some(StdArc::clone(&audit)));
    let owner = browser_key(190);
    let owner_id = device_trust::device_id(&public_of(&owner));
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let recovery = browser_key(191);
    let recovery_id = device_trust::device_id(&public_of(&recovery));
    let viewer = browser_key(192);
    let viewer_id = device_trust::device_id(&public_of(&viewer));
    let list = current_list(&node);
    let grant = signed_for(
        &node,
        &owner,
        list,
        90,
        add(
            public_of(&recovery),
            DeviceKind::Recovery,
            RECOVERY_USER,
            None,
        ),
    );
    hand_out(&batches, std::slice::from_ref(&grant), &[]);
    node.sync_device_operations().await.unwrap();
    hand_out(
        &batches,
        &[
            grant,
            signed_for(
                &node,
                &recovery,
                list,
                91,
                add(
                    public_of(&viewer),
                    DeviceKind::Browser,
                    OTHER_USER,
                    Some(DeviceRole::Admin),
                ),
            ),
        ],
        &[
            relay_for(
                &node,
                list,
                92,
                system_secs(),
                set_role(&viewer, DeviceRole::Viewer),
            ),
            relay_for(&node, list, 93, system_secs(), revoke(&recovery)),
            relay_for(
                &node,
                list,
                94,
                system_secs(),
                Target::RevokeUser {
                    user_id: OTHER_USER.into(),
                },
            ),
        ],
    );
    node.sync_device_operations().await.unwrap();
    audit.flush().await;

    let mut entries = crate::audit::store::list(
        &audit_db.lock().unwrap(),
        &crate::audit::store::Filter {
            limit: 50,
            ..Default::default()
        },
    )
    .unwrap();
    entries.reverse();
    type Seen = (String, String, String, String, Value);
    let seen: Vec<Seen> = entries
        .into_iter()
        .map(|entry| {
            (
                entry.action,
                entry.actor,
                entry.source,
                entry.target,
                serde_json::from_str(&entry.details).unwrap(),
            )
        })
        .collect();
    let seen_after_pairing = &seen[1..];
    let expected: Vec<Seen> = vec![
        (
            "device_added".into(),
            format!("portal:{BROWSER_USER}"),
            format!("cloud:{owner_id}"),
            recovery_id.clone(),
            json!({"by": "device", "queued": true}),
        ),
        (
            "device_added".into(),
            format!("portal:{RECOVERY_USER}"),
            format!("cloud:{recovery_id}"),
            viewer_id.clone(),
            json!({"by": "recovery", "queued": true}),
        ),
        (
            "device_role_changed".into(),
            "portal".into(),
            "cloud".into(),
            viewer_id.clone(),
            json!({"by": "relay", "from": "admin", "to": "viewer", "queued": true}),
        ),
        (
            "device_revoked".into(),
            "portal".into(),
            "cloud".into(),
            viewer_id,
            json!({"by": "relay", "queued": true}),
        ),
    ];
    assert_eq!(seen_after_pairing, expected.as_slice());
    fs::remove_dir_all(dir).unwrap();
}

/// A change taken from the queue wakes the configuration loop, whose next
/// pull carries the new head statement to the portal; a pass that changed
/// nothing does not.
#[tokio::test]
async fn a_change_from_the_queue_sends_the_new_head_with_the_next_pull() {
    let (endpoint, _seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-head", &endpoint, None);
    let owner = browser_key(200);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let list = current_list(&node);
    let signals = Arc::clone(&node.signals);
    let _ = woken(&signals.config).await;
    let before = device_trust_now(&node).head;

    hand_out(
        &batches,
        &[],
        &[relay_for(
            &node,
            list,
            95,
            system_secs(),
            Target::RevokeUser {
                user_id: "nobody".into(),
            },
        )],
    );
    node.sync_device_operations().await.unwrap();
    assert!(!woken(&signals.config).await, "nothing changed");
    assert_eq!(device_trust_now(&node).head.seq, before.seq);

    let viewer = browser_key(201);
    hand_out(
        &batches,
        &[signed_for(
            &node,
            &owner,
            list,
            96,
            add(
                public_of(&viewer),
                DeviceKind::Browser,
                OTHER_USER,
                Some(DeviceRole::Viewer),
            ),
        )],
        &[],
    );
    let pass = node.sync_device_operations().await.unwrap();
    assert!(pass.changed);
    assert!(
        woken(&signals.config).await,
        "the configuration loop pulls again"
    );
    let after = device_trust_now(&node).head;
    assert_eq!(after.seq, before.seq + 1);
    assert_eq!(after.list, before.list);
    assert_ne!(after.head, before.head);
    after.verify(&identity_public(&node), NODE).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

/// The time rules hold for a sealed `devices.apply` as for a queued one: a
/// grant is refused once its `exp` has passed, or when it was made valid
/// for more than 30 days; the portal's short online grant applies; a
/// removal never expires. Unsealed, the relay may only take rights away.
#[test]
fn a_sealed_apply_holds_grants_to_their_time_limits() {
    let (node, dir, _db) = linked_with_db("devices-online-time", None);
    let owner = browser_key(210);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let list = current_list(&node);
    let now = system_secs();
    let keys: Vec<SigningKey> = (211..217).map(browser_key).collect();
    let grant = |op_id: u8, iat: u64, exp: u64, key: &SigningKey| {
        operation(
            &node,
            list,
            op_id,
            iat,
            exp,
            OpSigner::Device(public_of(&owner)),
            add(
                public_of(key),
                DeviceKind::Browser,
                OTHER_USER,
                Some(DeviceRole::Viewer),
            ),
        )
        .sign(&owner)
        .unwrap()
    };
    let by_owner = |op_id: u8, iat: u64, exp: u64, target: Target| {
        operation(
            &node,
            list,
            op_id,
            iat,
            exp,
            OpSigner::Device(public_of(&owner)),
            target,
        )
        .sign(&owner)
        .unwrap()
    };
    let ops = [
        // The portal's online grant: ten minutes.
        grant(1, now, now + 600, &keys[0]),
        // Past its `exp`.
        grant(2, now - 3600, now - 1, &keys[1]),
        // Valid for 30 days and a second.
        grant(3, now - 60, now - 60 + 30 * DAY_SECS + 1, &keys[2]),
        // Valid for exactly 30 days.
        grant(4, now - 60, now - 60 + 30 * DAY_SECS, &keys[3]),
        // `exp` before `iat`.
        grant(5, now, now - 1, &keys[4]),
        // Raising a role is a grant too.
        by_owner(
            6,
            now - 3600,
            now - 1,
            set_role(&keys[0], DeviceRole::Admin),
        ),
        by_owner(7, now, now + 600, set_role(&keys[0], DeviceRole::Admin)),
        // A removal never expires.
        by_owner(
            8,
            now - 90 * DAY_SECS,
            now - 89 * DAY_SECS,
            revoke(&keys[3]),
        ),
    ];
    let p = json!({"ops": ops.iter().map(SignedOp::to_json).collect::<Vec<_>>()});
    let request = browser_request(&node, &owner, "devices.apply", &request_id(210), &p);
    let reply = route_sealed(&node, &request);
    assert_eq!(reply["ok"], true, "{reply:?}");
    let results: Vec<String> = device_trust::ApplyResult::from_json(&reply["result"])
        .unwrap()
        .results
        .into_iter()
        .map(|result| result.result)
        .collect();
    assert_eq!(
        results,
        ["accept", "expired", "lifetime", "accept", "lifetime", "expired", "accept", "accept"]
    );
    assert_eq!(role_of(&node, &keys[0]), Some(DeviceRole::Admin));
    assert!(record_of(&node, &keys[3]).is_none());

    // Unsealed, from the relay.
    let recovery = browser_key(217);
    let added = by_owner(
        9,
        now,
        now + 600,
        add(
            public_of(&recovery),
            DeviceKind::Recovery,
            RECOVERY_USER,
            None,
        ),
    );
    let request = browser_request(
        &node,
        &owner,
        "devices.apply",
        &request_id(211),
        &json!({"ops": [added.to_json()]}),
    );
    assert_eq!(route_sealed(&node, &request)["ok"], true);
    let relay = |op_id: u8, target: Target| relay_for(&node, list, op_id, now, target);
    let ops = [
        relay(
            10,
            add(
                public_of(&keys[5]),
                DeviceKind::Browser,
                OTHER_USER,
                Some(DeviceRole::Viewer),
            ),
        ),
        relay(11, set_role(&keys[0], DeviceRole::Owner)),
        relay(12, revoke(&recovery)),
        relay(13, set_role(&keys[0], DeviceRole::Viewer)),
    ];
    let request = RemoteConfigRequest {
        request_id: request_id(212),
        method: "devices.apply".into(),
        params: json!({"ops": ops.iter().map(|o| json!({"o": o})).collect::<Vec<_>>()}),
        session_id: None,
    };
    let devices::Routed::Done(Ok(answer)) = node.route_portal_request(&request) else {
        panic!("the relay's apply is answered unsealed");
    };
    let results: Vec<String> = device_trust::ApplyResult::from_json(&answer)
        .unwrap()
        .results
        .into_iter()
        .map(|result| result.result)
        .collect();
    assert_eq!(
        results,
        ["not_allowed", "not_allowed", "not_allowed", "accept"]
    );
    assert_eq!(role_of(&node, &keys[0]), Some(DeviceRole::Viewer));
    assert!(record_of(&node, &recovery).is_some());
    fs::remove_dir_all(dir).unwrap();
}

// The shared vectors through the queue.

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap().to_owned()
}

/// The recorder of `device-op-v1.json`: its identity key, and its list with
/// the setup entries stored and anchored, as a recorder that kept them.
fn fixture_recorder(v: &Value) -> (CloudNode, PathBuf, SharedDb, u64) {
    let ik = SigningKey::from_bytes(&[9; 32]);
    let ik_pub = ik.verifying_key().to_bytes();
    assert_eq!(text(v, "ik_public"), device_trust::wire::b64(&ik_pub));
    let (node_id, tenant) = (text(v, "node_id"), text(v, "tenant"));
    let list: ListId = device_trust::wire::unb64_array(&text(v, "list_id")).unwrap();
    let mut log = device_trust::DeviceLog::new(&node_id, &ik_pub, &tenant, list).unwrap();
    let mut entries = Vec::new();
    for setup in v["setup"].as_array().unwrap() {
        let (o, at) = (text(setup, "o"), setup["applied_at"].as_u64().unwrap());
        let outcome = match setup["origin"].as_str().unwrap() {
            "local" => log.apply_local(&o, at),
            "relay" => log.apply_relay(&o, at),
            _ => log.apply_signed(
                &SignedOp {
                    o,
                    sig: device_trust::wire::unb64_array(&text(setup, "sig")).unwrap(),
                },
                at,
            ),
        };
        entries.push(outcome.unwrap().entry().unwrap());
    }
    let db: SharedDb = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "INSERT INTO device_trust_state \
             (node_id, list_id, highest_sealing_gen, highest_time, created_at) \
             VALUES (?1, ?2, 0, 0, 0)",
            rusqlite::params![node_id, list.as_slice()],
        )
        .unwrap();
        for entry in &entries {
            insert_entry(&conn, &node_id, &list, entry);
        }
    }
    let dir = temp_dir("queue-vectors");
    let mut node = CloudNode::open_with_key(dir.clone(), CloudOptions::default(), ik).unwrap();
    node.install_linked_for_test("http://127.0.0.1:9", &tenant, &node_id, 1)
        .unwrap();
    write_fixture_anchor(&dir, &log.anchor());
    node.attach_devices(StdArc::clone(&db), None).unwrap();
    assert_eq!(node.report().unwrap().devices["problem"], Value::Null);
    assert_eq!(list_seq(&node), log.seq());
    (node, dir, db, log.seq())
}

fn insert_entry(
    conn: &rusqlite::Connection,
    node_id: &str,
    list: &ListId,
    entry: &device_trust::LogEntry,
) {
    conn.execute(
        "INSERT INTO device_log (node_id, list_id, seq, origin, o, sig, entry_hash, applied_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            node_id,
            list.as_slice(),
            i64::try_from(entry.seq).unwrap(),
            i64::from(entry.origin.as_u8()),
            entry.o,
            entry.sig,
            entry.entry_hash.as_slice(),
            i64::try_from(entry.applied_at).unwrap(),
        ],
    )
    .unwrap();
}

fn write_fixture_anchor(dir: &std::path::Path, anchor: &device_trust::Anchor) {
    let path = dir.join(devices::ANCHOR_FILE);
    fs::write(&path, device_trust::wire::canonical_text(&anchor.to_json())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// Every device-signed and relay case of `device-op-v1.json` (the
/// signer-by-operation matrix and the named cases: recovery-key changes,
/// the relay's limits, wrong lists, replays, time limits, labels), sent as
/// the cloud's queue sends it, gets the fixture's verdict from the
/// recorder, answered under the operation's own `op_id`.
#[test]
fn the_shared_vectors_get_their_verdicts_through_the_queue() {
    let v: Value = serde_json::from_str(DEVICE_OP_FIXTURE).unwrap();
    let (node, dir, db, setup) = fixture_recorder(&v);
    let list: ListId = device_trust::wire::unb64_array(&text(&v, "list_id")).unwrap();
    let anchor = node
        .with_devices(|devices, _, _, _| devices.log().unwrap().anchor())
        .unwrap();
    let now = v["now"].as_u64().unwrap();
    let mut checked = (0, 0, 0);
    for case in v["matrix"]
        .as_array()
        .unwrap()
        .iter()
        .chain(v["cases"].as_array().unwrap())
    {
        let (name, o, verdict) = (text(case, "name"), text(case, "o"), text(case, "verdict"));
        let answer = match case["origin"].as_str().unwrap() {
            "device" => json!({"signed": [{"o": o, "sig": text(case, "sig")}], "relay": []}),
            "relay" => json!({"signed": [], "relay": [{"o": o}]}),
            // A local admin's operations never come through the cloud.
            _ => continue,
        };
        let pulled = PulledOps::from_json(&answer).unwrap();
        let outcome = node
            .with_devices(|devices, link, _, at| {
                devices.apply_queued(link, &list, &pulled, now, at)
            })
            .unwrap();
        assert_eq!(outcome.held, 0, "{name}");
        assert_eq!(outcome.results.len(), 1, "{name}");
        assert_eq!(outcome.results[0].result, verdict, "{name}");
        assert_eq!(
            outcome.results[0].op_id,
            device_trust::queue::op_id_of(&o),
            "{name}"
        );
        assert!(
            outcome.results[0].op_id.is_some(),
            "{name}: every case names its op_id"
        );
        assert_eq!(outcome.changed, verdict == "accept", "{name}");
        if case["origin"] == "relay" {
            checked.1 += 1;
        } else if name.starts_with("recovery:") {
            checked.2 += 1;
        } else {
            checked.0 += 1;
        }
        if outcome.changed {
            // Back to the setup list for the next case.
            db.lock()
                .unwrap()
                .execute(
                    "DELETE FROM device_log WHERE seq > ?1",
                    [i64::try_from(setup).unwrap()],
                )
                .unwrap();
            write_fixture_anchor(&dir, &anchor);
            node.with_devices(|devices, link, now, at| devices.load(link, now, at))
                .unwrap();
            assert_eq!(list_seq(&node), setup, "{name}");
        }
    }
    let (device, relay, recovery) = checked;
    assert!(device > 100 && relay > 20 && recovery >= 17, "{checked:?}");
    fs::remove_dir_all(dir).unwrap();
}

// The list's signed statement on the queue's requests.

/// The `device_trust` a queue request carried, checked as the portal and
/// browsers check it: exactly `rn`, `sealing` and `head`, both statements
/// signed by the recorder's identity key.
fn stated(node: &CloudNode, body: &Value) -> device_trust::DeviceTrustProof {
    let proof = device_trust::DeviceTrustProof::from_json(&body["device_trust"]).unwrap();
    proof
        .verify(&identity_public(node), NODE, system_secs(), 0)
        .unwrap();
    proof
}

/// The list's `seq` and head hash now.
fn log_head(node: &CloudNode) -> (u64, [u8; 32]) {
    node.with_devices(|devices, _, _, _| {
        let log = devices.log().unwrap();
        (log.seq(), log.head())
    })
    .unwrap()
}

/// The outer signature covers `device_trust`: changing or dropping it
/// breaks the proof.
fn assert_device_trust_signed(node: &CloudNode, body: &Value) {
    let public = URL_SAFE_NO_PAD.encode(identity_public(node));
    let signature = body["signature"].as_str().unwrap();
    assert!(verify_signed(&public, signature, &without_signature(body)));
    let mut changed = body.clone();
    changed["device_trust"]["head"]["seq"] = json!(0);
    assert!(!verify_signed(
        &public,
        signature,
        &without_signature(&changed)
    ));
    let mut dropped = body.clone();
    dropped.as_object_mut().unwrap().remove("device_trust");
    assert!(!verify_signed(
        &public,
        signature,
        &without_signature(&dropped)
    ));
}

/// The pull carries the list's signed statement as it is before the batch,
/// the answers the statement right after it, each inside the signed proof:
/// the portal learns the recorder's head with every exchange, not only with
/// the next configuration pull.
#[tokio::test]
async fn the_pull_and_the_answers_state_the_list_before_and_after_the_batch() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-stated", &endpoint, None);
    let owner = browser_key(220);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let viewer = browser_key(221);
    let list = current_list(&node);
    let before = log_head(&node);
    hand_out(
        &batches,
        &[signed_for(
            &node,
            &owner,
            list,
            100,
            add(
                public_of(&viewer),
                DeviceKind::Browser,
                OTHER_USER,
                Some(DeviceRole::Admin),
            ),
        )],
        &[relay_for(
            &node,
            list,
            101,
            system_secs(),
            set_role(&viewer, DeviceRole::Viewer),
        )],
    );
    let pass = node.sync_device_operations().await.unwrap();
    assert!(pass.changed);
    let after = log_head(&node);
    assert_eq!(after.0, before.0 + 2);
    assert_ne!(after.1, before.1);

    let pulls = bodies(&seen, "/device-operations/pull");
    assert_eq!(pulls.len(), 1);
    assert_node_proof(&node, &pulls[0], &["list", "device_trust"]);
    assert_device_trust_signed(&node, &pulls[0]);
    let head = stated(&node, &pulls[0]).head;
    assert_eq!((head.list, head.seq, head.head), (list, before.0, before.1));
    assert_eq!(pulls[0]["list"], device_trust::wire::b64(&head.list));

    let answers = bodies(&seen, "/device-operations/results");
    assert_eq!(answers.len(), 1);
    assert_node_proof(&node, &answers[0], &["results", "device_trust"]);
    assert_device_trust_signed(&node, &answers[0]);
    let head = stated(&node, &answers[0]).head;
    assert_eq!((head.list, head.seq, head.head), (list, after.0, after.1));
    // The statement the configuration pull carries now names the same head.
    let now = device_trust_now(&node).head;
    assert_eq!((now.list, now.seq, now.head), (list, after.0, after.1));
    fs::remove_dir_all(dir).unwrap();
}

/// `device_trust` is part of what the proof signs when there is one, and
/// left out (not null) when there is none.
#[test]
fn device_trust_is_signed_into_the_body_only_when_there_is_one() {
    let key = SigningKey::from_bytes(&[7; 32]);
    let public = URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes());
    let status = CloudStatus {
        phase: LinkPhase::Linked,
        endpoint: None,
        tenant_id: Some(TENANT.into()),
        node_id: Some(NODE.into()),
        auth_epoch: Some(3),
        last_check_in: None,
    };
    let issued = OffsetDateTime::now_utc();
    let statement = json!({"rn": "r", "sealing": {}, "head": {"seq": 4}});
    let with = device_ops::device_ops_body(
        &key,
        &status,
        "c",
        "list",
        json!("l"),
        Some(statement.clone()),
        issued,
    )
    .unwrap();
    assert_eq!(with["device_trust"], statement);
    assert!(verify_signed(
        &public,
        with["signature"].as_str().unwrap(),
        &without_signature(&with)
    ));
    let without =
        device_ops::device_ops_body(&key, &status, "c", "list", json!("l"), None, issued).unwrap();
    assert!(without.get("device_trust").is_none());
    assert!(verify_signed(
        &public,
        without["signature"].as_str().unwrap(),
        &without_signature(&without)
    ));
}

/// What a cloud keeps of one recorder's queue: enough to notice a list
/// that went back and send its removals again.
#[derive(Default)]
struct KeptQueue {
    /// Batches still to hand out, in order.
    batches: VecDeque<Value>,
    /// Every item handed out, by `op_id`, and whether it was signed.
    handed: std::collections::HashMap<String, (bool, Value)>,
    /// The removals and lowered roles the recorder accepted, in order.
    removals: Vec<(bool, Value)>,
    /// The highest `seq` the recorder stated, per list.
    highest: std::collections::HashMap<String, u64>,
    /// Pulls that stated a lower `seq` than one stated before for the same
    /// list: `(stated, highest)`.
    regressions: Vec<(u64, u64)>,
}

impl KeptQueue {
    /// The list and `seq` a request's `device_trust` states, noting the
    /// highest.
    fn note_head(&mut self, body: &Value) -> Option<(String, u64)> {
        let head = &body["device_trust"]["head"];
        let stated = (head["list"].as_str()?.to_owned(), head["seq"].as_u64()?);
        let highest = self.highest.entry(stated.0.clone()).or_default();
        *highest = (*highest).max(stated.1);
        Some(stated)
    }
}

/// A cloud that hands out [`KeptQueue::batches`], and to a pull stating a
/// lower `seq` for the list than it saw before, the removals and lowered
/// roles it had had accepted, again.
fn serve_kept_queue() -> (String, SeenRequests, StdArc<StdMutex<KeptQueue>>) {
    let kept = StdArc::new(StdMutex::new(KeptQueue::default()));
    let cloud = StdArc::clone(&kept);
    let (endpoint, seen) = serve_routes(move |path, body| {
        let mut cloud = cloud.lock().unwrap();
        if path.ends_with("/device-operations/pull") {
            let highest_before = body["device_trust"]["head"]["list"]
                .as_str()
                .and_then(|list| cloud.highest.get(list).copied());
            let stated = cloud.note_head(body);
            if let (Some((_, seq)), Some(highest)) = (stated, highest_before) {
                if seq < highest {
                    cloud.regressions.push((seq, highest));
                    let kind = |signed: bool| -> Vec<Value> {
                        cloud
                            .removals
                            .iter()
                            .filter(|(is_signed, _)| *is_signed == signed)
                            .map(|(_, item)| item.clone())
                            .collect()
                    };
                    return (200, json!({"signed": kind(true), "relay": kind(false)}));
                }
            }
            let answer = cloud
                .batches
                .pop_front()
                .unwrap_or_else(|| json!({"signed": [], "relay": []}));
            for (signed, key) in [(true, "signed"), (false, "relay")] {
                for item in answer[key].as_array().unwrap() {
                    let o: Value = serde_json::from_str(item["o"].as_str().unwrap()).unwrap();
                    let op_id = o["op_id"].as_str().unwrap().to_owned();
                    cloud.handed.insert(op_id, (signed, item.clone()));
                }
            }
            return (200, answer);
        }
        if path.ends_with("/device-operations/results") {
            cloud.note_head(body);
            for result in body["results"].as_array().unwrap() {
                if result["result"] != "accept" {
                    continue;
                }
                let Some(kept) = result["op_id"]
                    .as_str()
                    .and_then(|op_id| cloud.handed.get(op_id))
                    .cloned()
                else {
                    continue;
                };
                let o: Value = serde_json::from_str(kept.1["o"].as_str().unwrap()).unwrap();
                let removal = matches!(
                    o["op"].as_str(),
                    Some("revoke" | "revoke_user" | "set_role")
                );
                if removal && !cloud.removals.contains(&kept) {
                    cloud.removals.push(kept);
                }
            }
            return (204, Value::Null);
        }
        (404, json!({}))
    });
    (endpoint, seen, kept)
}

/// The device list as a disk image holds it: its rows in the database and
/// `devices.anchor`.
struct ListImage {
    log: Vec<Vec<rusqlite::types::Value>>,
    state: Vec<Vec<rusqlite::types::Value>>,
    anchor: Vec<u8>,
}

fn rows(conn: &rusqlite::Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let mut statement = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|index| row.get(index)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn take_image(db: &SharedDb, dir: &std::path::Path) -> ListImage {
    let conn = db.lock().unwrap();
    ListImage {
        log: rows(&conn, "device_log"),
        state: rows(&conn, "device_trust_state"),
        anchor: fs::read(dir.join(devices::ANCHOR_FILE)).unwrap(),
    }
}

/// Put the database and `devices.anchor` back to `image` together (a
/// restored disk or virtual machine snapshot), and start the list again
/// from them as the recorder does when it starts.
fn put_back(node: &CloudNode, db: &SharedDb, dir: &std::path::Path, image: &ListImage) {
    {
        let conn = db.lock().unwrap();
        conn.execute_batch("DELETE FROM device_log; DELETE FROM device_trust_state;")
            .unwrap();
        for (table, saved) in [
            ("device_log", &image.log),
            ("device_trust_state", &image.state),
        ] {
            for row in saved {
                let marks = vec!["?"; row.len()].join(", ");
                conn.execute(
                    &format!("INSERT INTO {table} VALUES ({marks})"),
                    rusqlite::params_from_iter(row.iter()),
                )
                .unwrap();
            }
        }
    }
    fs::write(dir.join(devices::ANCHOR_FILE), &image.anchor).unwrap();
    node.with_devices(|devices, link, now, at| devices.load(link, now, at))
        .unwrap();
}

/// A recorder whose database and `devices.anchor` were put back together
/// to an earlier `seq` of the same list cannot tell, but its next pull
/// states the lower `seq`: the cloud sends the removals and lowered roles
/// it had had accepted again (signed ones whose `iat` is long past the
/// time limits on grants, and the relay's own), and the recorder applies
/// them as new: accepted, audited, the anchor brought up to date, and the
/// head after them stated with the answers.
#[tokio::test]
async fn after_a_disk_is_put_back_the_portal_sends_its_removals_again_and_they_apply() {
    let audit_db: SharedDb = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    let audit = StdArc::new(crate::audit::AuditLog::new(StdArc::clone(&audit_db)));
    let (endpoint, seen, cloud) = serve_kept_queue();
    let (node, dir, db) = queue_node("queue-put-back", &endpoint, Some(StdArc::clone(&audit)));
    let owner = browser_key(230);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let list = current_list(&node);
    let devices: Vec<SigningKey> = (231..235).map(browser_key).collect();
    let adds: Vec<SignedOp> = devices
        .iter()
        .enumerate()
        .map(|(n, key)| {
            let (kind, user) = match n {
                0 => (DeviceKind::Browser, OTHER_USER),
                1 => (DeviceKind::Phone, OTHER_USER),
                2 => (DeviceKind::Browser, BROWSER_USER),
                _ => (DeviceKind::Phone, BROWSER_USER),
            };
            signed_for(
                &node,
                &owner,
                list,
                110 + n as u8,
                add(public_of(key), kind, user, Some(DeviceRole::Admin)),
            )
        })
        .collect();
    let batch = |signed: &[SignedOp], relay: &[String]| {
        json!({
            "signed": signed.iter().map(SignedOp::to_json).collect::<Vec<_>>(),
            "relay": relay.iter().map(|o| json!({ "o": o })).collect::<Vec<_>>(),
        })
    };
    cloud.lock().unwrap().batches.push_back(batch(&adds, &[]));
    node.sync_device_operations().await.unwrap();
    assert_eq!(list_seq(&node), 5);
    let image = take_image(&db, &dir);
    let imaged = log_head(&node);

    // Removals made long ago: a signed revoke past its `exp`, a signed
    // lower role valid for longer than any grant may be, and the relay's.
    let now = system_secs();
    let old = now - 40 * DAY_SECS;
    let by_owner = |op_id: u8, iat: u64, exp: u64, target: Target| {
        operation(
            &node,
            list,
            op_id,
            iat,
            exp,
            OpSigner::Device(public_of(&owner)),
            target,
        )
        .sign(&owner)
        .unwrap()
    };
    let signed = [
        by_owner(120, old, old + DAY_SECS, revoke(&devices[0])),
        by_owner(
            121,
            old,
            old + 60 * DAY_SECS,
            set_role(&devices[1], DeviceRole::Viewer),
        ),
    ];
    let relay = [
        relay_for(&node, list, 122, now - 90 * DAY_SECS, revoke(&devices[2])),
        relay_for(
            &node,
            list,
            123,
            now - 90 * DAY_SECS,
            set_role(&devices[3], DeviceRole::Viewer),
        ),
    ];
    cloud
        .lock()
        .unwrap()
        .batches
        .push_back(batch(&signed, &relay));
    node.sync_device_operations().await.unwrap();
    let removed = [120, 121, 122, 123].map(|op_id| answer(op_id, "accept"));
    assert_eq!(reported(&seen)[4..], removed);
    let first = log_head(&node);
    assert_eq!(first.0, 9);
    assert_eq!(cloud.lock().unwrap().highest[&b64_list(list)], 9);

    // The disk goes back to the image: the recorder sees nothing wrong.
    put_back(&node, &db, &dir, &image);
    assert_eq!(node.report().unwrap().devices["problem"], Value::Null);
    assert_eq!(log_head(&node), imaged);
    assert!(record_of(&node, &devices[0]).is_some());
    assert_eq!(role_of(&node, &devices[1]), Some(DeviceRole::Admin));
    assert!(record_of(&node, &devices[2]).is_some());
    assert_eq!(role_of(&node, &devices[3]), Some(DeviceRole::Admin));
    audit.flush().await;
    let audited_before = queued_audit(&audit_db).len();

    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!(
        (pass.pulls, pass.received, pass.reported, pass.held),
        (1, 4, 4, 0)
    );
    assert!(pass.changed);
    assert_eq!(cloud.lock().unwrap().regressions, [(5, 9)]);
    let pulls = bodies(&seen, "/device-operations/pull");
    let regressed = pulls.last().unwrap();
    assert_node_proof(&node, regressed, &["list", "device_trust"]);
    let head = stated(&node, regressed).head;
    assert_eq!((head.list, head.seq, head.head), (list, imaged.0, imaged.1));

    let answers = reported(&seen);
    assert_eq!(answers[answers.len() - 4..], removed);
    let after = log_head(&node);
    assert_eq!(after.0, first.0, "the removals are in the list again");
    let results = bodies(&seen, "/device-operations/results");
    let last = results.last().unwrap();
    assert_node_proof(&node, last, &["results", "device_trust"]);
    assert_device_trust_signed(&node, last);
    let head = stated(&node, last).head;
    assert_eq!((head.list, head.seq, head.head), (list, after.0, after.1));
    let anchor = read_anchor_file(&dir);
    assert_eq!(
        (anchor.list, anchor.seq, anchor.head),
        (list, after.0, after.1)
    );

    assert!(record_of(&node, &devices[0]).is_none());
    assert_eq!(role_of(&node, &devices[1]), Some(DeviceRole::Viewer));
    assert!(record_of(&node, &devices[2]).is_none());
    assert_eq!(role_of(&node, &devices[3]), Some(DeviceRole::Viewer));
    audit.flush().await;
    let audited = queued_audit(&audit_db);
    assert_eq!(
        audited[audited_before..],
        [
            (
                "device_revoked".to_owned(),
                device_trust::device_id(&public_of(&devices[0]))
            ),
            (
                "device_role_changed".to_owned(),
                device_trust::device_id(&public_of(&devices[1]))
            ),
            (
                "device_revoked".to_owned(),
                device_trust::device_id(&public_of(&devices[2]))
            ),
            (
                "device_role_changed".to_owned(),
                device_trust::device_id(&public_of(&devices[3]))
            ),
        ]
    );

    // The next pull states the head again: nothing more is sent.
    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!((pass.pulls, pass.received), (1, 0));
    assert_eq!(cloud.lock().unwrap().regressions.len(), 1);
    fs::remove_dir_all(dir).unwrap();
}

fn b64_list(list: ListId) -> String {
    device_trust::wire::b64(&list)
}

/// The audited list changes marked queued, oldest first: action and target.
fn queued_audit(audit_db: &SharedDb) -> Vec<(String, String)> {
    let mut entries = crate::audit::store::list(
        &audit_db.lock().unwrap(),
        &crate::audit::store::Filter {
            limit: 200,
            ..Default::default()
        },
    )
    .unwrap();
    entries.reverse();
    entries
        .into_iter()
        .filter(|entry| serde_json::from_str::<Value>(&entry.details).unwrap()["queued"] == true)
        .map(|entry| (entry.action, entry.target))
        .collect()
}

// Order across batches.

/// A full batch of signed operations says more may wait: the relay's
/// operations in the same pull are held (neither applied nor answered),
/// and the pass pulls again at once. The next signed operation applies
/// first, so a relay `revoke_user` delivered early still removes the
/// device an older signed operation adds for that user.
#[tokio::test]
async fn the_relays_wait_while_a_full_batch_of_signed_operations_may_have_more() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, _db) = queue_node("queue-order", &endpoint, None);
    let owner = browser_key(240);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let list = current_list(&node);
    let full: Vec<SignedOp> = (0..device_trust::MAX_PULLED_OPS as u8)
        .map(|n| {
            signed_for(
                &node,
                &owner,
                list,
                n,
                add(
                    public_of(&browser_key(n)),
                    DeviceKind::Browser,
                    &format!("user-{n}"),
                    Some(DeviceRole::Viewer),
                ),
            )
        })
        .collect();
    let joiner = browser_key(241);
    let seventeenth = signed_for(
        &node,
        &owner,
        list,
        40,
        add(
            public_of(&joiner),
            DeviceKind::Browser,
            OTHER_USER,
            Some(DeviceRole::Viewer),
        ),
    );
    let leaves = relay_for(
        &node,
        list,
        41,
        system_secs(),
        Target::RevokeUser {
            user_id: OTHER_USER.into(),
        },
    );
    hand_out(&batches, &full, std::slice::from_ref(&leaves));
    // The second pull: the seventeenth signed operation, and the relay's
    // removal handed out again.
    hand_out(&batches, &[seventeenth], &[leaves]);

    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!(
        (pass.pulls, pass.received, pass.reported, pass.held),
        (2, 19, 18, 1)
    );
    assert!(pass.changed && !pass.more);
    let results = bodies(&seen, "/device-operations/results");
    assert_eq!(results.len(), 2);
    assert_eq!(
        results[0]["results"].as_array().unwrap().len(),
        device_trust::MAX_PULLED_OPS,
        "the held removal is not answered"
    );
    let mut expected: Vec<(Value, String)> = (0..device_trust::MAX_PULLED_OPS as u8)
        .map(|n| answer(n, "accept"))
        .collect();
    expected.extend([answer(40, "accept"), answer(41, "accept")]);
    assert_eq!(reported(&seen), expected);
    assert!(
        record_of(&node, &joiner).is_none(),
        "the user's device is removed"
    );
    assert!(node
        .with_devices(|devices, _, now, _| devices
            .log()
            .unwrap()
            .state()
            .devices()
            .all(|record| record.user_id != OTHER_USER || record.is_expired(now)))
        .unwrap());
    assert_eq!(list_seq(&node), 1 + 16 + 1 + 1);

    // Applied directly: the relay's are held, the batch is not stopped.
    let pulled = PulledOps::from_json(&json!({
        "signed": full.iter().map(SignedOp::to_json).collect::<Vec<_>>(),
        "relay": [{"o": relay_for(&node, list, 42, system_secs(), revoke(&owner))}],
    }))
    .unwrap();
    let outcome = node
        .with_devices(|devices, link, now, at| devices.apply_queued(link, &list, &pulled, now, at))
        .unwrap();
    assert_eq!(
        (outcome.results.len(), outcome.held, outcome.stopped),
        (16, 1, false)
    );
    assert!(outcome
        .results
        .iter()
        .all(|result| result.result == "no_change"));
    assert!(record_of(&node, &owner).is_some());
    fs::remove_dir_all(dir).unwrap();
}

/// A signed operation that cannot be stored stops the pass at once, full
/// batch or not: it, the signed ones after it and every relay operation
/// are held and not answered, and nothing more is pulled.
#[tokio::test]
async fn a_store_failure_in_a_full_signed_batch_stops_the_pass() {
    let (endpoint, seen, batches) = serve_queue();
    let (node, dir, db) = queue_node("queue-order-failed", &endpoint, None);
    let owner = browser_key(245);
    pair_browser(&node, &owner, BROWSER_USER, DeviceRole::Owner);
    let stranger = browser_key(246);
    let list = current_list(&node);
    let mut full: Vec<SignedOp> = vec![signed_for(&node, &stranger, list, 0, revoke(&owner))];
    full.extend((1..device_trust::MAX_PULLED_OPS as u8).map(|n| {
        signed_for(
            &node,
            &owner,
            list,
            n,
            add(
                public_of(&browser_key(n)),
                DeviceKind::Browser,
                &format!("user-{n}"),
                Some(DeviceRole::Viewer),
            ),
        )
    }));
    let relay = [relay_for(
        &node,
        list,
        30,
        system_secs(),
        set_role(&owner, DeviceRole::Viewer),
    )];
    hand_out(&batches, &full, &relay);
    hand_out(&batches, &full[1..2], &relay);
    db.lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_device_log BEFORE INSERT ON device_log \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let pass = node.sync_device_operations().await.unwrap();
    assert_eq!(
        (pass.pulls, pass.received, pass.reported, pass.held),
        (1, 17, 1, 16)
    );
    assert!(!pass.more && !pass.changed);
    assert_eq!(reported(&seen), [answer(0, "signer_not_approved")]);
    assert_eq!(bodies(&seen, "/device-operations/pull").len(), 1);
    assert_eq!(role_of(&node, &owner), Some(DeviceRole::Owner));
    assert_eq!(list_seq(&node), 1);
    fs::remove_dir_all(dir).unwrap();
}

// A portal without the queue, over plain HTTPS.

/// Over plain HTTPS a portal that does not keep device operations refuses
/// their challenge (401): that is the operation not offered, not the node
/// refused. The link is not marked refused, and the loop leaves the portal
/// alone until its retry, wake-ups or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_queue_challenge_over_https_is_unsupported_and_leaves_the_link_alone() {
    let challenges = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = StdArc::clone(&challenges);
    let (endpoint, seen) = serve_routes_with(
        move |operation| {
            if operation.starts_with("device_ops_") {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Some((401, json!({})));
            }
            None
        },
        |_, _| (404, json!({})),
    );
    let (node, dir, _db) = queue_node("queue-https-unsupported", &endpoint, None);
    let error = node.sync_device_operations().await.unwrap_err();
    assert!(
        matches!(&error, CloudError::NotOffered(op) if op == device_ops::DEVICE_OPS_PULL_OPERATION),
        "{error}"
    );
    assert!(device_ops::is_unsupported(&error));
    assert!(node.report().unwrap().cloud_problem.is_none());
    assert!(seen.lock().unwrap().is_empty(), "nothing is pulled");

    let count = || challenges.load(std::sync::atomic::Ordering::SeqCst);
    let pacing = device_ops::Pacing {
        min_gap: Duration::from_millis(50),
        fallback: Duration::from_millis(50),
        unsupported_retry: Duration::from_secs(3600),
        budget: Duration::from_secs(10),
    };
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(device_ops::run_loop(node.shared(), stopped, pacing));
    for _ in 0..500 {
        if count() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(count(), 2);
    for _ in 0..3 {
        node.signals.wake(CONFIG_PULL_OPERATION);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(count(), 2, "backs off");
    assert!(node.report().unwrap().cloud_problem.is_none());
    stop.send(true).unwrap();
    task.await.unwrap();
    fs::remove_dir_all(dir).unwrap();
}
