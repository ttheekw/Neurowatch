//! Limited assistant devices (`kind: "mcp"`) at the link: added at the
//! recorder, their sealed requests admitted under their policy, refusals
//! answered with a stable code and audited, and the same checks for a
//! local assistant server (`mcp.call`).

use super::*;

use device_trust::{DeviceKind, DeviceRole};

fn assistant_policy(methods: &[&str]) -> Value {
    json!({"v": 1, "methods": methods, "allow_pictures": false, "camera_ids": null})
}

/// Add the assistant `key` at the recorder, until `expires_at`.
fn add_assistant(node: &CloudNode, key: &SigningKey, methods: &[&str], expires_at: u64) -> Value {
    let params = json!({
        "pub": device_trust::wire::b64(&public_of(key)),
        "label": "Kitchen assistant",
        "policy": assistant_policy(methods),
        "expires_at": expires_at,
        "role": "admin",
        "user_id": BROWSER_USER,
    });
    let params = params.as_object().unwrap().clone();
    node.with_devices(|devices, link, now, at| devices.add_assistant(link, &params, now, at))
        .unwrap()
        .unwrap()
}

fn audit_entries(db: &SharedDb) -> Vec<crate::audit::AuditRecord> {
    let mut entries = crate::audit::store::list(
        &db.lock().unwrap(),
        &crate::audit::store::Filter {
            limit: 50,
            ..Default::default()
        },
    )
    .unwrap();
    entries.reverse();
    entries
}

#[tokio::test]
async fn an_assistants_sealed_requests_run_only_under_its_policy() {
    let audit_db: SharedDb = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    let audit = StdArc::new(crate::audit::AuditLog::new(StdArc::clone(&audit_db)));
    let (node, dir, _db) = linked_with_db("assistant-route", Some(StdArc::clone(&audit)));
    let assistant = browser_key(70);
    let assistant_id = device_trust::device_id(&public_of(&assistant));
    let added = add_assistant(
        &node,
        &assistant,
        &["camera.list", "camera.remove"],
        system_secs() + 86_400,
    );
    assert_eq!(added["result"], "accept");
    assert_eq!(added["device_id"], assistant_id);

    // Listed for the local admin with its policy and first approval.
    let listed = node
        .with_devices(|devices, link, now, at| devices.local_list(link, now, at))
        .unwrap();
    let shown = listed["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|device| device["device_id"] == assistant_id)
        .unwrap()
        .clone();
    assert_eq!(shown["kind"], "mcp");
    assert_eq!(
        shown["policy"],
        assistant_policy(&["camera.list", "camera.remove"])
    );
    assert!(shown["first_added_at"].is_u64());

    // A method of its policy goes to the handler, as the assistant.
    let request = browser_request(&node, &assistant, "camera.list", &request_id(1), &json!({}));
    let devices::Routed::Handle { actor, reply, .. } = node.route_portal_request(&request) else {
        panic!("camera.list did not go to the handler");
    };
    assert_eq!(actor.kind, DeviceKind::Mcp);
    let grant = actor.mcp.clone().expect("a grant");
    assert_eq!(grant.label, "Kitchen assistant");
    assert_eq!(grant.source, crate::cloud::mcp_policy::McpSource::Cloud);
    // The handler's refusal keeps its code in the sealed answer.
    let refusal = crate::cloud::mcp_policy::Refusal::new(
        crate::cloud::mcp_policy::CONFIRMATION_REQUIRED,
        "confirm it",
    );
    let answer = node
        .seal_portal_answer(&reply, &Err(refusal.to_string()))
        .unwrap();
    let opened = open_browser_reply(&request, &answer);
    assert_eq!(opened["code"], "confirmation_required");

    // Refused before it runs: not in its policy, never for an assistant,
    // or a field it may not send.
    for (n, method, params, code) in [
        (2, "events.list", json!({}), "policy_denied"),
        (3, "config.get", json!({}), "not_allowed"),
        (4, "devices.list", json!({}), "not_allowed"),
        (5, "camera.list", json!({"all": true}), "field_not_allowed"),
    ] {
        let request = browser_request(&node, &assistant, method, &request_id(n), &params);
        let reply = route_sealed(&node, &request);
        assert_eq!(reply["ok"], false, "{method}");
        assert_eq!(reply["code"], code, "{method}");
    }

    // A browser's refusal from the handler is still `refused`.
    let viewer = browser_key(71);
    pair_browser(&node, &viewer, BROWSER_USER, DeviceRole::Viewer);
    let request = browser_request(&node, &viewer, "events.list", &request_id(6), &json!({}));
    let devices::Routed::Handle { actor, reply, .. } = node.route_portal_request(&request) else {
        panic!("events.list did not go to the handler");
    };
    assert!(actor.mcp.is_none());
    let answer = node
        .seal_portal_answer(&reply, &Err("confirmation_required: no".into()))
        .unwrap();
    assert_eq!(open_browser_reply(&request, &answer)["code"], "refused");

    audit.flush().await;
    let refused: Vec<_> = audit_entries(&audit_db)
        .into_iter()
        .filter(|entry| entry.action == "assistant_request")
        .collect();
    assert_eq!(refused.len(), 4);
    for entry in &refused {
        assert_eq!(entry.actor, format!("mcp:{assistant_id}"));
        assert_eq!(entry.source, "cloud");
        assert_eq!(entry.result, "failed");
        assert!(
            entry.details.contains("Kitchen assistant"),
            "{}",
            entry.details
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_expired_assistant_is_told_so_and_a_local_one_has_the_same_checks() {
    let (node, dir, _db) = linked_with_db("assistant-expired", None);
    let assistant = browser_key(72);
    let assistant_id = device_trust::device_id(&public_of(&assistant));
    add_assistant(&node, &assistant, &["camera.list"], system_secs() + 2);
    let params = serde_json::Map::new();
    let local = |method: &str, ahead: u64| {
        node.with_devices(|devices, link, now, at| {
            devices.admit_local_assistant(link, &assistant_id, method, &params, now + ahead, at)
        })
        .unwrap()
    };
    let admitted = local("camera.list", 0).unwrap();
    assert_eq!(
        admitted.mcp.unwrap().source,
        crate::cloud::mcp_policy::McpSource::Local
    );
    assert_eq!(local("config.get", 0).unwrap_err().code, "not_allowed");
    assert_eq!(local("camera.update", 0).unwrap_err().code, "policy_denied");
    assert_eq!(local("camera.list", 10).unwrap_err().code, "device_expired");
    let unknown = node
        .with_devices(|devices, link, now, at| {
            devices.admit_local_assistant(link, "nobody", "camera.list", &params, now, at)
        })
        .unwrap();
    assert_eq!(unknown.unwrap_err().code, "not_allowed");

    // Through the cloud, once it has expired.
    std::thread::sleep(Duration::from_secs(3));
    let request = browser_request(&node, &assistant, "camera.list", &request_id(1), &json!({}));
    let reply = route_sealed(&node, &request);
    assert_eq!(reply["code"], "device_expired");

    // A policy changed at the recorder, and refused when it is not one.
    let set = |policy: Value| {
        let params = json!({"device_id": assistant_id, "policy": policy});
        let params = params.as_object().unwrap().clone();
        node.with_devices(|devices, link, now, at| devices.set_policy(link, &params, now, at))
            .unwrap()
    };
    assert_eq!(
        set(assistant_policy(&["camera.list", "events.list"])).unwrap()["result"],
        "accept"
    );
    assert!(set(json!({"v": 1})).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_local_assistant_needs_a_policy_and_at_most_30_days() {
    let (node, dir, _db) = linked_with_db("assistant-local-add", None);
    let assistant = browser_key(73);
    let add = |extra: Value| {
        let mut params = json!({
            "pub": device_trust::wire::b64(&public_of(&assistant)),
            "label": "Kitchen assistant",
            "policy": assistant_policy(&["camera.list"]),
        });
        for (key, value) in extra.as_object().unwrap() {
            if value.is_null() {
                params.as_object_mut().unwrap().remove(key);
            } else {
                params[key] = value.clone();
            }
        }
        let params = params.as_object().unwrap().clone();
        node.with_devices(|devices, link, now, at| devices.add_assistant(link, &params, now, at))
            .unwrap()
    };
    assert!(add(json!({})).is_err(), "an expiry is needed");
    assert!(add(json!({"expires_in_days": 31})).is_err());
    assert!(add(json!({"expires_in_days": 0})).is_err());
    assert!(add(json!({"expires_in_days": 1, "expires_at": system_secs() + 60})).is_err());
    assert!(add(json!({"expires_in_days": 1, "policy": null})).is_err());
    assert!(add(json!({"expires_in_days": 1, "policy": {"v": 2}})).is_err());
    assert!(add(json!({"expires_in_days": 1, "role": "superuser"})).is_err());
    let added = add(json!({"expires_in_days": 30})).unwrap();
    assert_eq!(added["result"], "accept");
    let record = node
        .with_devices(|devices, _, _, _| {
            devices
                .log()
                .unwrap()
                .state()
                .lookup_listed_device(&public_of(&assistant))
                .cloned()
        })
        .unwrap()
        .unwrap();
    assert_eq!(record.kind, DeviceKind::Mcp);
    assert_eq!(record.role, Some(DeviceRole::Viewer));
    assert_eq!(record.user_id, "local");
    assert_eq!(record.expires_at, added["expires_at"].as_u64());
    fs::remove_dir_all(dir).unwrap();
}
