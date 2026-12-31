// Regression tests through the real IPC accounts gate. State and recordings
// are isolated; no camera connection or export worker is started.
use super::NOT_ALLOWED;

fn security_handler(name: &str) -> (Arc<RwLock<AppState>>, RpcHandler, std::path::PathBuf) {
    use crate::accounts::{AccountsConfig, LocalUser, PasswordHash, Role};
    let mut config = config_with_camera("cam-1", "rtsp://127.0.0.1:1/a");
    let mut other = nw_core::camera::CameraConfig::new("Other", "rtsp://127.0.0.1:1/b");
    other.id = "cam-2".into();
    config.cameras.push(other);
    let password = PasswordHash::new("password-1").unwrap();
    config.accounts = AccountsConfig {
        enabled: true,
        users: [
            ("admin", Role::Admin, vec![]),
            ("viewer", Role::Viewer, vec!["cam-1".into()]),
            ("operator", Role::Operator, vec!["cam-1".into()]),
            ("all", Role::Viewer, vec![]),
        ]
        .into_iter()
        .map(|(username, role, cameras)| LocalUser {
            username: username.into(),
            role,
            cameras,
            password: password.clone(),
            two_step: None,
        })
        .collect(),
        ..Default::default()
    };
    let path = test_config_path(name);
    let state = Arc::new(RwLock::new(AppState::with_database(
        config,
        path.clone(),
        HwAccelKind::Software,
        crate::db::connection::open_in_memory().unwrap(),
    )));
    let handler = RpcHandler::new(Arc::clone(&state), test_viewer_manager(), test_aggregator());
    (state, handler, path)
}

async fn security_login(handler: &RpcHandler, username: &str) -> String {
    let response = dispatch(
        handler,
        "auth.login",
        json!({"username":username,"password":"password-1"}),
    )
    .await;
    response["result"]["token"].as_str().unwrap().into()
}

async fn security_call(handler: &RpcHandler, token: &str, method: &str, params: Value) -> Value {
    handler
        .dispatch_gated(
            json!({"jsonrpc":"2.0","id":1,"session":token,"method":method,"params":params}),
            IpcTransport::Protected,
        )
        .await
}

#[tokio::test]
async fn security_event_ids_are_authorized_before_reads_and_mutations() {
    use crate::events::NewEvent;
    use nw_core::event::{EventKind, EventSource};
    let (state, handler, path) = security_handler("event-authorization");
    let hub = Arc::clone(&state.read().await.events);
    let own = hub.start(
        NewEvent::new(Some("cam-1".into()), EventKind::Bookmark, EventSource::User).kept(true),
    );
    let other = hub.start(
        NewEvent::new(Some("cam-2".into()), EventKind::Bookmark, EventSource::User).kept(true),
    );
    let global = hub.start(NewEvent::new(
        None,
        EventKind::BackendStarted,
        EventSource::System,
    ));
    let viewer = security_login(&handler, "viewer").await;
    let operator = security_login(&handler, "operator").await;
    for method in ["events.get", "events.thumbnail"] {
        let denied = security_call(
            &handler,
            &viewer,
            method,
            json!({"id":other.id,"camera_id":"cam-1"}),
        )
        .await;
        assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{method}: {denied}");
    }
    assert_eq!(
        security_call(&handler, &viewer, "events.get", json!({"id":own.id})).await["result"]["id"],
        own.id
    );
    assert_eq!(
        security_call(&handler, &viewer, "events.get", json!({"id":global.id})).await["result"]
            ["id"],
        global.id
    );
    let denied = security_call(
        &handler,
        &operator,
        "events.update_bookmark",
        json!({"id":other.id,"kept":false,"note":"changed"}),
    )
    .await;
    assert_eq!(denied["error"]["code"], NOT_ALLOWED);
    let denied = security_call(
        &handler,
        &viewer,
        "events.acknowledge",
        json!({"ids":[own.id,other.id]}),
    )
    .await;
    assert_eq!(denied["error"]["code"], NOT_ALLOWED);
    let untouched = dispatch(&handler, "events.get", json!({"id":other.id})).await;
    assert_eq!(untouched["result"]["kept"], true);
    assert_eq!(untouched["result"]["acknowledged"], false);
    assert_eq!(
        dispatch(&handler, "events.get", json!({"id":own.id})).await["result"]["acknowledged"],
        false,
        "a mixed batch must have no partial side effects"
    );
    let allowed = security_call(
        &handler,
        &operator,
        "events.update_bookmark",
        json!({"id":own.id,"kept":false}),
    )
    .await;
    assert_eq!(allowed["result"]["id"], own.id, "{allowed}");
    assert!(!allowed["result"]["kept"].as_bool().unwrap_or(false));
    let allowed = security_call(
        &handler,
        &viewer,
        "events.acknowledge",
        json!({"ids":[own.id]}),
    )
    .await;
    assert_eq!(allowed["result"]["changed"], 1);
    let all = security_login(&handler, "all").await;
    assert_eq!(
        security_call(&handler, &all, "events.get", json!({"id":other.id})).await["result"]["id"],
        other.id
    );
    let admin = security_login(&handler, "admin").await;
    let allowed = security_call(
        &handler,
        &admin,
        "events.update_bookmark",
        json!({"id":other.id,"kept":false}),
    )
    .await;
    assert_eq!(allowed["result"]["id"], other.id, "{allowed}");
    assert!(!allowed["result"]["kept"].as_bool().unwrap_or(false));
    teardown(&state, &path).await;
}

#[tokio::test]
async fn security_export_jobs_are_filtered_and_authorized_by_their_stored_camera() {
    let (state, handler, path) = security_handler("export-authorization");
    let exports = Arc::clone(&state.read().await.exports);
    let own = crate::export::testing::running_job(&exports, "cam-1");
    let other = crate::export::testing::running_job(&exports, "cam-2");
    let operator = security_login(&handler, "operator").await;
    let listed = security_call(&handler, &operator, "export.list", json!({})).await;
    assert_eq!(listed["result"].as_array().unwrap().len(), 1);
    assert_eq!(listed["result"][0]["job_id"], own);
    assert!(!listed.to_string().contains(&other));
    for method in ["export.status", "export.cancel"] {
        let denied = security_call(
            &handler,
            &operator,
            method,
            json!({"job_id":other,"camera_id":"cam-1"}),
        )
        .await;
        assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{method}: {denied}");
    }
    assert!(!crate::export::testing::cancel_requested(&exports, &other));
    assert_eq!(
        security_call(&handler, &operator, "export.status", json!({"job_id":own})).await["result"]
            ["camera_id"],
        "cam-1"
    );
    assert_eq!(
        security_call(&handler, &operator, "export.cancel", json!({"job_id":own})).await["result"]
            ["cancelled"],
        true
    );
    assert!(crate::export::testing::cancel_requested(&exports, &own));
    let admin = security_login(&handler, "admin").await;
    assert_eq!(
        security_call(&handler, &admin, "export.list", json!({})).await["result"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        security_call(&handler, &admin, "export.cancel", json!({"job_id":other})).await["result"]
            ["cancelled"],
        true
    );
    teardown(&state, &path).await;
}

#[tokio::test]
async fn security_recording_and_wall_methods_respect_the_camera_limit() {
    // Vulnerability checklist R4: these name their camera as `id` (or in a
    // list), which the camera limit did not read.
    let (state, handler, path) = security_handler("recording-camera-limit");
    let operator = security_login(&handler, "operator").await;
    let viewer = security_login(&handler, "viewer").await;
    for (token, method, params) in [
        (&operator, "recording.stop", json!({"id": "cam-2"})),
        (&operator, "recording.start", json!({"id": "cam-2"})),
        (&viewer, "recording.list_segments", json!({"id": "cam-2"})),
        (
            &operator,
            "camera.set_positions",
            json!([{"id": "cam-1", "wall_position": {"page": 0, "row": 0, "col": 0}},
                   {"id": "cam-2", "wall_position": {"page": 0, "row": 0, "col": 1}}]),
        ),
    ] {
        let denied = security_call(&handler, token, method, params).await;
        assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{method}: {denied}");
    }
    assert!(
        state.read().await.config.cameras[1].wall_position.is_none(),
        "the other camera was not moved"
    );
    let own = security_call(&handler, &viewer, "recording.list_segments", json!({"id": "cam-1"})).await;
    assert!(own.get("error").is_none(), "{own}");
    let placed = security_call(
        &handler,
        &operator,
        "camera.set_positions",
        json!([{"id": "cam-1", "wall_position": {"page": 0, "row": 0, "col": 0}}]),
    )
    .await;
    assert!(placed.get("error").is_none(), "{placed}");
    teardown(&state, &path).await;
}

#[tokio::test]
async fn security_talk_and_status_reads_respect_the_camera_limit() {
    // Checklist "Recorder local": talk.status/stop skipped the camera limit,
    // and status reads (open without sign-in) were never filtered.
    let (state, handler, path) = security_handler("talk-status-limit");
    let operator = security_login(&handler, "operator").await;
    let talk = Arc::clone(&state.read().await.talk);
    talk.pretend_talking("cam-2", "someone");
    let status = security_call(&handler, &operator, "talk.status", json!({})).await;
    assert!(status["result"].is_null(), "{status}");
    let stop = security_call(&handler, &operator, "talk.stop", json!({"client_id": "someone"})).await;
    assert_eq!(stop["error"]["code"], NOT_ALLOWED, "{stop}");
    assert!(talk.status().is_some(), "the other camera's talk went on");
    talk.pretend_talking("cam-1", "mine");
    let status = security_call(&handler, &operator, "talk.status", json!({})).await;
    assert_eq!(status["result"]["camera_id"], "cam-1");
    let stop = security_call(&handler, &operator, "talk.stop", json!({"client_id": "mine"})).await;
    assert!(stop.get("error").is_none(), "{stop}");

    {
        let mut st = state.write().await;
        st.pretend_camera_state("cam-1", "streaming");
        st.pretend_camera_state("cam-2", "streaming");
    }
    let all = security_call(&handler, &operator, "camera.status_all", json!({})).await;
    let cameras = all["result"].as_object().cloned().unwrap_or_default();
    assert!(cameras.contains_key("cam-1") && !cameras.contains_key("cam-2"), "{all}");
    let anonymous = dispatch(&handler, "camera.status_all", json!({})).await;
    assert!(anonymous["result"].as_object().is_some_and(|m| m.contains_key("cam-2")), "{anonymous}");
    teardown(&state, &path).await;
}

#[tokio::test]
async fn security_an_operator_exports_only_to_the_default_folder() {
    let (state, handler, path) = security_handler("export-path");
    let operator = security_login(&handler, "operator").await;
    let admin = security_login(&handler, "admin").await;
    let outside = std::env::temp_dir().join("nw-operator-chosen.mp4");
    let params = json!({"camera_id": "cam-1", "start_ms": 0, "end_ms": 5,
        "path": outside.to_string_lossy()});
    let denied = security_call(&handler, &operator, "export.start", params.clone()).await;
    assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{denied}");
    // An administrator's own path passes the gate (then finds no recordings).
    let admin_call = security_call(&handler, &admin, "export.start", params).await;
    assert_ne!(admin_call["error"]["code"], NOT_ALLOWED, "{admin_call}");
    teardown(&state, &path).await;
}

#[tokio::test]
async fn config_get_never_carries_two_step_data() {
    use super::SIGN_IN_REQUIRED;
    let (state, handler, path) = security_handler("two-step-config");
    // Its own folder: the two-step key file is made next to the configuration.
    let dir = std::env::temp_dir().join(format!("nw-two-step-gate-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    state.write().await.config_path = dir.join("config.json");
    let totp = |secret: &[u8], at: u64| {
        totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 0, 30, secret.to_vec())
            .unwrap()
            .generate(at)
    };
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let admin = security_login(&handler, "admin").await;
    let anonymous = handler
        .dispatch_gated(
            json!({"jsonrpc":"2.0","id":1,"method":"auth.two_step_begin",
                   "params":{"token":admin,"password":"password-1"}}),
            IpcTransport::Protected,
        )
        .await;
    assert_eq!(anonymous["error"]["code"], SIGN_IN_REQUIRED, "needs a session");
    let begun = security_call(
        &handler,
        &admin,
        "auth.two_step_begin",
        json!({"token":admin,"password":"password-1"}),
    )
    .await;
    let base32 = begun["result"]["secret"].as_str().unwrap().to_owned();
    let secret = base32::decode(base32::Alphabet::Rfc4648 { padding: false }, &base32).unwrap();
    let confirmed = security_call(
        &handler,
        &admin,
        "auth.two_step_confirm",
        json!({"token":admin,"code":totp(&secret, now())}),
    )
    .await;
    assert_eq!(confirmed["result"]["recovery_codes"].as_array().unwrap().len(), 10);
    // The code step needs no session: only the challenge.
    let open = |method: &str, params: Value| {
        handler.dispatch_gated(
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
            IpcTransport::Protected,
        )
    };
    let login = open(
        "auth.login",
        json!({"username":"admin","password":"password-1","two_step":true}),
    )
    .await;
    let challenge = login["result"]["two_step"]["challenge"].as_str().unwrap().to_owned();
    let signed_in = open(
        "auth.login_code",
        json!({"challenge":challenge,"code":totp(&secret, now() + 30)}),
    )
    .await;
    let token = signed_in["result"]["token"].as_str().unwrap().to_owned();
    let config = security_call(&handler, &token, "config.get", json!({})).await;
    let text = config["result"].to_string();
    assert!(config["result"].is_object(), "{config}");
    for hidden in [base32.as_str(), "two_step", "nonce", "recovery", "accounts"] {
        assert!(!text.contains(hidden), "{hidden} in config.get");
    }
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn audit_methods_are_admin_only() {
    let (state, handler, path) = security_handler("audit-admin-only");
    let admin = security_login(&handler, "admin").await;
    for (user, role) in [("viewer", "viewer"), ("operator", "operator")] {
        let token = security_login(&handler, user).await;
        for method in ["audit.list", "audit.export"] {
            let denied = security_call(&handler, &token, method, json!({})).await;
            assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{method}: {denied}");
            assert_eq!(
                denied["error"]["message"],
                format!("Your account ({role}) may not do this")
            );
        }
    }
    let listed = security_call(&handler, &admin, "audit.list", json!({})).await;
    let exported = security_call(&handler, &admin, "audit.export", json!({})).await;
    state.write().await.stop_all();
    let _ = std::fs::remove_file(&path);
    let actions: Vec<_> = listed["result"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(actions.iter().filter(|a| *a == "sign_in_ok").count(), 3);
    assert!(exported["result"]["csv"].as_str().unwrap().starts_with("id,time_utc,"));
}

#[tokio::test]
async fn security_an_operator_verifies_only_in_the_default_folder() {
    let (state, handler, path) = security_handler("export-verify");
    let operator = security_login(&handler, "operator").await;
    let admin = security_login(&handler, "admin").await;
    let outside = std::env::temp_dir().join("nw-operator-chosen.mp4");
    let params = json!({"path": outside.to_string_lossy()});
    let denied = security_call(&handler, &operator, "export.verify", params.clone()).await;
    assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{denied}");
    let missing = security_call(&handler, &operator, "export.verify", json!({})).await;
    assert_eq!(missing["error"]["code"], NOT_ALLOWED, "{missing}");
    // An administrator may check any file (this one has no manifest).
    let checked = security_call(&handler, &admin, "export.verify", params).await;
    assert_eq!(checked["result"]["status"], "unsigned", "{checked}");
    teardown(&state, &path).await;
}

#[tokio::test]
async fn security_floor_plans_are_changed_by_admins_and_shown_per_camera() {
    use base64::Engine as _;
    let (state, handler, path) = security_handler("floor-plans");
    // The plans folder sits beside the config: give this test its own.
    let root = std::env::temp_dir().join(format!("nw-floor-access-{}", uuid::Uuid::new_v4()));
    state.write().await.config_path = root.join("config.json");
    let admin = security_login(&handler, "admin").await;
    let viewer = security_login(&handler, "viewer").await;
    let operator = security_login(&handler, "operator").await;
    let image =
        base64::engine::general_purpose::STANDARD.encode(crate::floor_plans::tests::png(64, 32));
    let add = json!({"name": "Ground", "image_b64": image});
    for token in [&viewer, &operator] {
        let refused = security_call(&handler, token, "floor_plans.add", add.clone()).await;
        assert_eq!(refused["error"]["code"], NOT_ALLOWED, "{refused}");
    }
    let mut ids = Vec::new();
    for (name, camera) in [("Shared", "cam-1"), ("Other", "cam-2")] {
        let plan = security_call(
            &handler,
            &admin,
            "floor_plans.add",
            json!({"name": name, "image_b64": image}),
        )
        .await;
        let id = plan["result"]["id"].as_str().unwrap().to_owned();
        let markers = json!({"id": id, "markers": [{"camera_id": camera, "x": 0.5, "y": 0.5}]});
        let placed = security_call(&handler, &admin, "floor_plans.update", markers.clone()).await;
        assert!(placed.get("result").is_some(), "{placed}");
        let refused = security_call(&handler, &operator, "floor_plans.update", markers).await;
        assert_eq!(refused["error"]["code"], NOT_ALLOWED);
        ids.push(id);
    }
    let listed = security_call(&handler, &viewer, "floor_plans.list", json!({})).await;
    let plans = listed["result"]["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0]["name"], "Shared");
    let own = security_call(
        &handler,
        &viewer,
        "floor_plans.image",
        json!({"id": ids[0]}),
    )
    .await;
    assert!(own["result"]["data_b64"].is_string(), "{own}");
    let other = security_call(
        &handler,
        &viewer,
        "floor_plans.image",
        json!({"id": ids[1]}),
    )
    .await;
    assert_eq!(other["error"]["code"], NOT_ALLOWED);
    assert!(other.get("result").is_none());
    let removed = security_call(
        &handler,
        &viewer,
        "floor_plans.remove",
        json!({"id": ids[0]}),
    )
    .await;
    assert_eq!(removed["error"]["code"], NOT_ALLOWED);
    let everything = security_call(&handler, &admin, "floor_plans.list", json!({})).await;
    assert_eq!(everything["result"]["plans"].as_array().unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn security_restreaming_is_changed_by_admins_and_shown_per_camera() {
    let (state, handler, path) = security_handler("restream");
    let admin = security_login(&handler, "admin").await;
    let viewer = security_login(&handler, "viewer").await;
    let operator = security_login(&handler, "operator").await;
    let all = security_login(&handler, "all").await;
    let update = json!({"config": {
        "enabled": false, "port": 9554,
        "access": {"require_login": true, "username": "tv-login", "password": "rtsp-secret"}
    }});
    let stream = json!({"stream": {"name": "Shop", "kind": "smart", "cameras": ["cam-1", "cam-2"],
        "access": {"mode": "own", "username": "shop-login", "password": "shop-secret"}}});
    for token in [&viewer, &operator, &all] {
        let refused = security_call(&handler, token, "restream.update", update.clone()).await;
        assert_eq!(refused["error"]["code"], NOT_ALLOWED, "{refused}");
        for method in ["restream.add_stream", "restream.update_stream", "restream.remove_stream"] {
            let refused = security_call(&handler, token, method, stream.clone()).await;
            assert_eq!(refused["error"]["code"], NOT_ALLOWED, "{method}: {refused}");
        }
    }
    assert!(state.read().await.config.restream.is_default(), "nothing changed");
    let added = security_call(&handler, &admin, "restream.add_stream", stream).await;
    assert_eq!(added["result"]["streams"][0]["access"]["username"], "shop-login", "{added}");
    let saved = security_call(&handler, &admin, "restream.update", update).await;
    assert_eq!(saved["result"]["config"]["port"], 9554, "{saved}");
    assert_eq!(saved["result"]["config"]["access"]["username"], "tv-login");

    // A viewer limited to cam-1: only its addresses, no composite view.
    let limited = security_call(&handler, &viewer, "restream.get", json!({})).await;
    let result = &limited["result"];
    assert_eq!(result["urls"]["views"], json!([]), "{limited}");
    let cameras: Vec<&str> = result["urls"]["cameras"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["camera_id"].as_str().unwrap())
        .collect();
    assert_eq!(cameras, ["cam-1"]);
    assert_eq!(result["status"]["streams"], json!([]));
    let text = limited.to_string();
    for hidden in ["tv-login", "rtsp-secret", "cam-2", "/views/", "Shop", "shop-login"] {
        assert!(!text.contains(hidden), "{hidden} in {text}");
    }
    let status = security_call(&handler, &viewer, "restream.status", json!({})).await;
    assert_eq!(status["result"]["streams"], json!([]), "{status}");

    // A viewer of every camera: every address, but not the login's name.
    let everything = security_call(&handler, &all, "restream.get", json!({})).await;
    let result = &everything["result"];
    assert_eq!(result["urls"]["views"].as_array().unwrap().len(), 1);
    assert_eq!(result["urls"]["cameras"].as_array().unwrap().len(), 2);
    assert_eq!(result["streams"][0]["name"], "Shop");
    for hidden in ["tv-login", "shop-login"] {
        assert!(!everything.to_string().contains(hidden), "{hidden}");
    }
    teardown(&state, &path).await;
}

#[tokio::test]
async fn recording_proof_methods_are_admin_only() {
    let (state, handler, path) = security_handler("recording-proof-admin-only");
    let admin = security_login(&handler, "admin").await;
    let methods = [
        ("recording.proof.config.get", json!({})),
        ("recording.proof.config.set", json!({"enabled": true})),
        ("recording.proof.start", json!({"check_clocks": false})),
        ("recording.proof.status", json!({})),
        ("recording.proof.cancel", json!({})),
        ("recording.proof.last_report", json!({})),
        ("recording.proof.send_digest", json!({})),
    ];
    for (user, role) in [("viewer", "viewer"), ("all", "viewer"), ("operator", "operator")] {
        let token = security_login(&handler, user).await;
        for (method, params) in &methods {
            let denied = security_call(&handler, &token, method, params.clone()).await;
            assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{method}: {denied}");
            assert_eq!(
                denied["error"]["message"],
                format!("Your account ({role}) may not do this")
            );
        }
    }
    assert!(!state.read().await.config.daily_proof.enabled, "refused changes nothing");
    let read = security_call(&handler, &admin, "recording.proof.config.get", json!({})).await;
    assert_eq!(read["result"]["config"]["send_time"], "08:00", "{read}");
    let saved = security_call(
        &handler,
        &admin,
        "recording.proof.config.set",
        json!({"enabled": true}),
    )
    .await;
    assert_eq!(saved["result"]["config"]["enabled"], true, "{saved}");
    let started = security_call(
        &handler,
        &admin,
        "recording.proof.start",
        json!({"check_clocks": false, "verify_playback": false}),
    )
    .await;
    assert!(started["result"]["job_id"].is_u64(), "{started}");
    let status = security_call(&handler, &admin, "recording.proof.status", json!({})).await;
    assert!(status["result"]["job"].is_object(), "{status}");
    state.write().await.stop_all();
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn security_recording_coverage_is_for_viewers_of_that_camera() {
    // Coverage reads segments and recorder-wide events: any viewer of the
    // camera may read it, a camera-limited user only for their cameras.
    let (state, handler, path) = security_handler("coverage-camera-limit");
    assert_eq!(
        crate::accounts::access::required_role("playback.get_coverage"),
        crate::accounts::Role::Viewer
    );
    let params = |camera: &str| json!({"camera_id": camera, "start_ms": 0, "end_ms": 60_000});
    let viewer = security_login(&handler, "viewer").await;
    let own = security_call(&handler, &viewer, "playback.get_coverage", params("cam-1")).await;
    assert_eq!(own["result"]["camera_id"], "cam-1", "{own}");
    let other = security_call(&handler, &viewer, "playback.get_coverage", params("cam-2")).await;
    assert_eq!(other["error"]["code"], NOT_ALLOWED, "{other}");
    let all = security_login(&handler, "all").await;
    let any = security_call(&handler, &all, "playback.get_coverage", params("cam-2")).await;
    assert_eq!(any["result"]["camera_id"], "cam-2", "{any}");
    teardown(&state, &path).await;
}

/// Picture health: viewers read status (only their cameras' and their
/// cameras' pictures), operators ask for checks, only admins confirm a view
/// or change the settings.
#[tokio::test]
async fn security_picture_health_follows_roles_and_camera_limits() {
    let (_state, handler, path) = security_handler("picture-health");
    let viewer = security_login(&handler, "viewer").await;
    let operator = security_login(&handler, "operator").await;
    let admin = security_login(&handler, "admin").await;
    let status = security_call(&handler, &viewer, "picture_health.status", json!({})).await;
    let cameras = status["result"]["cameras"].as_object().unwrap();
    assert!(cameras.contains_key("cam-1"), "{status}");
    assert!(!cameras.contains_key("cam-2"), "{status}");
    let own = security_call(
        &handler,
        &viewer,
        "picture_health.status",
        json!({"camera_id": "cam-1", "pictures": true}),
    )
    .await;
    assert!(own["result"]["cameras"]["cam-1"].is_object(), "{own}");
    for method in ["picture_health.status", "picture_health.check_now"] {
        let denied = security_call(
            &handler,
            &operator,
            method,
            json!({"camera_id": "cam-2", "pictures": true}),
        )
        .await;
        assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{method}: {denied}");
    }
    for method in [
        "picture_health.check_now",
        "picture_health.set_reference",
        "picture_health.configure",
    ] {
        let denied = security_call(&handler, &viewer, method, json!({"camera_id": "cam-1"})).await;
        assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{method}: {denied}");
    }
    let on = security_call(
        &handler,
        &admin,
        "picture_health.configure",
        json!({"enabled": true}),
    )
    .await;
    assert_eq!(on["result"]["settings"]["enabled"], true, "{on}");
    let asked = security_call(
        &handler,
        &operator,
        "picture_health.check_now",
        json!({"camera_id": "cam-1"}),
    )
    .await;
    assert_eq!(asked["result"]["queued"], true, "{asked}");
    for method in ["picture_health.set_reference", "picture_health.configure"] {
        let denied = security_call(&handler, &operator, method, json!({"camera_id": "cam-1"})).await;
        assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{method}: {denied}");
    }
    let confirmed = security_call(
        &handler,
        &admin,
        "picture_health.set_reference",
        json!({"camera_id": "cam-2"}),
    )
    .await;
    assert_eq!(confirmed["result"]["queued"], true, "{confirmed}");
    let all = security_call(&handler, &admin, "picture_health.status", json!({})).await;
    assert_eq!(all["result"]["cameras"].as_object().unwrap().len(), 2);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn the_retention_forecast_is_a_cached_read_for_admins_only() {
    use crate::recording::retention_forecast::model;
    let (state, handler, path) = security_handler("retention-forecast");
    // Before the first background measurement: not available, nothing measured.
    let first = dispatch(&handler, "storage.retention_forecast", json!({})).await;
    assert_eq!(first["result"]["available"], false, "{first}");

    // A forecast in the cache is answered as it is: the (empty) index is not
    // read again.
    let now = crate::events::now_ms();
    let camera = |id: &str| model::CameraFacts {
        id: id.into(),
        name: id.into(),
        oldest_ms: Some(now - 20 * model::DAY_MS),
        local_bytes: 200 * model::GIB,
        days: vec![10 * model::GIB; model::DAY_BUCKETS],
        group: Some(0),
        ..model::CameraFacts::default()
    };
    let facts = model::Facts {
        now_ms: now,
        threshold_percent: 90,
        grid: model::DayGrid::new(now, model::DAY_BUCKETS, &|_| 0),
        cameras: vec![camera("cam-1")],
        groups: vec![vec![0]],
        drives: vec![model::DriveFacts {
            paths: vec!["/rec".into()],
            total: 1000 * model::GIB,
            available: 800 * model::GIB,
            recorded: 200 * model::GIB,
            stuck: false,
        }],
        archive: None,
    };
    let cache = Arc::clone(&state.read().await.retention_forecast);
    cache.set(model::forecast(&facts, &|_| 0));
    let a = dispatch(&handler, "storage.retention_forecast", json!({})).await;
    let b = dispatch(&handler, "storage.retention_forecast", json!({})).await;
    assert_eq!(a["result"]["available"], true, "{a}");
    assert_eq!(a["result"]["computed_at"], now);
    assert_eq!(a["result"]["computed_at"], b["result"]["computed_at"]);
    assert_eq!(a["result"]["overall"]["bytes"], 200 * model::GIB);
    assert_eq!(a["result"]["warnings"], json!([]));

    // A target saved through config.set applies at once to the cached forecast.
    let set = dispatch(
        &handler,
        "config.set",
        json!({"recording": {"retention_target": {"days": 120, "cameras": {"cam-1": 30}}}}),
    )
    .await;
    assert_eq!(set["result"]["ok"], true, "{set}");
    let got = dispatch(&handler, "config.get", json!({})).await;
    assert_eq!(
        got["result"]["recording"]["retention_target"],
        json!({"days": 120, "cameras": {"cam-1": 30}})
    );
    let warned = dispatch(&handler, "storage.retention_forecast", json!({})).await;
    let warnings = warned["result"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warned}");
    assert!(warnings[0].as_str().unwrap().starts_with("You asked for 120 days"));
    assert_eq!(warned["result"]["target_days"], 120);
    assert_eq!(warned["result"]["cameras"][0]["target_days"], 30);
    // A bad target is refused and changes nothing.
    let bad = dispatch(
        &handler,
        "config.set",
        json!({"recording": {"retention_target": {"days": 0}}}),
    )
    .await;
    assert!(bad.get("error").is_some(), "{bad}");
    assert_eq!(
        state.read().await.config.recording.retention_target.days,
        Some(120)
    );

    // Storage information is for admins, like storage.list.
    for user in ["viewer", "operator", "all"] {
        let token = security_login(&handler, user).await;
        let denied = security_call(&handler, &token, "storage.retention_forecast", json!({})).await;
        assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{user}: {denied}");
    }
    let admin = security_login(&handler, "admin").await;
    let allowed = security_call(&handler, &admin, "storage.retention_forecast", json!({})).await;
    assert_eq!(allowed["result"]["available"], true, "{allowed}");
    let anonymous = handler
        .dispatch_gated(
            json!({"jsonrpc":"2.0","id":1,"method":"storage.retention_forecast","params":{}}),
            IpcTransport::Protected,
        )
        .await;
    assert!(anonymous.get("error").is_some(), "needs a sign-in: {anonymous}");
    assert_eq!(
        crate::accounts::access::required_role("storage.retention_forecast"),
        crate::accounts::Role::Admin
    );
    let _ = std::fs::remove_file(path);
}

/// Disk space is seen and freed by admins only; the request is checked, and
/// what was removed is in the audit log.
#[tokio::test]
async fn disk_space_is_for_admins_and_a_removal_is_audited() {
    let (state, handler, path) = security_handler("disk-use");
    let methods = ["disk_use.get", "disk_use.clear", "disk_use.cancel"];
    for user in ["viewer", "operator"] {
        let token = security_login(&handler, user).await;
        for method in methods {
            let denied = security_call(&handler, &token, method, json!({})).await;
            assert_eq!(denied["error"]["code"], NOT_ALLOWED, "{user}: {denied}");
        }
    }
    let admin = security_login(&handler, "admin").await;
    let first = security_call(&handler, &admin, "disk_use.get", json!({})).await;
    assert!(first["result"]["items"].is_array(), "{first}");
    for bad in [
        json!({}),
        json!({"items": [], "older_than_months": 1}),
        json!({"items": ["recordings"], "older_than_months": 1}),
        json!({"items": ["audit"], "older_than_months": 1}),
        json!({"items": ["logs"]}),
        json!({"items": ["logs"], "older_than_months": -1}),
        json!({"items": ["logs"], "older_than_months": 121}),
    ] {
        let refused = security_call(&handler, &admin, "disk_use.clear", bad.clone()).await;
        assert!(refused.get("error").is_some(), "{bad}: {refused}");
    }
    let cleared = security_call(
        &handler,
        &admin,
        "disk_use.clear",
        json!({"items": ["logs"], "older_than_months": 3}),
    )
    .await;
    assert_eq!(cleared["result"]["job"]["items"], json!(["logs"]), "{cleared}");
    let entries = security_call(
        &handler,
        &admin,
        "audit.list",
        json!({"action": "disk_space_freed"}),
    )
    .await;
    let entries = entries["result"]["entries"].as_array().unwrap();
    assert_eq!(entries[0]["actor"], "admin");
    assert_eq!(entries[0]["result"], "ok", "{}", entries[0]);
    assert_eq!(entries[0]["target"], "logs");
    let _ = std::fs::remove_dir_all(state.read().await.config_path.with_extension("places"));
    let _ = std::fs::remove_file(path);
}
