use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use serde_json::{json, Map, Value};

use super::*;
use crate::cloud::link::device_trust::ops::{
    self, AddTarget, DeviceRecord, DeviceState, OpSigner, Operation, Target,
};
use crate::cloud::link::device_trust::{wire, DeviceKind, DeviceRole};

const NODE: &str = "6ba7b810-9dad-11d1-80b4-00c04fd430c8";
const TENANT: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
const LIST: [u8; 16] = [0x1c; 16];
const NOW: u64 = 1_790_000_000;
const DAY: u64 = 86_400;

const IK: u8 = 9;
const OWNER: u8 = 21;
const VIEWER: u8 = 23;
const ASSISTANT: u8 = 30;
const EXPIRED_ASSISTANT: u8 = 31;
const STRANGER: u8 = 40;

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn public(seed: u8) -> [u8; 32] {
    key(seed).verifying_key().to_bytes()
}

fn policy(methods: &[&str], pictures: bool, cameras: Option<&[&str]>) -> Value {
    json!({"v": 1, "methods": methods, "allow_pictures": pictures, "camera_ids": cameras})
}

fn every_method(pictures: bool) -> Value {
    policy(ASSISTANT_METHODS, pictures, None)
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// An owner and a viewer browser, the viewer's assistant with every
/// method, and an assistant that expired.
fn state_with(assistant_policy: Value) -> DeviceState {
    let mut state = DeviceState::new(NODE, &public(IK), TENANT, LIST);
    let mut n = 0u8;
    let mut local = |state: &mut DeviceState, target: Target, at: u64| {
        n += 1;
        let op = Operation {
            op_id: [n; 16],
            node: NODE.into(),
            node_key: ops::node_key(&public(IK)),
            tenant: TENANT.into(),
            list: LIST,
            iat: at,
            exp: at + 300,
            signer: OpSigner::Local,
            target,
        };
        state.apply_local_op(&op.to_text(), at).unwrap();
    };
    let add = |seed: u8, kind, user: &str, role, policy: Value, expires_at| {
        Target::Add(AddTarget {
            public: public(seed),
            kind,
            user_id: user.into(),
            role: Some(role),
            label: "Home assistant".into(),
            policy,
            expires_at,
        })
    };
    let past = NOW - 10 * DAY;
    local(
        &mut state,
        add(
            OWNER,
            DeviceKind::Browser,
            "owner",
            DeviceRole::Owner,
            Value::Null,
            None,
        ),
        past,
    );
    local(
        &mut state,
        add(
            VIEWER,
            DeviceKind::Browser,
            "viewer",
            DeviceRole::Viewer,
            Value::Null,
            None,
        ),
        past,
    );
    local(
        &mut state,
        add(
            EXPIRED_ASSISTANT,
            DeviceKind::Mcp,
            "viewer",
            DeviceRole::Owner,
            every_method(true),
            Some(past + DAY),
        ),
        past,
    );
    local(
        &mut state,
        add(
            ASSISTANT,
            DeviceKind::Mcp,
            "viewer",
            DeviceRole::Owner,
            assistant_policy,
            Some(NOW + DAY),
        ),
        NOW,
    );
    state
}

fn state() -> DeviceState {
    state_with(every_method(true))
}

fn record(state: &DeviceState, seed: u8) -> DeviceRecord {
    state.lookup_listed_device(&public(seed)).unwrap().clone()
}

fn admit(
    guard: &mut McpGuard,
    state: &DeviceState,
    method: &str,
    params: Value,
    at: Instant,
) -> Result<McpGrant, Refusal> {
    guard.admit(
        state,
        &record(state, ASSISTANT),
        method,
        &object(params),
        McpSource::Cloud,
        NOW,
        at,
    )
}

fn code<T: std::fmt::Debug>(outcome: Result<T, Refusal>) -> &'static str {
    outcome.unwrap_err().code
}

/// A confirmation by `signer` of `method` with `request`.
fn fields(method: &str, request: &Value, signer: u8) -> ConfirmFields {
    ConfirmFields {
        request_hash: request_hash(method, &object(request.clone())),
        node: NODE.into(),
        node_key: ops::node_key(&public(IK)),
        tenant: TENANT.into(),
        list: LIST,
        device: wire::device_id(&public(ASSISTANT)),
        iat: NOW - 10,
        exp: NOW + 290,
        nonce: [signer; 16],
        signer: public(signer),
    }
}

fn with_approve(request: &Value, approve: Value) -> Value {
    let mut params = request.clone();
    params["approve"] = approve;
    params
}

// The policy.

#[test]
fn a_policy_parses_strictly_and_is_stored_canonically() {
    let text = r#"{"v":1,"methods":["events.list","camera.list"],"allow_pictures":false,"camera_ids":["b","a"]}"#;
    let parsed = McpPolicy::parse_text(text).unwrap();
    assert!(parsed.allows_method("camera.list"));
    assert!(!parsed.allows_method("camera.update"));
    assert!(parsed.allows_camera("a") && !parsed.allows_camera("c"));
    assert_eq!(
        parsed.to_value(),
        json!({"v":1,"methods":["camera.list","events.list"],"allow_pictures":false,"camera_ids":["a","b"]})
    );
    assert_eq!(McpPolicy::from_value(&parsed.to_value()), Ok(parsed));
    let duplicate = r#"{"v":1,"v":1,"methods":[],"allow_pictures":false,"camera_ids":null}"#;
    assert_eq!(
        McpPolicy::parse_text(duplicate),
        Err(PolicyError::Malformed)
    );
    let refused = [
        (
            json!({"v": 2, "methods": [], "allow_pictures": false, "camera_ids": null}),
            PolicyError::Version,
        ),
        (
            json!({"methods": [], "allow_pictures": false, "camera_ids": null}),
            PolicyError::Malformed,
        ),
        (
            json!({"v": 1, "methods": [], "allow_pictures": false}),
            PolicyError::Malformed,
        ),
        (
            json!({"v": 1, "methods": [], "allow_pictures": false, "camera_ids": null, "x": 0}),
            PolicyError::Malformed,
        ),
        (policy(&["config.set"], false, None), PolicyError::Malformed),
        (
            policy(&["camera.list", "camera.list"], false, None),
            PolicyError::Malformed,
        ),
        (
            policy(&[], false, Some(&["a", "a"])),
            PolicyError::Malformed,
        ),
        (
            policy(&[], false, Some(&["no spaces"])),
            PolicyError::Malformed,
        ),
        (
            json!({"v": 1, "methods": [], "allow_pictures": 1, "camera_ids": null}),
            PolicyError::Malformed,
        ),
        (
            json!({"v": 1, "methods": "camera.list", "allow_pictures": false, "camera_ids": null}),
            PolicyError::Malformed,
        ),
        (Value::Null, PolicyError::Malformed),
    ];
    for (value, error) in refused {
        assert_eq!(McpPolicy::from_value(&value), Err(error), "{value}");
    }
    let many: Vec<String> = (0..=MAX_POLICY_CAMERAS)
        .map(|n| format!("cam-{n}"))
        .collect();
    let too_many = json!({"v": 1, "methods": [], "allow_pictures": false, "camera_ids": many});
    assert_eq!(
        McpPolicy::from_value(&too_many),
        Err(PolicyError::Malformed)
    );
}

#[test]
fn narrower_means_fewer_methods_no_new_pictures_and_fewer_cameras() {
    let parse = |value: Value| McpPolicy::from_value(&value).unwrap();
    let wide = parse(policy(&["camera.list", "events.thumbnail"], true, None));
    let fewer = parse(policy(&["camera.list"], true, None));
    let no_pictures = parse(policy(&["camera.list", "events.thumbnail"], false, None));
    let some_cameras = parse(policy(&["camera.list"], false, Some(&["a"])));
    let other_cameras = parse(policy(&["camera.list"], false, Some(&["b"])));
    for narrower in [&wide, &fewer, &no_pictures, &some_cameras] {
        assert!(narrower.is_narrower_or_equal(&wide));
    }
    assert!(!wide.is_narrower_or_equal(&fewer));
    assert!(!wide.is_narrower_or_equal(&no_pictures));
    assert!(!fewer.is_narrower_or_equal(&some_cameras));
    assert!(!other_cameras.is_narrower_or_equal(&some_cameras));
    // Pictures need the picture permission too.
    assert!(!no_pictures.allows_method("events.thumbnail"));
    assert!(wide.allows_method("events.thumbnail"));
}

#[test]
fn a_stored_policy_is_read_by_its_shape_not_todays_admission_rules() {
    let many: Vec<String> = (0..=MAX_POLICY_CAMERAS)
        .map(|n| format!("cam-{n}"))
        .collect();
    let beyond = [
        // A method today's allowlist does not have.
        policy(
            &["events.list", "camera.retired", "camera.list"],
            true,
            None,
        ),
        // Camera ids outside today's rule.
        policy(&["camera.list"], false, Some(&["front door", "b/c"])),
        // More cameras than today's cap.
        json!({"v": 1, "methods": ["camera.list"], "allow_pictures": false, "camera_ids": many}),
    ];
    for value in &beyond {
        assert_eq!(
            McpPolicy::from_value(value),
            Err(PolicyError::Malformed),
            "{value}"
        );
        let stored = McpPolicy::from_stored_v1(value).unwrap();
        // Stored canonically, and read back the same.
        assert_eq!(
            McpPolicy::from_stored_v1(&stored.to_stored_v1()),
            Ok(stored.clone())
        );
        assert!(stored.narrower_or_equal_v1(&stored));
    }
    let retired = McpPolicy::from_stored_v1(&beyond[0]).unwrap();
    assert_eq!(
        retired.to_stored_v1(),
        json!({"v": 1, "methods": ["camera.list", "camera.retired", "events.list"],
               "allow_pictures": true, "camera_ids": null})
    );
    // The frozen comparison works on these as on any other.
    let fewer = McpPolicy::from_stored_v1(&policy(&["camera.retired"], false, None)).unwrap();
    assert!(fewer.narrower_or_equal_v1(&retired));
    assert!(!retired.narrower_or_equal_v1(&fewer));
    let odd_cameras = McpPolicy::from_stored_v1(&beyond[1]).unwrap();
    let one_odd =
        McpPolicy::from_stored_v1(&policy(&["camera.list"], false, Some(&["b/c"]))).unwrap();
    assert!(one_odd.narrower_or_equal_v1(&odd_cameras));
    assert!(!odd_cameras.narrower_or_equal_v1(&one_odd));
    // The shape is still checked.
    for (value, error) in [
        (
            json!({"v": 2, "methods": [], "allow_pictures": false, "camera_ids": null}),
            PolicyError::Version,
        ),
        (
            json!({"v": 1, "methods": [], "allow_pictures": false}),
            PolicyError::Malformed,
        ),
        (
            json!({"v": 1, "methods": [], "allow_pictures": false, "camera_ids": null, "x": 0}),
            PolicyError::Malformed,
        ),
        (
            policy(&["camera.list", "camera.list"], false, None),
            PolicyError::Malformed,
        ),
        (
            policy(&[], false, Some(&["a", "a"])),
            PolicyError::Malformed,
        ),
        (
            json!({"v": 1, "methods": [1], "allow_pictures": false, "camera_ids": null}),
            PolicyError::Malformed,
        ),
        (
            json!({"v": 1, "methods": [], "allow_pictures": "no", "camera_ids": null}),
            PolicyError::Malformed,
        ),
        (
            json!({"v": 1, "methods": [], "allow_pictures": false, "camera_ids": "a"}),
            PolicyError::Malformed,
        ),
        (Value::Null, PolicyError::Malformed),
    ] {
        assert_eq!(McpPolicy::from_stored_v1(&value), Err(error), "{value}");
    }
    // A policy admission accepts reads the same both ways.
    let admitted = policy(&["events.list", "camera.list"], true, Some(&["b", "a"]));
    let strict = McpPolicy::from_value(&admitted).unwrap();
    assert_eq!(McpPolicy::from_stored_v1(&admitted), Ok(strict.clone()));
    assert_eq!(strict.to_value(), strict.to_stored_v1());
}

// Requests.

#[test]
fn requests_carry_only_the_allowed_fields_and_cameras() {
    let all = McpPolicy::from_value(&every_method(true)).unwrap();
    let front = McpPolicy::from_value(&policy(ASSISTANT_METHODS, true, Some(&["front"]))).unwrap();
    let check = |method: &str, request: Value, policy: &McpPolicy| {
        check_request(method, &object(request), policy).map_err(|refusal| refusal.code)
    };
    assert_eq!(check("camera.list", json!({}), &all), Ok(()));
    assert_eq!(
        check("camera.list", json!({"all": true}), &all),
        Err(FIELD_NOT_ALLOWED)
    );
    assert_eq!(
        check(
            "camera.update",
            json!({"id": "front", "name": "Porch"}),
            &front
        ),
        Ok(())
    );
    assert_eq!(
        check(
            "camera.update",
            json!({"id": "back", "name": "Porch"}),
            &front
        ),
        Err(CAMERA_NOT_ALLOWED)
    );
    for request in [
        json!({"id": "front", "url": "rtsp://10.0.0.5/stream"}),
        json!({"id": "front", "privacy_masks": []}),
        json!({"id": "front", "recording": {"local_storage_path": "/srv"}}),
        json!({"id": "front", "recording": {"local": {"enabled": true, "path": "/srv"}}}),
        json!({"id": "front", "recording": {"weekly_rules": [{"days": [1], "camera": "x"}]}}),
    ] {
        assert_eq!(
            check("camera.update", request.clone(), &all),
            Err(FIELD_NOT_ALLOWED),
            "{request}"
        );
    }
    assert_eq!(
        check(
            "camera.update",
            json!({"id": "front", "name": "a\u{0}b"}),
            &all
        ),
        Err(MALFORMED)
    );
    assert_eq!(check("camera.discovery.start", json!({}), &all), Ok(()));
    assert_eq!(
        check(
            "camera.discovery.start",
            json!({"scope": "10.0.0.0/8"}),
            &all
        ),
        Err(FIELD_NOT_ALLOWED)
    );
    // A new camera or an alert rule would reach past some cameras.
    assert_eq!(
        check("camera.discovery.start", json!({}), &front),
        Err(CAMERA_NOT_ALLOWED)
    );
    assert_eq!(
        check("alerts.set", json!({"rules": []}), &front),
        Err(CAMERA_NOT_ALLOWED)
    );
    assert_eq!(
        check("events.list", json!({"camera_ids": ["back"]}), &front),
        Err(CAMERA_NOT_ALLOWED)
    );
    assert_eq!(
        check("events.list", json!({"camera_ids": ["front"]}), &front),
        Ok(())
    );
    assert_eq!(
        check(
            "alerts.set",
            json!({"rules": [{"id": "r", "channels": ["c"]}]}),
            &all
        ),
        Err(FIELD_NOT_ALLOWED)
    );
    assert_eq!(
        check("alerts.set", json!({"channels": [], "rules": []}), &all),
        Err(FIELD_NOT_ALLOWED)
    );
    assert_eq!(check("events.get", json!({"id": 0}), &all), Err(MALFORMED));
    assert_eq!(check("config.set", json!({}), &all), Err(NOT_ALLOWED));
}

#[test]
fn turning_recording_or_alerts_off_needs_a_confirmation() {
    // A whole-day rule is "00:00" to "00:00" (the recorder refuses "24:00",
    // and a schedule it cannot read now needs a confirmation).
    let recording = json!({
        "id": "front",
        "recording": {"local": {"enabled": true}, "mode": "continuous", "weekly_rules": [{"days": [1], "start": "00:00", "end": "00:00", "mode": "continuous"}]}
    });
    let facts = CameraFacts::default();
    let needs =
        |request: Value| camera_update_needs_confirmation(&recording, &object(request), facts);
    assert!(needs(
        json!({"id": "front", "recording": {"local": {"enabled": false}}})
    ));
    assert!(needs(json!({"id": "front", "recording": {"mode": "off"}})));
    assert!(needs(
        json!({"id": "front", "recording": {"weekly_rules": []}})
    ));
    assert!(needs(
        json!({"id": "front", "recording": {"weekly_rules": [{"days": [1], "start": "00:00", "end": "00:00", "mode": "off"}]}})
    ));
    assert!(!needs(json!({"id": "front", "name": "Porch"})));
    assert!(!needs(
        json!({"id": "front", "recording": {"local": {"enabled": true}}})
    ));
    // Longer padding after events (the default is 15 seconds).
    assert!(!needs(
        json!({"id": "front", "recording": {"event_post_sec": 20}})
    ));
    // Already off: switching it off again is no change.
    let off = json!({"recording": {"local": {"enabled": false}, "mode": "off"}});
    assert!(!camera_update_needs_confirmation(
        &off,
        &object(json!({"id": "front", "recording": {"local": {"enabled": false}, "mode": "off"}})),
        facts
    ));

    let rule = |id: &str, enabled: bool| json!({"id": id, "name": "Rule", "enabled": enabled, "kinds": ["motion"], "channels": ["mail"]});
    let current = [rule("a", true), rule("b", false)];
    let same = [rule("a", true)];
    assert!(!alerts_set_needs_confirmation(&current, &same));
    assert!(alerts_set_needs_confirmation(&current, &[]));
    assert!(alerts_set_needs_confirmation(&current, &[rule("a", false)]));
    let more = [rule("a", true), rule("c", true)];
    assert!(!alerts_set_needs_confirmation(&current, &more));

    let stored = alert_rules_for_recorder(&object(json!({
        "rules": [{"id": "a", "enabled": true, "channel_ids": ["mail"]}, {"id": "b"}]
    })));
    assert_eq!(
        stored,
        vec![
            json!({"id": "a", "enabled": true, "channels": ["mail"]}),
            json!({"id": "b", "channels": []}),
        ]
    );
}

#[test]
fn the_request_hash_leaves_out_the_confirmation() {
    let request = json!({"id": "front"});
    let params = object(with_approve(&request, json!({"c": "x"})));
    let (stripped, approve) = split_request(&params);
    assert_eq!(approve, Some(&json!({"c": "x"})));
    assert_eq!(
        request_hash("camera.remove", &stripped),
        request_hash("camera.remove", &object(request.clone()))
    );
    assert_ne!(
        request_hash("camera.remove", &object(request.clone())),
        request_hash("camera.snapshot", &object(request))
    );
    let refusal = confirmation_required("camera.remove", &stripped);
    assert_eq!(refusal.code, CONFIRMATION_REQUIRED);
    let text = refusal.to_string();
    assert!(text.starts_with("confirmation_required: "), "{text}");
    assert!(
        text.contains(&wire::b64(&refusal.request_hash.unwrap())),
        "{text}"
    );
    assert_eq!(refusal_code(&text), Some(CONFIRMATION_REQUIRED));
    assert_eq!(refusal_code("Camera not found"), None);
    assert_eq!(refusal_code("unknown_code: no"), None);
}

// Admission.

#[test]
fn admission_follows_the_allowlist_policy_and_pictures() {
    let at = Instant::now();
    let state = state_with(policy(&["camera.list", "events.thumbnail"], false, None));
    let mut guard = McpGuard::default();
    let grant = admit(&mut guard, &state, "camera.list", json!({}), at).unwrap();
    assert_eq!(grant.label, "Home assistant");
    assert_eq!(grant.source, McpSource::Cloud);
    assert_eq!(grant.confirmed, None);
    assert_eq!(
        code(admit(&mut guard, &state, "config.set", json!({}), at)),
        NOT_ALLOWED
    );
    assert_eq!(
        code(admit(&mut guard, &state, "devices.apply", json!({}), at)),
        NOT_ALLOWED
    );
    assert_eq!(
        code(admit(
            &mut guard,
            &state,
            "camera.update",
            json!({"id": "a"}),
            at
        )),
        POLICY_DENIED
    );
    assert_eq!(
        code(admit(
            &mut guard,
            &state,
            "events.thumbnail",
            json!({"id": 1}),
            at
        )),
        PICTURES_NOT_ALLOWED
    );
    assert_eq!(
        code(admit(
            &mut guard,
            &state,
            "camera.list",
            json!({"x": 1}),
            at
        )),
        FIELD_NOT_ALLOWED
    );
    // A browser is not an assistant; an expired assistant is told so.
    let browser = record(&state, VIEWER);
    let params = Map::new();
    assert_eq!(
        code(guard.admit(
            &state,
            &browser,
            "camera.list",
            &params,
            McpSource::Cloud,
            NOW,
            at
        )),
        NOT_ALLOWED
    );
    let expired = record(&state, EXPIRED_ASSISTANT);
    assert_eq!(
        code(guard.admit(
            &state,
            &expired,
            "camera.list",
            &params,
            McpSource::Local,
            NOW,
            at
        )),
        DEVICE_EXPIRED
    );
}

#[test]
fn a_viewer_assistant_gets_only_viewer_methods() {
    let at = Instant::now();
    let mut state = DeviceState::new(NODE, &public(IK), TENANT, LIST);
    let op = Operation {
        op_id: [1; 16],
        node: NODE.into(),
        node_key: ops::node_key(&public(IK)),
        tenant: TENANT.into(),
        list: LIST,
        iat: NOW,
        exp: NOW + 300,
        signer: OpSigner::Local,
        target: Target::Add(AddTarget {
            public: public(ASSISTANT),
            kind: DeviceKind::Mcp,
            user_id: "viewer".into(),
            role: Some(DeviceRole::Viewer),
            label: "assistant".into(),
            policy: every_method(true),
            expires_at: Some(NOW + DAY),
        }),
    };
    state.apply_local_op(&op.to_text(), NOW).unwrap();
    let mut guard = McpGuard::default();
    assert!(admit(&mut guard, &state, "events.list", json!({}), at).is_ok());
    assert_eq!(
        code(admit(&mut guard, &state, "camera.list", json!({}), at)),
        NOT_ALLOWED
    );
}

#[test]
fn each_assistant_is_rate_limited() {
    let at = Instant::now();
    let state = state();
    let mut guard = McpGuard::default();
    for _ in 0..DEVICE_REQUESTS_PER_WINDOW {
        admit(&mut guard, &state, "camera.list", json!({}), at).unwrap();
    }
    assert_eq!(
        code(admit(&mut guard, &state, "camera.list", json!({}), at)),
        RATE_LIMITED
    );
    let later = at + DEVICE_WINDOW;
    assert!(admit(&mut guard, &state, "camera.list", json!({}), later).is_ok());
}

#[test]
fn each_candidates_login_is_tried_a_few_times_only() {
    let at = Instant::now();
    let state = state();
    let mut guard = McpGuard::default();
    let test = |candidate: &str| json!({"candidate_id": candidate, "stream_id": "main"});
    for _ in 0..CANDIDATE_ATTEMPTS_PER_WINDOW {
        admit(
            &mut guard,
            &state,
            "camera.discovery.test",
            test("cand-1"),
            at,
        )
        .unwrap();
    }
    assert_eq!(
        code(admit(
            &mut guard,
            &state,
            "camera.discovery.test",
            test("cand-1"),
            at
        )),
        CANDIDATE_LIMITED
    );
    let add = json!({"candidate_id": "cand-1", "main_stream_id": "main"});
    assert_eq!(
        code(admit(&mut guard, &state, "camera.discovery.add", add, at)),
        CANDIDATE_LIMITED
    );
    assert!(admit(
        &mut guard,
        &state,
        "camera.discovery.test",
        test("cand-2"),
        at
    )
    .is_ok());
    let later = at + CANDIDATE_WINDOW;
    assert!(admit(
        &mut guard,
        &state,
        "camera.discovery.test",
        test("cand-1"),
        later
    )
    .is_ok());
}

#[test]
fn rate_limits_track_a_bounded_number_of_keys() {
    let at = Instant::now();
    let window = Duration::from_secs(60);
    let mut counter = WindowCounter::default();
    for n in 0..MAX_TRACKED {
        assert!(counter.hit(&format!("key-{n}"), 1, window, at));
    }
    assert_eq!(counter.len(), MAX_TRACKED);
    // Full: a new key is refused (fail closed) until a window ends.
    assert!(!counter.hit("new", 1, window, at));
    assert!(counter.hit("new", 1, window, at + window));
    assert!(counter.len() <= MAX_TRACKED);
}

// Confirmations.

#[test]
fn a_trusted_device_confirms_one_request_once() {
    let at = Instant::now();
    let state = state();
    let mut guard = McpGuard::default();
    let request = json!({"id": "front"});
    let approve = Confirmation::sign(&fields("camera.remove", &request, OWNER), &key(OWNER));
    let grant = admit(
        &mut guard,
        &state,
        "camera.remove",
        with_approve(&request, approve.clone()),
        at,
    )
    .unwrap();
    assert_eq!(
        grant.confirmed,
        Some(request_hash("camera.remove", &object(request.clone())))
    );
    // Used up.
    assert_eq!(
        code(admit(
            &mut guard,
            &state,
            "camera.remove",
            with_approve(&request, approve),
            at
        )),
        CONFIRMATION_INVALID
    );
    // Debug shows neither the confirmation nor its signature.
    let confirmation = Confirmation::from_json(&Confirmation::sign(
        &fields("camera.remove", &request, OWNER),
        &key(OWNER),
    ))
    .unwrap();
    let shown = format!("{confirmation:?}");
    assert!(
        !shown.contains("approve") && !shown.contains("sig"),
        "{shown}"
    );
}

#[test]
fn a_confirmation_is_bound_to_its_recorder_list_assistant_request_and_time() {
    let at = Instant::now();
    let state = state();
    let request = json!({"id": "front"});
    let base = || fields("camera.remove", &request, OWNER);
    let mut cases: Vec<(&str, Value)> = Vec::new();
    let sign = |fields: ConfirmFields| Confirmation::sign(&fields, &key(OWNER));
    let mut other_node = base();
    other_node.node = "other".into();
    cases.push(("node", sign(other_node)));
    let mut other_list = base();
    other_list.list = [0x1b; 16];
    cases.push(("list", sign(other_list)));
    let mut other_tenant = base();
    other_tenant.tenant = "other".into();
    cases.push(("tenant", sign(other_tenant)));
    let mut other_device = base();
    other_device.device = wire::device_id(&public(EXPIRED_ASSISTANT));
    cases.push(("device", sign(other_device)));
    cases.push((
        "request",
        sign(fields("camera.remove", &json!({"id": "back"}), OWNER)),
    ));
    let mut long = base();
    long.exp = long.iat + MAX_CONFIRMATION_LIFETIME_SECS + 1;
    cases.push(("lifetime", sign(long)));
    let mut expired = base();
    expired.iat = NOW - 400;
    expired.exp = NOW - 1;
    cases.push(("expired", sign(expired)));
    let mut ahead = base();
    ahead.iat = NOW + MAX_CONFIRMATION_FUTURE_SECS + 10;
    ahead.exp = ahead.iat + 60;
    cases.push(("future", sign(ahead)));
    // Not signed by the key it names.
    cases.push(("signature", Confirmation::sign(&base(), &key(STRANGER))));
    // A viewer may not confirm what needs an admin.
    cases.push((
        "role",
        Confirmation::sign(&fields("camera.remove", &request, VIEWER), &key(VIEWER)),
    ));
    // An assistant is not a trusted device, not even another one.
    cases.push((
        "assistant",
        Confirmation::sign(
            &fields("camera.remove", &request, EXPIRED_ASSISTANT),
            &key(EXPIRED_ASSISTANT),
        ),
    ));
    cases.push((
        "unknown",
        Confirmation::sign(&fields("camera.remove", &request, STRANGER), &key(STRANGER)),
    ));
    cases.push(("malformed", json!({"c": "{}", "sig": ""})));
    let mut extra = sign(base());
    extra["x"] = json!(1);
    cases.push(("extra", extra));
    for (label, approve) in cases {
        let mut guard = McpGuard::default();
        assert_eq!(
            code(admit(
                &mut guard,
                &state,
                "camera.remove",
                with_approve(&request, approve),
                at
            )),
            CONFIRMATION_INVALID,
            "{label}"
        );
    }
}

#[test]
fn used_confirmations_are_bounded() {
    let mut guard = McpGuard::default();
    for n in 0..MAX_USED_CONFIRMATIONS {
        let mut nonce = [0u8; 16];
        nonce[..8].copy_from_slice(&(n as u64).to_be_bytes());
        guard.use_confirmation(nonce, NOW + 100, NOW).unwrap();
    }
    assert_eq!(
        guard
            .use_confirmation([0xff; 16], NOW + 100, NOW)
            .unwrap_err()
            .code,
        RATE_LIMITED
    );
    // Expired ones are forgotten.
    assert!(guard
        .use_confirmation([0xff; 16], NOW + 300, NOW + 100)
        .is_ok());
}

// Answers.

fn grant(policy: Value) -> McpGrant {
    McpGrant {
        label: "assistant".into(),
        policy: McpPolicy::from_value(&policy).unwrap(),
        source: McpSource::Cloud,
        confirmed: None,
    }
}

/// Secrets and addresses no answer may carry.
const SECRETS: [&str; 9] = [
    "hunter2",
    "admin:",
    "10.0.0.5",
    "192.168.1.20",
    "aa:bb:cc:dd:ee:ff",
    "rtsp://",
    "/srv/recordings",
    "hooks.example",
    "SERIAL123",
];

fn assert_clean(value: &Value) {
    let text = value.to_string();
    for secret in SECRETS {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}

#[test]
fn cameras_are_answered_without_addresses_logins_or_masks() {
    let camera = json!({
        "id": "front",
        "name": "Front 10.0.0.5",
        "url": "rtsp://admin:hunter2@10.0.0.5/stream",
        "sub_url": "rtsp://admin:hunter2@10.0.0.5/sub",
        "onvif": {"host": "10.0.0.5", "username": "admin:", "password": "hunter2"},
        "notes": "door code hunter2",
        "privacy_masks": [{"x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2}],
        "recording": {
            "local": {"enabled": true, "path": "/srv/recordings"},
            "local_storage_path": "/srv/recordings",
            "mode": "continuous",
            "event_post_sec": 10
        },
        "recording_policy_status": {"active_mode": "continuous", "detail": "Recording to /srv/recordings", "manual_override": false},
        "motion": {"source": "onvif", "host": "10.0.0.5"}
    });
    let projected = project_camera(&camera);
    assert_clean(&projected);
    assert_eq!(projected["id"], "front");
    assert_eq!(projected["name"], "Front [address]");
    assert_eq!(projected["recording"]["local"], json!({"enabled": true}));
    assert_eq!(projected["recording"]["event_post_sec"], 10);
    assert_eq!(projected["privacy_masked"], true);
    assert_eq!(projected["motion_source"], "onvif");
    // Only the policy's cameras are listed.
    let list = json!([camera, {"id": "back", "name": "Back"}]);
    let limited = project(
        "camera.list",
        &list,
        &grant(policy(&["camera.list"], false, Some(&["back"]))),
    );
    assert_eq!(
        limited,
        json!([{"id": "back", "name": "Back", "privacy_masked": false}])
    );
}

#[test]
fn devices_on_another_subnet_never_reach_an_assistant() {
    let all = grant(every_method(true));
    let scan = json!({
        "scan_id": "scan-1",
        "status": "done",
        "candidates": [
            {"candidate_id": "cand-1", "manufacturer": "Acme"},
            {"candidate_id": "cand-2", "manufacturer": "Hikvision",
             "wrong_subnet": true, "recorder_network": "192.168.1.20/24",
             "ip_fix_support": "supported"}
        ]
    });
    let projected = project("camera.discovery.results", &scan, &all);
    assert_eq!(projected["candidates"].as_array().map(Vec::len), Some(1));
    assert_eq!(projected["candidates"][0]["manufacturer"], "Acme");
}

#[test]
fn searches_events_pictures_and_alerts_carry_no_secrets() {
    let all = grant(every_method(true));
    let scan = json!({
        "scan_id": "scan-1",
        "status": "done",
        "range": "192.168.1.0/24",
        "error": "interface 192.168.1.20 failed",
        "candidates": [{
            "candidate_id": "cand-1",
            "ip": "192.168.1.20",
            "mac": "aa:bb:cc:dd:ee:ff",
            "serial": "SERIAL123",
            "manufacturer": "Acme",
            "streams": [{"url": "rtsp://192.168.1.20/main"}],
            "matched_camera": {"id": "front", "url": "rtsp://10.0.0.5/"}
        }]
    });
    let projected = project("camera.discovery.results", &scan, &all);
    assert_clean(&projected);
    assert_eq!(projected["candidates"][0]["manufacturer"], "Acme");
    assert_eq!(projected["failed"], true);

    let test =
        json!({"ok": true, "width": 1920, "thumbnail_b64": "AAAA", "url": "rtsp://10.0.0.5/"});
    assert_clean(&project("camera.discovery.test", &test, &all));
    assert_eq!(
        project("camera.discovery.test", &test, &all)["thumbnail_b64"],
        "AAAA"
    );
    let no_pictures = grant(policy(&["camera.discovery.test"], false, None));
    assert!(project("camera.discovery.test", &test, &no_pictures)
        .get("thumbnail_b64")
        .is_none());

    let events = json!({
        "boot": "boot-1",
        "seq": 4,
        "events": [
            {"id": 1, "camera_id": "front", "kind": "motion", "thumbnail": "/srv/recordings/1.jpg", "detail": "from 10.0.0.5"},
            {"id": 2, "camera_id": "back", "kind": "person"}
        ]
    });
    let projected = project("events.list", &events, &all);
    assert_clean(&projected);
    assert_eq!(projected["events"][0]["has_image"], true);
    let front_only = grant(policy(&["events.list"], false, Some(&["front"])));
    let limited = project("events.list", &events, &front_only);
    assert_eq!(limited["events"].as_array().unwrap().len(), 1);
    assert!(event_allowed(
        &json!({"event": {"camera_id": "front"}}),
        &front_only.policy
    ));
    assert!(!event_allowed(
        &json!({"event": {"camera_id": "back"}}),
        &front_only.policy
    ));

    let picture = json!({"jpeg_b64": "/9j/AA==", "path": "/srv/recordings/1.jpg", "width": 640});
    let projected = project("events.thumbnail", &picture, &all);
    assert_clean(&projected);
    assert_eq!(projected["available"], true);
    assert_eq!(projected["jpeg_b64"], "/9j/AA==");

    let alerts = json!({
        "channels": [{"id": "hook", "kind": "webhook", "url": "https://hooks.example/hunter2"}],
        "rules": [{"id": "r1", "name": "Night", "enabled": true, "channels": ["hook"], "cameras": ["front"]}]
    });
    let projected = project("alerts.get", &alerts, &all);
    assert_clean(&projected);
    assert_eq!(projected["rules"][0]["channel_ids"], json!(["hook"]));
    assert!(projected.get("channels").is_none());
    let back_only = grant(policy(&["alerts.get"], false, Some(&["back"])));
    assert_eq!(
        project("alerts.get", &alerts, &back_only),
        json!({"rules": []})
    );
    // A method without a projection answers nothing.
    assert_eq!(
        project("config.get", &json!({"secret": "hunter2"}), &all),
        json!({})
    );
}

#[test]
fn free_text_loses_addresses_and_control_characters() {
    let cases = [
        ("Front door", "Front door"),
        ("see rtsp://cam/stream now", "see [address] now"),
        ("login admin@cam", "login [address]"),
        ("at 10.0.0.5:554.", "at [address]"),
        ("v6 [fe80::1]:80", "v6 [address]"),
        ("mac aa:bb:cc:dd:ee:ff", "mac [address]"),
        ("bell\u{7}\u{200b}ring", "bellring"),
        ("at 12:30", "at 12:30"),
        ("Recording to /srv/recordings", "Recording to [path]"),
        ("on D:\\Video\\cam", "on [path]"),
        ("share \\\\nas\\cams", "share [path]"),
        ("and/or 24/7", "and/or 24/7"),
    ];
    for (text, scrubbed) in cases {
        assert_eq!(scrub_text(text, 64), scrubbed, "{text}");
    }
    assert_eq!(scrub_text(&"x".repeat(100), 10).len(), 10);
}

#[test]
fn every_assistant_request_is_audited_as_the_assistant() {
    let refusal = Refusal::new(POLICY_DENIED, "no");
    let entry = audit_entry(
        "dev-1",
        "Home assistant",
        McpSource::Local,
        "camera.list",
        Some(&refusal),
    );
    assert_eq!(entry.actor, "mcp:dev-1");
    assert_eq!(entry.source, "local");
    assert_eq!(entry.action, crate::audit::Action::AssistantRequest);
    assert_eq!(entry.target, "camera.list");
    assert_eq!(
        entry.details,
        json!({"method": "camera.list", "code": POLICY_DENIED, "assistant": "Home assistant"})
    );
    assert!(!entry.ok);
    let ok = audit_entry(
        "dev-1",
        "Home assistant",
        McpSource::Cloud,
        "camera.list",
        None,
    );
    assert!(ok.ok);
    assert_eq!(ok.source, "cloud");
}
