use super::*;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc as StdArc, Mutex as StdMutex};
use std::thread;

const NODE_AUTH_FIXTURE: &str = include_str!("fixtures/node-auth-v1.json");
const ENROLLMENT_FIXTURE: &str = include_str!("fixtures/enrollment-v1.json");

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("nw-cloud-{name}-{}", uuid::Uuid::new_v4()))
}

/// A fresh install: neither the config directory nor the cloud directory
/// exists yet (nothing has saved a config).
#[cfg(unix)]
#[test]
fn opens_on_a_fresh_install_with_no_config_directory() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_dir("fresh-install");
    let dir = root.join("config").join("neurowatch").join("cloud-node");
    let node = CloudNode::open(dir.clone());
    assert!(node.is_ok(), "{:?}", node.err().map(|e| e.to_string()));
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "the cloud directory stays private");
    assert!(dir.join("node.key").is_file());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn consumed_directive_acknowledgements_are_durable_and_deduplicated() {
    let dir = temp_dir("directive-acks");
    let node = CloudNode::open(dir.clone()).unwrap();
    let batch = nw_cloud_protocol::media_session::PublishDirectiveBatch {
        protocol_version: nw_cloud_protocol::media_session::PUBLISH_DIRECTIVE_PROTOCOL_VERSION,
        directives: vec![nw_cloud_protocol::media_session::PublishDirective {
            protocol_version: nw_cloud_protocol::media_session::PUBLISH_DIRECTIVE_PROTOCOL_VERSION,
            directive_id: "directive-generation-1".into(),
            session_id: "session-1".into(),
            grant: "nwg1.payload.signature".into(),
            sfu: nw_cloud_protocol::media_session::SfuEndpoint {
                region_id: "region-1".into(),
                signaling_url: "wss://media.example.test".into(),
                ice_servers: vec![],
            },
            publisher_token: "header.payload.signature".into(),
            playback: None,
            transcode: false,
        }],
        active_session_ids: vec!["session-1".into()],
        requests: vec![],
    };
    node.acknowledge_consumed_directives(&batch).unwrap();
    node.acknowledge_consumed_directives(&batch).unwrap();
    drop(node);

    let reopened = CloudNode::open(dir.clone()).unwrap();
    assert_eq!(
        reopened
            .lock()
            .unwrap()
            .persisted
            .pending_directive_acknowledgements,
        vec!["directive-generation-1"]
    );
    fs::remove_dir_all(dir).unwrap();
}

fn enrollment() -> EnrollmentInput {
    EnrollmentInput {
        endpoint: "https://cloud.example.test".into(),
        enrollment_id: "6ba7b810-9dad-11d1-80b4-00c04fd430c8".into(),
        tenant_id: "6ba7b811-9dad-11d1-80b4-00c04fd430c8".into(),
        expires_at: "2099-01-01T00:00:00+00:00".into(),
        challenge: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        transfer_proof: "one-time-proof".into(),
        display_label: "Front office node".into(),
    }
}

#[test]
fn canonical_enrollment_fixture_matches_webapp_pydantic_contract() {
    let fixture: Value = serde_json::from_str(ENROLLMENT_FIXTURE).unwrap();
    assert_eq!(
        canonical_json(&fixture).unwrap(),
        "{\"audience\":\"neurowatch-cloud-enrollment\",\"challenge\":\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\",\"enrollment_id\":\"6ba7b810-9dad-11d1-80b4-00c04fd430c8\",\"expires_at\":\"2026-09-20T12:05:00Z\",\"extension\":{},\"node_id\":\"6ba7b812-9dad-11d1-80b4-00c04fd430c8\",\"protocol_version\":1,\"tenant_id\":\"6ba7b811-9dad-11d1-80b4-00c04fd430c8\"}"
    );
}

#[test]
fn real_node_auth_fixture_canonical_payloads_and_signatures_match() {
    let fixture: Value = serde_json::from_str(NODE_AUTH_FIXTURE).unwrap();
    for (payload_name, canonical_name) in [
        ("signed_challenge_request", "canonical_challenge_request"),
        ("signed_check_in", "canonical_check_in"),
        (
            "signed_unlink_challenge_request",
            "canonical_unlink_challenge_request",
        ),
        ("signed_unlink", "canonical_unlink"),
    ] {
        let signed = &fixture[payload_name];
        let payload = without_signature(signed);
        assert_eq!(canonical_json(&payload).unwrap(), fixture[canonical_name]);
        assert!(verify_signed(
            fixture["public_key"].as_str().unwrap(),
            signed["signature"].as_str().unwrap(),
            &payload,
        ));
    }

    let response = parse_challenge_response(
        fixture["challenge_response"].clone(),
        OPERATION,
        OffsetDateTime::parse(
            "2026-09-20T12:00:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(response.challenge, "challenge-vector-0000000000000001");

    let mut extra = fixture["challenge_response"].clone();
    extra["node_id"] = json!("6ba7b812-9dad-11d1-80b4-00c04fd430c8");
    assert!(parse_challenge_response(extra, OPERATION, OffsetDateTime::UNIX_EPOCH).is_err());
    assert!(parse_challenge_response(
        fixture["challenge_response"].clone(),
        OPERATION,
        OffsetDateTime::parse(
            "2026-09-20T12:01:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap(),
    )
    .is_err());
}

#[test]
fn local_unlink_is_immediate_durable_and_keeps_non_secret_retry_tombstone() {
    let dir = temp_dir("unlink-tombstone");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(
        "http://127.0.0.1:9/",
        "6ba7b811-9dad-11d1-80b4-00c04fd430c8",
        "6ba7b812-9dad-11d1-80b4-00c04fd430c8",
        7,
    )
    .unwrap();
    node.unlink_local().unwrap();
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    assert!(node.has_pending_unlink());
    let raw = fs::read_to_string(dir.join("cloud-state.json")).unwrap();
    assert!(!raw.contains("signature"));
    assert!(!raw.contains("challenge"));
    drop(node);
    let restarted = CloudNode::open(dir.clone()).unwrap();
    assert_eq!(restarted.status().phase, LinkPhase::Unlinked);
    assert!(restarted.has_pending_unlink());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn utc_timestamp_is_cloud_canonical_before_signing_and_persistence() {
    let dir = temp_dir("plus-zero");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    let claim = node.prepare_claim(enrollment()).unwrap();

    assert_eq!(claim.expires_at, "2099-01-01T00:00:00Z");
    assert_eq!(claim.signed_payload()["expires_at"], "2099-01-01T00:00:00Z");
    assert!(verify_signed(
        &claim.public_key,
        &claim.signature,
        &claim.signed_payload()
    ));
    let state = fs::read_to_string(dir.join("cloud-state.json")).unwrap();
    assert!(state.contains("2099-01-01T00:00:00Z"));
    assert_eq!(
        CloudNode::open(dir.clone()).unwrap().status().phase,
        LinkPhase::AwaitingClaim
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn enrollment_rejects_non_utc_and_expired_timestamps_without_state_change() {
    let dir = temp_dir("invalid-time");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    let mut input = enrollment();
    input.expires_at = "2099-01-01T01:00:00+01:00".into();
    assert!(node.prepare_claim(input).is_err());
    let mut input = enrollment();
    input.expires_at = "2000-01-01T00:00:00+00:00".into();
    assert!(node.prepare_claim(input).is_err());
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_node_key_survives_a_reopen_and_a_damaged_key_is_refused() {
    let dir = temp_dir("key-store");
    let public_key = |node: CloudNode| node.inner.lock().unwrap().key.verifying_key().to_bytes();
    let first = public_key(CloudNode::open(dir.clone()).unwrap());
    let again = public_key(CloudNode::open(dir.clone()).unwrap());
    assert_eq!(first, again, "the same identity after a restart");
    let key = dir.join("node.key");
    let stored = fs::read(&key).unwrap();
    // Unix: the seed in a private file; Windows: DPAPI-encrypted, never the bare seed.
    assert_eq!(stored.len() == 32, cfg!(not(windows)));
    let mut damaged = stored.clone();
    damaged.truncate(stored.len() - 1);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&key)
        .unwrap();
    file.write_all(&damaged).unwrap();
    drop(file);
    assert!(
        CloudNode::open(dir.clone()).is_err(),
        "never silently replaced"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn cloud_store_rejects_symlinks_and_unsafe_permissions() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let root = temp_dir("store-safety");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(CloudNode::open(root.clone()).is_err());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let target = root.join("target-key");
    fs::write(&target, [0_u8; 32]).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&target, root.join("node.key")).unwrap();
    assert!(CloudNode::open(root.clone()).is_err());
    fs::remove_dir_all(root).unwrap();

    let root = temp_dir("state-symlink");
    let node = CloudNode::open(root.clone()).unwrap();
    drop(node);
    let state_target = root.join("state-target");
    fs::write(&state_target, b"{}").unwrap();
    fs::set_permissions(&state_target, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&state_target, root.join("cloud-state.json")).unwrap();
    assert!(CloudNode::open(root.clone()).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn failed_persistence_does_not_change_memory_or_restart_state() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("rollback");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    assert!(node.prepare_claim(enrollment()).is_err());
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        CloudNode::open(dir.clone()).unwrap().status().phase,
        LinkPhase::Unlinked
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn resolver_injection_rejects_every_non_global_or_mapped_address() {
    use std::net::IpAddr;

    for raw in [
        "127.0.0.1",
        "10.0.0.1",
        "169.254.1.1",
        "0.0.0.0",
        "224.0.0.1",
        "192.0.2.1",
        "100.64.0.1",
        "198.18.0.1",
        "::1",
        "::",
        "ff02::1",
        "fe80::1",
        "fc00::1",
        "2001:db8::1",
        "2001::1",
        "3fff::1",
        "::ffff:127.0.0.1",
    ] {
        let ip: IpAddr = raw.parse().unwrap();
        assert!(validate_resolved_ips(&[ip]).is_err(), "accepted {raw}");
    }
    assert!(validate_resolved_ips(&["93.184.216.34".parse().unwrap()]).is_ok());
    assert!(
        validate_resolved_ips(&["2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()]).is_ok()
    );
    assert!(validate_resolved_ips(&[
        "93.184.216.34".parse().unwrap(),
        "127.0.0.1".parse().unwrap(),
    ])
    .is_err());
}

fn serve_json_sequence(responses: Vec<Value>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let task = thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                bytes.extend_from_slice(&buffer[..read]);
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let body = serde_json::to_vec(&response).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            ).unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    (format!("http://{address}/"), task)
}

/// One answer of `body` bytes (announced length, or chunked without one).
fn serve_raw_body(body: Vec<u8>, announce: bool) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let task = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = [0_u8; 4096];
        let mut bytes = Vec::new();
        while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                return;
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        if announce {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
        } else {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
            );
        }
        // The peer may hang up once it has seen enough.
        let _ = stream.write_all(&body);
    });
    (format!("http://{address}/"), task)
}

#[tokio::test]
async fn an_answer_larger_than_the_limit_is_refused_not_buffered() {
    let clock = CloudClock::new();
    let client = reqwest::Client::new();
    let mut big = b"{\"pad\":\"".to_vec();
    big.extend(std::iter::repeat_n(b'a', MAX_ANSWER_BYTES + 10));
    big.extend_from_slice(b"\"}");
    for announce in [true, false] {
        let (url, task) = serve_raw_body(big.clone(), announce);
        let outcome = post_json(
            &clock,
            &client,
            reqwest::Url::parse(&url).unwrap(),
            &serde_json::json!({}),
        )
        .await;
        let error = outcome.unwrap_err().to_string();
        assert!(error.contains("too large"), "announce={announce}: {error}");
        // Joining blocks: let the runtime close the refused connection first.
        let _ = tokio::task::spawn_blocking(move || task.join()).await;
    }
    let (url, task) = serve_raw_body(b"{\"ok\":true}".to_vec(), false);
    let answer = post_json(
        &clock,
        &client,
        reqwest::Url::parse(&url).unwrap(),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    assert_eq!(answer["ok"], true);
    tokio::task::spawn_blocking(move || task.join())
        .await
        .unwrap()
        .unwrap();
}

fn serve_scripted(
    responses: Vec<(u16, Option<Value>)>,
) -> (String, StdArc<StdMutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let captured = StdArc::new(StdMutex::new(Vec::new()));
    let output = StdArc::clone(&captured);
    let task = thread::spawn(move || {
        for (status, response) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut buffer).unwrap();
                bytes.extend_from_slice(&buffer[..read]);
                if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break position + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(str::to_owned)
                })
                .unwrap()
                .parse::<usize>()
                .unwrap();
            while bytes.len() - header_end < content_length {
                let read = stream.read(&mut buffer).unwrap();
                bytes.extend_from_slice(&buffer[..read]);
            }
            output.lock().unwrap().push(
                serde_json::from_slice(&bytes[header_end..header_end + content_length]).unwrap(),
            );
            let body = response
                .map(|value| serde_json::to_vec(&value).unwrap())
                .unwrap_or_default();
            let reason = if status == 204 {
                "No Content"
            } else if status == 500 {
                "Internal Server Error"
            } else {
                "OK"
            };
            write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    (format!("http://{address}/"), captured, task)
}

#[tokio::test]
async fn unlink_retry_after_uncertain_failure_uses_fresh_proof_and_clears_once() {
    let challenge = |value: &str| {
        json!({
            "protocol_version": 1,
            "audience": NODE_AUDIENCE,
            "operation": UNLINK_OPERATION,
            "challenge": value,
            "expires_at": "2099-01-01T00:01:00Z"
        })
    };
    let (endpoint, captured, server) = serve_scripted(vec![
        (201, Some(challenge("unlink-challenge-first-00000001"))),
        (500, Some(json!({"error":"uncertain"}))),
        (201, Some(challenge("unlink-challenge-second-0000001"))),
        (204, None),
    ]);
    let dir = temp_dir("unlink-retry");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(
        &endpoint,
        "6ba7b811-9dad-11d1-80b4-00c04fd430c8",
        "6ba7b812-9dad-11d1-80b4-00c04fd430c8",
        7,
    )
    .unwrap();
    node.unlink_local().unwrap();
    assert!(node.retry_pending_unlink().await.is_err());
    drop(node);
    let restarted = CloudNode::open(dir.clone()).unwrap();
    assert!(restarted.has_pending_unlink());
    restarted.retry_pending_unlink().await.unwrap();
    assert!(!restarted.has_pending_unlink());
    assert!(matches!(
        restarted.retry_pending_unlink().await,
        Err(CloudError::State)
    ));
    server.join().unwrap();
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0]["operation"], UNLINK_OPERATION);
    assert_ne!(requests[0]["nonce"], requests[2]["nonce"]);
    assert_eq!(requests[1]["challenge"], "unlink-challenge-first-00000001");
    assert_eq!(requests[3]["challenge"], "unlink-challenge-second-0000001");
    assert_eq!(restarted.status().phase, LinkPhase::Unlinked);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn restart_preserves_epoch_and_stale_epoch_response_cannot_advance_state() {
    let dir = temp_dir("stale-epoch");
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let tenant_id = "6ba7b811-9dad-11d1-80b4-00c04fd430c8";
    let (endpoint, server) = serve_json_sequence(vec![
        serde_json::json!({
            "protocol_version": 1,
            "audience": NODE_AUDIENCE,
            "operation": OPERATION,
            "expires_at": "2099-01-01T00:01:00+00:00",
            "challenge": "server-one-time-challenge"
        }),
        serde_json::json!({
            "node_id": node_id,
            "auth_epoch": 8,
            "checked_in_at": "2099-01-01T00:00:01+00:00"
        }),
    ]);
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, tenant_id, node_id, 7)
        .unwrap();
    drop(node);
    let restarted = CloudNode::open(dir.clone()).unwrap();
    assert_eq!(restarted.status().auth_epoch, Some(7));
    assert!(restarted.check_in_once().await.is_err());
    server.join().unwrap();
    assert_eq!(restarted.status().auth_epoch, Some(7));
    assert_eq!(restarted.status().last_check_in, None);
    drop(restarted);
    let after_second_restart = CloudNode::open(dir.clone()).unwrap();
    assert_eq!(after_second_restart.status().auth_epoch, Some(7));
    assert_eq!(after_second_restart.status().last_check_in, None);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn revoked_node_response_is_not_persisted_or_replayed_after_restart() {
    let dir = temp_dir("revoked");
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let tenant_id = "6ba7b811-9dad-11d1-80b4-00c04fd430c8";
    let (endpoint, _, server) = serve_scripted(vec![
        (
            201,
            Some(serde_json::json!({
                "protocol_version": 1, "audience": NODE_AUDIENCE, "operation": OPERATION,
                "expires_at": "2099-01-01T00:01:00+00:00",
                "challenge": "server-one-time-challenge"
            })),
        ),
        // The real cloud contract is nondisclosing: revoked/stale credentials
        // fail authentication instead of returning a fictional status body.
        (
            401,
            Some(serde_json::json!({"detail":"node authentication failed"})),
        ),
    ]);
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, tenant_id, node_id, 7)
        .unwrap();
    assert!(node.check_in_once().await.is_err());
    server.join().unwrap();
    assert_eq!(node.status().last_check_in, None);
    drop(node);
    assert_eq!(
        CloudNode::open(dir.clone()).unwrap().status().last_check_in,
        None
    );
    fs::remove_dir_all(dir).unwrap();
}

fn dev_options() -> CloudOptions {
    CloudOptions {
        policy: EndpointPolicy {
            allow_loopback_http: true,
            pinned: None,
        },
        ..CloudOptions::default()
    }
}

fn loopback_enrollment(endpoint: &str) -> EnrollmentInput {
    EnrollmentInput {
        endpoint: endpoint.into(),
        ..enrollment()
    }
}

#[test]
fn loopback_http_endpoint_is_rejected_without_the_dev_policy() {
    let dir = temp_dir("loopback-default");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    assert!(node
        .prepare_claim(loopback_enrollment("http://127.0.0.1:8000"))
        .is_err());
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn dev_policy_accepts_only_credential_free_http_on_127_0_0_1() {
    for rejected in [
        "http://localhost:8000",
        "http://192.168.1.5:8000",
        "http://10.0.0.1",
        "http://user:pw@127.0.0.1:8000",
        "http://127.0.0.1:8000/?x=1",
        "http://127.0.0.1:8000/#frag",
        "ftp://127.0.0.1:8000",
    ] {
        let dir = temp_dir("loopback-rejected");
        let mut node = CloudNode::open_with_options(dir.clone(), dev_options()).unwrap();
        assert!(
            node.prepare_claim(loopback_enrollment(rejected)).is_err(),
            "{rejected} must stay rejected"
        );
        assert_eq!(node.status().phase, LinkPhase::Unlinked);
        fs::remove_dir_all(dir).unwrap();
    }

    let dir = temp_dir("loopback-accepted");
    let mut node = CloudNode::open_with_options(dir.clone(), dev_options()).unwrap();
    node.prepare_claim(loopback_enrollment("http://127.0.0.1:8000"))
        .unwrap();
    assert_eq!(node.status().phase, LinkPhase::AwaitingClaim);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn dev_policy_reads_only_an_explicit_opt_in_value() {
    assert!(!EndpointPolicy::from_env_value(None).allow_loopback_http);
    assert!(!EndpointPolicy::from_env_value(Some("0")).allow_loopback_http);
    assert!(!EndpointPolicy::from_env_value(Some("yes")).allow_loopback_http);
    assert!(EndpointPolicy::from_env_value(Some("1")).allow_loopback_http);
}

#[tokio::test]
async fn dev_policy_claims_against_a_loopback_cloud() {
    let claim_id = uuid::Uuid::new_v4().to_string();
    let (base, server) = serve_json_sequence(vec![json!({
        "enrollment_id": enrollment().enrollment_id,
        "status": "claimed",
        "claim_id": claim_id,
    })]);
    let dir = temp_dir("loopback-claim");
    let mut node = CloudNode::open_with_options(dir.clone(), dev_options()).unwrap();
    let status = node
        .begin_remote(loopback_enrollment(base.trim_end_matches('/')))
        .await
        .unwrap();
    assert_eq!(status.phase, LinkPhase::AwaitingLocalConfirmation);
    server.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn signed_node_auth_times_are_whole_seconds_so_the_cloud_reserializes_them_identically() {
    // The cloud parses these into microsecond datetimes and re-serializes
    // them before verifying the signature; sub-second digits would differ.
    let t = OffsetDateTime::parse(
        "2026-09-24T14:12:01.123456789Z",
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert_eq!(fmt_time(t).unwrap(), "2026-09-24T14:12:01Z");
}

const TENANT: &str = "6ba7b811-9dad-11d1-80b4-00c04fd430c8";
const ENROLLMENT: &str = "6ba7b810-9dad-11d1-80b4-00c04fd430c8";
const NODE: &str = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";

fn code() -> String {
    format!("{TENANT}.{ENROLLMENT}.KFPtAkVSlNOLCOT1Rdp634jsz4foAMaBcKzXXZBPZi0")
}

#[test]
fn enrollment_code_is_tenant_enrollment_and_proof() {
    let parsed = EnrollmentCode::parse(&format!("  {}\n", code())).unwrap();
    assert_eq!(parsed.tenant_id, TENANT);
    assert_eq!(parsed.enrollment_id, ENROLLMENT);
    assert_eq!(
        parsed.transfer_proof,
        "KFPtAkVSlNOLCOT1Rdp634jsz4foAMaBcKzXXZBPZi0"
    );
    for rejected in [
        String::new(),
        format!("{TENANT}.{ENROLLMENT}"),
        format!("{}.extra", code()),
        format!("{}.{ENROLLMENT}.proof-value", TENANT.to_uppercase()),
        format!("{TENANT}.not-a-uuid.proof-value"),
        format!("{TENANT}.{ENROLLMENT}."),
        format!("{TENANT}.{ENROLLMENT}.proof value"),
    ] {
        assert!(EnrollmentCode::parse(&rejected).is_err(), "{rejected:?}");
    }
}

#[test]
fn cloud_options_have_no_endpoint_until_one_is_configured() {
    assert_eq!(CloudOptions::from_env_values(None, None).endpoint, None);
    assert_eq!(
        CloudOptions::from_env_values(Some("  "), None).endpoint,
        None
    );
    assert!(
        !CloudOptions::from_env_values(None, None)
            .policy
            .allow_loopback_http
    );
    let custom = CloudOptions::from_env_values(Some("https://cloud.example.com/"), Some("1"));
    assert_eq!(
        custom.endpoint.as_deref(),
        Some("https://cloud.example.com")
    );
    assert!(custom.policy.allow_loopback_http);
}

#[tokio::test]
async fn enrollment_code_fetches_the_claim_binding_from_the_configured_cloud_then_claims() {
    let claim_id = uuid::Uuid::new_v4().to_string();
    let (base, captured, server) = serve_scripted(vec![
        (
            200,
            Some(json!({
                "protocol_version": 1,
                "audience": ENROLLMENT_AUDIENCE,
                "enrollment_id": ENROLLMENT,
                "tenant_id": TENANT,
                "expires_at": "2099-01-01T00:00:00Z",
                "challenge": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            })),
        ),
        (200, Some(json!({"claim_id": claim_id}))),
    ]);
    let dir = temp_dir("code-claim");
    let options = CloudOptions {
        endpoint: Some(base.trim_end_matches('/').to_owned()),
        ..dev_options()
    };
    let mut node = CloudNode::open_with_options(dir.clone(), options).unwrap();

    let status = node
        .begin_with_code(&code(), "Front office".into())
        .await
        .unwrap();

    assert_eq!(status.phase, LinkPhase::AwaitingLocalConfirmation);
    assert_eq!(status.endpoint.as_deref(), Some(base.trim_end_matches('/')));
    server.join().unwrap();
    let requests = captured.lock().unwrap();
    assert_eq!(
        requests[0],
        json!({"tenant_id": TENANT, "transfer_proof": "KFPtAkVSlNOLCOT1Rdp634jsz4foAMaBcKzXXZBPZi0"})
    );
    assert_eq!(requests[1]["enrollment_id"], ENROLLMENT);
    assert_eq!(requests[1]["display_label"], "Front office");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_claim_binding_for_another_enrollment_is_rejected_without_state_change() {
    let (base, _captured, server) = serve_scripted(vec![(
        200,
        Some(json!({
            "protocol_version": 1,
            "audience": ENROLLMENT_AUDIENCE,
            "enrollment_id": uuid::Uuid::new_v4().to_string(),
            "tenant_id": TENANT,
            "expires_at": "2099-01-01T00:00:00Z",
            "challenge": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        })),
    )]);
    let dir = temp_dir("code-mismatch");
    let options = CloudOptions {
        endpoint: Some(base.trim_end_matches('/').to_owned()),
        ..dev_options()
    };
    let mut node = CloudNode::open_with_options(dir.clone(), options).unwrap();

    assert!(node
        .begin_with_code(&code(), "Front office".into())
        .await
        .is_err());
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    server.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn refusing_a_local_http_cloud_url_names_the_development_opt_in() {
    let error = CloudEndpoint::parse_with("http://127.0.0.1:8000", EndpointPolicy::default())
        .unwrap_err()
        .to_string();
    assert!(error.contains(EndpointPolicy::DEV_ENV), "{error}");
    let other = CloudEndpoint::parse_with("http://example.com", EndpointPolicy::default())
        .unwrap_err()
        .to_string();
    assert!(!other.contains(EndpointPolicy::DEV_ENV), "{other}");
}

fn camera(id: &str, name: &str, recording: bool) -> nw_core::CameraConfig {
    let mut camera =
        nw_core::CameraConfig::new(name, "rtsp://admin:hunter2@192.168.1.64:554/stream1");
    camera.id = id.into();
    camera.username = Some("admin".into());
    camera.password_b64 = Some("aHVudGVyMg==".into());
    camera.recording.local.enabled = recording;
    camera
}

#[test]
fn camera_inventory_reports_which_streams_a_browser_can_be_sent() {
    let cameras = vec![
        camera("cam-a", "Front door", true),
        camera("cam-b", "Gate", false),
    ];
    let snapshot = camera_inventory_with_live(
        &cameras,
        &std::collections::HashMap::new(),
        |camera| {
            (camera.id == "cam-a")
                .then(|| std::collections::BTreeMap::from([("main", Some("h265")), ("sub", None)]))
        },
        |_| None,
        |_| None,
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json[0]["live"], json!({"main": "h265", "sub": null}));
    // Not known: left out, so a cloud keeps its earlier assumption and older
    // signed payloads are unchanged.
    assert!(json[1].get("live").is_none());
}

#[test]
fn camera_inventory_reports_transcode_support_for_h265_streams_only() {
    let cameras = vec![
        camera("cam-a", "Front door", true),
        camera("cam-b", "Gate", false),
        camera("cam-c", "Yard", false),
    ];
    let mut snapshot = camera_inventory_with_live(
        &cameras,
        &std::collections::HashMap::new(),
        |camera| match camera.id.as_str() {
            "cam-a" => Some(std::collections::BTreeMap::from([
                ("main", Some("h265")),
                ("sub", Some("h264")),
            ])),
            "cam-b" => Some(std::collections::BTreeMap::from([("main", Some("h264"))])),
            // Not seen yet: unknown, so nothing is promised.
            _ => Some(std::collections::BTreeMap::from([("main", None)])),
        },
        |_| None,
        |_| None,
    );
    report_transcode(&mut snapshot, "VA-API");
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json[0]["transcode"], json!({"encoder": "VA-API"}));
    assert!(json[1].get("transcode").is_none(), "{json}");
    assert!(json[2].get("transcode").is_none(), "{json}");
    report_transcode(&mut snapshot, "CPU");
    assert_eq!(
        serde_json::to_value(&snapshot).unwrap()[0]["transcode"],
        json!({"encoder": "CPU"})
    );
}

#[test]
fn camera_inventory_reports_each_streams_size_and_measured_rates() {
    use crate::streams::VideoFormat;
    let cameras = vec![
        camera("cam-a", "Front door", true),
        camera("cam-b", "Gate", false),
    ];
    let snapshot = camera_inventory_with_live(
        &cameras,
        &std::collections::HashMap::new(),
        |_| None,
        |camera| {
            Some(match camera.id.as_str() {
                "cam-a" => std::collections::BTreeMap::from([
                    (
                        "main",
                        StreamVideo::from(VideoFormat {
                            width: Some(2560),
                            height: Some(1440),
                            fps: Some(24.987),
                            video_bps: Some(4_096_000),
                        }),
                    ),
                    (
                        "sub",
                        StreamVideo::from(VideoFormat {
                            width: Some(640),
                            height: Some(360),
                            fps: None,
                            video_bps: None,
                        }),
                    ),
                ]),
                // No stream seen yet.
                _ => std::collections::BTreeMap::new(),
            })
        },
        |_| None,
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(
        json[0]["formats"],
        json!({"main": {"width": 2560, "height": 1440, "fps": 25.0, "bitrate_bps": 4_096_000},
               "sub": {"width": 640, "height": 360}})
    );
    assert!(json[1].get("formats").is_none(), "nothing seen: left out");
    let text = json.to_string();
    assert!(!text.contains("rtsp") && !text.contains("192.168") && !text.contains("hunter2"));
}

/// Regression (2026-11-30): a stream that barely delivered measured 0.04
/// fps, which rounded to 0.0 and was sent; the portal refused every
/// inventory of that recorder, so its cameras' status went unknown. A rate
/// that rounds to nothing is left out.
#[test]
fn a_rate_that_rounds_to_nothing_is_left_out() {
    use crate::streams::VideoFormat;
    let fps = |measured: Option<f64>| {
        StreamVideo::from(VideoFormat {
            width: Some(1920),
            height: Some(1080),
            fps: measured,
            video_bps: Some(0),
        })
        .fps
    };
    assert_eq!(fps(Some(0.04)), None);
    assert_eq!(fps(Some(0.0)), None);
    assert_eq!(fps(Some(f64::NAN)), None);
    assert_eq!(fps(Some(0.05)), Some(0.1));
    assert_eq!(fps(Some(24.987)), Some(25.0));
    assert_eq!(fps(Some(1000.04)), Some(1000.0));
    assert_eq!(fps(Some(1000.06)), None);
}

#[test]
fn camera_inventory_says_which_physical_camera_each_one_is() {
    use crate::camera_identity::CameraHardware;
    let cameras = vec![
        camera("cam-a", "Front door", true),
        camera("cam-b", "Gate", false),
    ];
    let snapshot = camera_inventory_with_live(
        &cameras,
        &std::collections::HashMap::new(),
        |_| None,
        |_| None,
        |camera| {
            (camera.id == "cam-a").then(|| CameraHardware {
                mac: Some("bc:ba:c2:01:02:03".into()),
                serial: Some("DS-2CD1221-I5X".into()),
                manufacturer: Some("HIKVISION".into()),
                model: Some("DS-2CD1221-I5".into()),
            })
        },
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(
        json[0]["hardware"],
        json!({"mac": "bc:ba:c2:01:02:03", "serial": "DS-2CD1221-I5X",
               "manufacturer": "HIKVISION", "model": "DS-2CD1221-I5"})
    );
    assert!(json[1].get("hardware").is_none(), "not known: left out");
}

#[test]
fn camera_inventory_is_allowlisted_and_never_carries_connection_details() {
    let cameras = vec![
        camera("cam-a", "Front door", true),
        camera("cam-b", "rtsp://admin@192.168.1.64/live", false),
        camera("cam-c", "192.168.1.20 gate", false),
        camera("cam/../d", "Yard", false),
        camera("cam-e", &"x".repeat(80), false),
    ];
    let states = std::collections::HashMap::from([
        ("cam-a".to_string(), "recording_ready".to_string()),
        ("cam-b".to_string(), "teardown_failed".to_string()),
        ("cam-c".to_string(), "reconnecting".to_string()),
    ]);

    let snapshot = camera_inventory(&cameras, &states);
    let json = serde_json::to_value(&snapshot).unwrap();

    assert_eq!(
        json[0],
        json!({"camera_id": "cam-a", "name": "Front door", "status": "streaming", "recording": true})
    );
    assert_eq!(json[1]["name"], "Camera 2");
    assert_eq!(json[1]["status"], "error");
    assert_eq!(json[2]["name"], "Camera 3");
    assert_eq!(json[2]["status"], "reconnecting");
    assert_eq!(json[3]["camera_id"], "camera-4");
    assert_eq!(json[3]["status"], "stopped");
    assert_eq!(json[4]["name"].as_str().unwrap().chars().count(), 64);
    let text = json.to_string();
    for secret in ["rtsp", "hunter2", "aHVudGVyMg", "192.168", "admin", "554"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    let many: Vec<_> = (0..300)
        .map(|i| camera(&format!("c{i}"), "Cam", false))
        .collect();
    assert_eq!(
        camera_inventory(&many, &std::collections::HashMap::new()).len(),
        256
    );
}

#[test]
fn diagnostics_name_cameras_by_the_ids_the_inventory_reports() {
    let cameras = vec![
        camera("cam-a", "Front door", true),
        camera("cam/../d", "Yard", false),
    ];
    let reported = reported_camera_ids(&cameras);
    let inventory = camera_inventory(&cameras, &std::collections::HashMap::new());
    for (camera, snapshot) in cameras.iter().zip(&inventory) {
        assert_eq!(reported[&camera.id], snapshot.camera_id);
    }
    assert_eq!(reported["cam/../d"], "camera-2");
}

fn diagnostics_challenge() -> Value {
    json!({
        "protocol_version": 1,
        "audience": NODE_AUDIENCE,
        "operation": DIAGNOSTICS_REPORT_OPERATION,
        "expires_at": "2099-01-01T00:01:00+00:00",
        "challenge": "server-one-time-challenge"
    })
}

#[tokio::test]
async fn a_hosted_health_report_is_signed_over_the_exact_report_text() {
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let mut challenge = diagnostics_challenge();
    challenge["operation"] = json!("hosted_health");
    let (endpoint, captured, server) = serve_scripted(vec![
        (201, Some(challenge.clone())),
        (200, Some(json!({"accepted": true}))),
        (201, Some(challenge)),
        (200, Some(json!({"accepted": false}))),
    ]);
    let dir = temp_dir("hosted-health-push");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 3)
        .unwrap();
    let report = json!({"troubles": [{"service": "nw.counter", "camera_id": "cam-1",
        "kind": "lost_video", "lost_percent": 7, "since_ms": 1}]});

    node.push_hosted_health(&report).await.unwrap();
    // A portal that does not accept it is an error to retry, never a success.
    assert!(node.push_hosted_health(&report).await.is_err());
    server.join().unwrap();

    let requests = captured.lock().unwrap();
    assert_eq!(requests[0]["operation"], "hosted_health");
    let sent = &requests[1];
    assert_eq!(sent["challenge"], "server-one-time-challenge");
    assert_eq!(
        serde_json::from_str::<Value>(sent["report_json"].as_str().unwrap()).unwrap(),
        report
    );
    assert!(sent.get("snapshot_json").is_none());
    let public = URL_SAFE_NO_PAD.encode(node.lock().unwrap().key.verifying_key().as_bytes());
    assert!(verify_signed(
        &public,
        sent["signature"].as_str().unwrap(),
        &without_signature(sent)
    ));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_diagnostics_report_is_signed_over_the_exact_snapshot_text() {
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let (endpoint, captured, server) = serve_scripted(vec![
        (201, Some(diagnostics_challenge())),
        (200, Some(json!({"wanted": true}))),
        (201, Some(diagnostics_challenge())),
        (200, Some(json!({"wanted": false}))),
    ]);
    let dir = temp_dir("diagnostics-push");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 3)
        .unwrap();
    let snapshot = json!({"process": {"cpu_percent": 12.5}, "drives": []});

    assert!(node
        .push_diagnostics(Some(&snapshot), Duration::ZERO)
        .await
        .unwrap());
    assert!(!node.push_diagnostics(None, Duration::ZERO).await.unwrap());
    server.join().unwrap();

    let requests = captured.lock().unwrap();
    assert_eq!(requests[0]["operation"], DIAGNOSTICS_REPORT_OPERATION);
    let report = &requests[1];
    assert_eq!(report["challenge"], "server-one-time-challenge");
    assert_eq!(report["auth_epoch"], 3);
    assert_eq!(
        serde_json::from_str::<Value>(report["snapshot_json"].as_str().unwrap()).unwrap(),
        snapshot
    );
    let public = URL_SAFE_NO_PAD.encode(node.lock().unwrap().key.verifying_key().as_bytes());
    assert!(verify_signed(
        &public,
        report["signature"].as_str().unwrap(),
        &without_signature(report)
    ));
    // Nobody watching: the report says so explicitly, with no snapshot.
    assert_eq!(requests[3]["snapshot_json"], Value::Null);
    assert!(requests[3]
        .as_object()
        .unwrap()
        .contains_key("snapshot_json"));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_oversized_diagnostics_snapshot_is_not_sent() {
    let dir = temp_dir("diagnostics-oversized");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(
        "http://127.0.0.1:9",
        TENANT,
        "6ba7b812-9dad-11d1-80b4-00c04fd430c8",
        3,
    )
    .unwrap();
    let huge = json!({"padding": "x".repeat(MAX_DIAGNOSTICS_BYTES)});
    assert!(matches!(
        node.push_diagnostics(Some(&huge), Duration::ZERO).await,
        Err(CloudError::Invalid(_))
    ));
    fs::remove_dir_all(dir).unwrap();
}

fn inventory_challenge() -> Value {
    json!({
        "protocol_version": 1,
        "audience": NODE_AUDIENCE,
        "operation": INVENTORY_OPERATION,
        "expires_at": "2099-01-01T00:01:00+00:00",
        "challenge": "server-one-time-challenge"
    })
}

#[tokio::test]
async fn inventory_snapshot_is_signed_over_its_own_fresh_challenge() {
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let (endpoint, captured, server) = serve_scripted(vec![
        (201, Some(inventory_challenge())),
        (
            200,
            Some(json!({"node_id": node_id, "accepted": true, "camera_count": 1})),
        ),
    ]);
    let dir = temp_dir("inventory-push");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 3)
        .unwrap();
    let cameras = camera_inventory(
        &[camera("cam-a", "Café door", true)],
        &std::collections::HashMap::new(),
    );

    assert!(node.push_inventory(cameras).await.unwrap());
    server.join().unwrap();

    let requests = captured.lock().unwrap();
    assert_eq!(requests[0]["operation"], INVENTORY_OPERATION);
    let snapshot = &requests[1];
    assert_eq!(snapshot["challenge"], "server-one-time-challenge");
    assert_eq!(snapshot["audience"], NODE_AUDIENCE);
    assert_eq!(snapshot["auth_epoch"], 3);
    assert_eq!(snapshot["cameras"][0]["name"], "Café door");
    let public = URL_SAFE_NO_PAD.encode(node.lock().unwrap().key.verifying_key().as_bytes());
    assert!(verify_signed(
        &public,
        snapshot["signature"].as_str().unwrap(),
        &without_signature(snapshot)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn scheduler_reports_the_camera_inventory_right_after_start() {
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let check_in_challenge = json!({
        "protocol_version": 1, "audience": NODE_AUDIENCE, "operation": OPERATION,
        "expires_at": "2099-01-01T00:01:00+00:00", "challenge": "check-in-challenge"
    });
    let (endpoint, captured, server) = serve_scripted(vec![
        (201, Some(check_in_challenge)),
        (
            200,
            Some(
                json!({"node_id": node_id, "auth_epoch": 1, "checked_in_at": "2099-01-01T00:00:01Z"}),
            ),
        ),
        (201, Some(inventory_challenge())),
        (
            200,
            Some(json!({"node_id": node_id, "accepted": true, "camera_count": 1})),
        ),
    ]);
    let dir = temp_dir("inventory-scheduler");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 1)
        .unwrap();
    let source: InventorySource = Arc::new(|| {
        Box::pin(async {
            camera_inventory(
                &[camera("cam-a", "Front door", false)],
                &std::collections::HashMap::new(),
            )
        })
    });

    let handle = CloudScheduler::new(
        node.shared(),
        Duration::from_secs(3600),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    )
    .with_inventory(source)
    .spawn();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
    handle.shutdown().await;

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3]["cameras"][0]["name"], "Front door");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_saved_endpoint_rejected_by_current_settings_keeps_the_cloud_subsystem_usable() {
    let dir = temp_dir("saved-endpoint-policy");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.prepare_claim(enrollment()).unwrap();
    drop(node);
    // Simulate a link made with the development opt-in, reopened without it.
    let state_path = dir.join("cloud-state.json");
    let state = fs::read_to_string(&state_path)
        .unwrap()
        .replace("https://cloud.example.test", "http://localhost:8000");
    fs::write(&state_path, state).unwrap();

    let node = CloudNode::open(dir.clone()).unwrap();

    assert_eq!(node.status().phase, LinkPhase::AwaitingClaim);
    let error = node.check_in_once().await.unwrap_err().to_string();
    assert!(error.contains("http://localhost:8000"), "{error}");
    fs::remove_dir_all(dir).unwrap();
}

fn soon_expiring_enrollment(seconds: i64) -> EnrollmentInput {
    let expires =
        OffsetDateTime::now_utc().replace_nanosecond(0).unwrap() + TimeDuration::seconds(seconds);
    EnrollmentInput {
        expires_at: expires
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
        ..enrollment()
    }
}

#[test]
fn status_never_erases_a_pending_link_that_outlived_its_enrollment() {
    let dir = temp_dir("expired-pending-status");
    let state_path = dir.join("cloud-state.json");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.prepare_claim(soon_expiring_enrollment(1)).unwrap();
    let saved = fs::read(&state_path).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));

    let status = node.status();

    assert_eq!(status.phase, LinkPhase::AwaitingClaim);
    assert!(node.lock().unwrap().persisted.pending.is_some());
    assert_eq!(
        fs::read(&state_path).unwrap(),
        saved,
        "cloud.status rewrote persisted cloud state"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_expired_pending_link_stays_visible_after_restart_and_a_new_code_clears_it() {
    let dir = temp_dir("expired-pending-restart");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.prepare_claim(soon_expiring_enrollment(1)).unwrap();
    drop(node);
    std::thread::sleep(std::time::Duration::from_millis(1500));

    let mut node = CloudNode::open(dir.clone()).unwrap();

    assert_eq!(node.status().phase, LinkPhase::AwaitingClaim);
    assert!(node.lock().unwrap().persisted.pending.is_some());
    // Only an explicit new link attempt discards the expired attempt.
    node.prepare_claim(enrollment()).unwrap();
    assert_eq!(node.status().phase, LinkPhase::AwaitingClaim);
    assert_eq!(
        node.lock()
            .unwrap()
            .persisted
            .pending
            .clone()
            .unwrap()
            .expires_at,
        "2099-01-01T00:00:00Z"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn confirming_after_the_enrollment_expired_asks_for_a_new_enrollment_code() {
    let dir = temp_dir("expired-pending-confirm");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.prepare_claim(soon_expiring_enrollment(1)).unwrap();
    node.record_claim_response(ClaimResponse {
        claim_id: uuid::Uuid::new_v4().to_string(),
    })
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));

    let error = node.confirm().unwrap_err().to_string();

    assert!(error.contains("new enrollment code"), "{error}");
    assert_eq!(
        node.status().phase,
        LinkPhase::AwaitingLocalConfirmation,
        "a failed confirmation must not rewrite state"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn linking_without_a_configured_cloud_is_a_distinct_not_configured_state() {
    let dir = temp_dir("cloud-not-configured");
    let mut node = CloudNode::open(dir.clone()).unwrap();

    let error = node
        .begin_with_code(&code(), "Front office".into())
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains("not configured"), "{error}");
    assert!(!error.contains("127.0.0.1"), "{error}");
    assert!(!error.contains(EndpointPolicy::DEV_ENV), "{error}");
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_status_report_names_the_configured_cloud_and_an_expired_enrollment() {
    let dir = temp_dir("status-report");
    let options = CloudOptions {
        endpoint: Some("https://cloud.example.com".into()),
        ..CloudOptions::default()
    };
    let mut node = CloudNode::open_with_options(dir.clone(), options).unwrap();

    let report = node.report().unwrap();

    assert!(report.cloud_configured);
    assert!(report.new_link_configured);
    assert_eq!(
        report.cloud_endpoint.as_deref(),
        Some("https://cloud.example.com")
    );
    assert!(!report.pending_expired);
    assert_eq!(report.error, None);

    node.prepare_claim(soon_expiring_enrollment(1)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));

    let report = node.report().unwrap();

    assert_eq!(report.status.phase, LinkPhase::AwaitingClaim);
    assert!(report.pending_expired);
    assert_eq!(report.error.as_deref(), Some("enrollment_expired"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_fresh_node_with_no_cloud_anywhere_reports_a_safe_unconfigured_state() {
    let dir = temp_dir("status-report-unconfigured");
    let node = CloudNode::open(dir.clone()).unwrap();

    let report = node.report().unwrap();

    assert_eq!(report.status.phase, LinkPhase::Unlinked);
    assert!(!report.cloud_configured);
    assert!(
        !report.new_link_configured,
        "a new link has no cloud to use"
    );
    assert_eq!(report.cloud_endpoint, None);
    assert_eq!(report.error, None);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_linked_node_stays_linked_and_unlinkable_without_a_configured_cloud() {
    // A node linked earlier, then restarted without NW_CLOUD_ENDPOINT: unlink
    // and check-in still use the saved endpoint, so the status must say so
    // instead of claiming the cloud was never set up here.
    let dir = temp_dir("status-report-linked-no-env");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test("http://127.0.0.1:9", TENANT, NODE, 4)
        .unwrap();
    drop(node);

    let mut node = CloudNode::open(dir.clone()).unwrap();
    let report = node.report().unwrap();

    assert_eq!(report.status.phase, LinkPhase::Linked);
    assert!(report.cloud_configured, "a linked node has a cloud");
    assert!(
        !report.new_link_configured,
        "no cloud is configured for a new link"
    );
    assert_eq!(report.cloud_endpoint.as_deref(), Some("http://127.0.0.1:9"));
    node.unlink_local().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_awaiting_confirmation_node_stays_confirmable_without_a_configured_cloud() {
    let dir = temp_dir("status-report-awaiting-no-env");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.prepare_claim(enrollment()).unwrap();
    node.record_claim_response(ClaimResponse {
        claim_id: uuid::Uuid::new_v4().to_string(),
    })
    .unwrap();
    drop(node);

    let mut node = CloudNode::open(dir.clone()).unwrap();
    let report = node.report().unwrap();

    assert_eq!(report.status.phase, LinkPhase::AwaitingLocalConfirmation);
    assert!(report.cloud_configured);
    assert!(!report.new_link_configured);
    assert!(!report.pending_expired);
    assert_eq!(
        report.cloud_endpoint.as_deref(),
        Some("https://cloud.example.test")
    );
    // The confirmation the status offers is really available.
    node.confirm().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_poisoned_cloud_lock_is_an_error_not_a_pretend_unconfigured_cloud() {
    let dir = temp_dir("status-report-poisoned");
    let node = CloudNode::open_with_options(
        dir.clone(),
        CloudOptions {
            endpoint: Some("https://cloud.example.com".into()),
            ..CloudOptions::default()
        },
    )
    .unwrap();
    let poisoner = node.clone();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let _ = thread::spawn(move || {
        let _guard = poisoner.inner.lock().unwrap();
        panic!("poison the cloud state lock");
    })
    .join();
    std::panic::set_hook(previous);

    let error = node.report().unwrap_err();

    assert!(matches!(error, CloudError::Store(_)), "{error}");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_legacy_link_request_may_only_target_the_configured_cloud() {
    let dir = temp_dir("legacy-begin-mismatch");
    let mut node = CloudNode::open_with_options(
        dir.clone(),
        CloudOptions {
            endpoint: Some("https://cloud.example.com".into()),
            ..CloudOptions::default()
        },
    )
    .unwrap();

    let error = node
        .begin_legacy(EnrollmentInput {
            endpoint: "https://attacker.example.net".into(),
            ..enrollment()
        })
        .await
        .unwrap_err();

    assert!(matches!(error, CloudError::Invalid(_)), "{error}");
    assert_eq!(
        node.status().phase,
        LinkPhase::Unlinked,
        "a rejected legacy request must not half-start a link"
    );
    assert_eq!(node.status().endpoint, None);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_legacy_link_request_on_an_unconfigured_node_is_refused_not_persisted() {
    let dir = temp_dir("legacy-begin-unconfigured");
    let mut node = CloudNode::open(dir.clone()).unwrap();

    let error = node.begin_legacy(enrollment()).await.unwrap_err();

    assert!(matches!(error, CloudError::NotConfigured), "{error}");
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    assert_eq!(
        node.status().endpoint,
        None,
        "a caller-provided endpoint must never be persisted"
    );
    let report = node.report().unwrap();
    assert!(!report.cloud_configured);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_legacy_link_request_for_the_configured_cloud_still_claims() {
    let claim_id = uuid::Uuid::new_v4().to_string();
    let (base, server) = serve_json_sequence(vec![json!({
        "enrollment_id": enrollment().enrollment_id,
        "status": "claimed",
        "claim_id": claim_id,
    })]);
    let dir = temp_dir("legacy-begin-match");
    let mut node = CloudNode::open_with_options(
        dir.clone(),
        CloudOptions {
            endpoint: Some(base.trim_end_matches('/').to_owned()),
            ..dev_options()
        },
    )
    .unwrap();

    // A trailing slash is the same cloud, not a different one.
    let status = node.begin_legacy(loopback_enrollment(&base)).await.unwrap();

    assert_eq!(status.phase, LinkPhase::AwaitingLocalConfirmation);
    assert_eq!(
        status.endpoint.as_deref(),
        Some(base.trim_end_matches('/')),
        "the configured cloud is what gets persisted"
    );
    server.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn scheduler_ticks_do_not_burst_after_a_slow_cycle() {
    let period = Duration::from_secs(60);
    let mut tick = CloudScheduler::ticker(period);

    tick.tick().await; // fires at once so a node reports right after start
    tokio::time::advance(Duration::from_secs(185)).await; // a cycle ran long
    tick.tick().await;

    let resumed = tokio::time::Instant::now();
    tick.tick().await;
    assert!(
        resumed.elapsed() >= period,
        "missed ticks burst after {:?}",
        resumed.elapsed()
    );
}

#[tokio::test(start_paused = true)]
async fn rest_keeps_an_early_event_until_the_minimum_cycle_and_falls_back_without_one() {
    let (stop_tx, mut stop) = tokio::sync::watch::channel(false);
    let wake = tokio::sync::Notify::new();
    let second = Duration::from_secs(1);

    // An event that came in during the minimum cycle is acted on when it ends.
    wake.notify_one();
    let start = tokio::time::Instant::now();
    assert!(
        rest(
            start + 4 * second,
            start + 15 * second,
            Some(&wake),
            &mut stop
        )
        .await
    );
    assert_eq!(start.elapsed(), 4 * second);

    // Without an event, the fallback deadline.
    let start = tokio::time::Instant::now();
    assert!(rest(start, start + 15 * second, Some(&wake), &mut stop).await);
    assert_eq!(start.elapsed(), 15 * second);

    // An event ends the wait at once.
    let start = tokio::time::Instant::now();
    let later = async {
        tokio::time::sleep(3 * second).await;
        wake.notify_one();
    };
    let (rested, ()) = tokio::join!(
        rest(start, start + 15 * second, Some(&wake), &mut stop),
        later
    );
    assert!(rested);
    assert_eq!(start.elapsed(), 3 * second);

    // Without events, only time counts.
    wake.notify_one();
    let start = tokio::time::Instant::now();
    assert!(rest(start + second, start + 2 * second, None, &mut stop).await);
    assert_eq!(start.elapsed(), 2 * second);

    stop_tx.send(true).unwrap();
    let start = tokio::time::Instant::now();
    assert!(!rest(start, start + 15 * second, Some(&wake), &mut stop).await);
}

#[test]
fn every_step_of_a_cycle_is_bounded_so_the_whole_cycle_fits_in_a_period() {
    for seconds in [1, 30, 60, 3600] {
        let period = Duration::from_secs(seconds);
        let budget = CloudScheduler::request_budget(period);
        assert!(budget > Duration::ZERO, "{seconds}s period");
        // A cycle runs three bounded steps: the check-in, collecting the
        // camera inventory, and reporting it. All three must finish inside a
        // period, or a slow cloud or a busy backend delays every later cycle.
        assert!(
            budget.mul_f64(CloudScheduler::CYCLE_STEPS as f64) < period,
            "{seconds}s period"
        );
    }
}

#[tokio::test]
async fn a_stalled_inventory_source_is_abandoned_within_its_budget() {
    // The source reads shared backend state, so a busy backend must not be
    // able to stretch a scheduler cycle past its period.
    let stalled: InventorySource = Arc::new(|| Box::pin(std::future::pending()));
    let started = tokio::time::Instant::now();

    let cameras = collect_inventory(&stalled, Duration::from_millis(20)).await;

    assert!(
        cameras.is_none(),
        "a stalled source must not block the cycle"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "waited {:?}",
        started.elapsed()
    );
    let ready: InventorySource = Arc::new(|| {
        Box::pin(async {
            camera_inventory(
                &[camera("cam-a", "Front door", false)],
                &std::collections::HashMap::new(),
            )
        })
    });
    assert_eq!(
        collect_inventory(&ready, Duration::from_secs(5))
            .await
            .map(|cameras| cameras.len()),
        Some(1)
    );
}

#[tokio::test]
async fn an_inventory_report_that_times_out_is_reported_for_logging() {
    let elapsed = tokio::time::timeout(
        Duration::from_millis(1),
        std::future::pending::<Result<bool>>(),
    )
    .await
    .unwrap_err();

    assert_eq!(
        inventory_failure_reason(&Err(elapsed)).as_deref(),
        Some("timed out")
    );
    assert_eq!(inventory_failure_reason(&Ok(Ok(true))), None);
    assert_eq!(
        inventory_failure_reason(&Ok(Err(CloudError::Network("HTTP 503".into())))).as_deref(),
        Some("cloud request failed: HTTP 503")
    );
}

#[test]
fn the_test_only_constructor_behaves_like_the_binary_entry_point_with_no_cloud() {
    // Every test that calls `CloudNode::open` is meant to exercise what the
    // binary does through `open_with_options`; if the shorthand diverged, the
    // suite would be proving a policy production never runs.
    let shorthand = temp_dir("open-shorthand");
    let explicit = temp_dir("open-explicit");
    let mut shorthand_node = CloudNode::open(shorthand.clone()).unwrap();
    let mut explicit_node =
        CloudNode::open_with_options(explicit.clone(), CloudOptions::default()).unwrap();

    for node in [&mut shorthand_node, &mut explicit_node] {
        let report = node.report().unwrap();
        assert!(!report.cloud_configured);
        assert!(!report.new_link_configured);
        assert_eq!(report.cloud_endpoint, None);
        // Production policy: a plain-HTTP development cloud stays refused.
        let error = node
            .prepare_claim(loopback_enrollment("http://127.0.0.1:8000"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(EndpointPolicy::DEV_ENV), "{error}");
        assert_eq!(node.status().phase, LinkPhase::Unlinked);
    }
    fs::remove_dir_all(shorthand).unwrap();
    fs::remove_dir_all(explicit).unwrap();
}

#[test]
fn a_tampered_pending_timestamp_is_still_rejected_on_load() {
    let dir = temp_dir("tampered-pending");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.prepare_claim(enrollment()).unwrap();
    drop(node);
    let state_path = dir.join("cloud-state.json");
    let state = fs::read_to_string(&state_path)
        .unwrap()
        .replace("2099-01-01T00:00:00Z", "2099-01-01T00:00:00+00:00");
    fs::write(&state_path, state).unwrap();
    assert!(CloudNode::open(dir.clone()).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replacement_camera_ids_never_collide_with_real_ones() {
    // The cloud rejects a whole snapshot that repeats a camera id, so a
    // replacement for an unsafe id must not reuse an id another camera has.
    let snapshot = camera_inventory(
        &[
            camera("rtsp://not-an-id", "Lobby", true),
            camera("camera-1", "Yard", false),
            camera("camera-1-2", "Dock", false),
        ],
        &std::collections::HashMap::new(),
    );
    let ids: Vec<&str> = snapshot.iter().map(|c| c.camera_id.as_str()).collect();
    let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
    assert_eq!(unique.len(), ids.len(), "duplicate ids in {ids:?}");
    assert_eq!(ids[1], "camera-1", "a safe id is reported unchanged");
    assert_eq!(ids[2], "camera-1-2");
}

#[tokio::test]
async fn a_stuck_unlink_of_an_earlier_link_does_not_stop_the_current_link_checking_in() {
    // An earlier link was revoked in the portal before the node unlinked it
    // locally, so its unlink tombstone is refused forever. The node has since
    // linked again; that link must still check in and report its cameras.
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let check_in_challenge = json!({
        "protocol_version": 1, "audience": NODE_AUDIENCE, "operation": OPERATION,
        "expires_at": "2099-01-01T00:01:00+00:00", "challenge": "check-in-challenge"
    });
    let (endpoint, captured, server) = serve_scripted(vec![
        (401, Some(json!({"code": "unauthenticated"}))),
        (201, Some(check_in_challenge)),
        (
            200,
            Some(
                json!({"node_id": node_id, "auth_epoch": 1, "checked_in_at": "2099-01-01T00:00:01Z"}),
            ),
        ),
        (201, Some(inventory_challenge())),
        (
            200,
            Some(json!({"node_id": node_id, "accepted": true, "camera_count": 1})),
        ),
    ]);
    let dir = temp_dir("stuck-unlink-scheduler");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 1)
        .unwrap();
    node.lock().unwrap().persisted.pending_unlink = Some(PendingUnlink {
        endpoint: endpoint.clone(),
        tenant_id: TENANT.into(),
        node_id: "a86871ae-8907-48ed-811a-d043da55f166".into(),
        auth_epoch: 1,
    });
    let source: InventorySource = Arc::new(|| {
        Box::pin(async {
            camera_inventory(
                &[camera("cam-a", "Front door", false)],
                &std::collections::HashMap::new(),
            )
        })
    });

    let handle = CloudScheduler::new(
        node.shared(),
        Duration::from_secs(3600),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    )
    .with_inventory(source)
    .spawn();
    // Poll rather than join: without the fix the scripted server waits for a
    // check-in that never comes, and joining it would hang the test.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while captured.lock().unwrap().len() < 5 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handle.shutdown().await;
    let finished = captured.lock().unwrap().len() >= 5;
    if finished {
        server.join().unwrap();
    }

    let requests = captured.lock().unwrap();
    assert!(
        finished,
        "the scheduler stopped after {} request(s)",
        requests.len()
    );
    assert_eq!(
        requests.len(),
        5,
        "unlink retry, then check-in and inventory"
    );
    assert_eq!(requests[0]["operation"], UNLINK_OPERATION);
    assert_eq!(requests[1]["operation"], OPERATION);
    assert_eq!(requests[4]["cameras"][0]["name"], "Front door");
    assert!(
        node.has_pending_unlink(),
        "a refused unlink is kept for retry"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn coverage_is_whole_second_utc_ranges_for_opaque_camera_ids_only() {
    let report = camera_coverage(vec![
        (
            "cam-a".to_string(),
            vec![
                (1_790_000_000_400, 1_790_000_060_900),
                (1_790_000_100_000, 1_790_000_100_500),
            ],
        ),
        (
            "rtsp://cam".to_string(),
            vec![(1_790_000_000_000, 1_790_000_060_000)],
        ),
    ]);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        json,
        json!([{"camera_id": "cam-a", "ranges": [
            {"start_at": "2026-09-21T14:13:21Z", "end_at": "2026-09-21T14:14:20Z"}
        ]}]),
        "ranges round inwards; one that rounds to nothing is dropped"
    );
}

#[tokio::test]
async fn coverage_report_is_signed_over_its_own_fresh_challenge() {
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let challenge = json!({
        "protocol_version": 1, "audience": NODE_AUDIENCE, "operation": COVERAGE_OPERATION,
        "expires_at": "2099-01-01T00:01:00+00:00", "challenge": "coverage-challenge"
    });
    let (endpoint, captured, server) = serve_scripted(vec![
        (201, Some(challenge)),
        (
            200,
            Some(json!({"node_id": node_id, "accepted": true, "camera_count": 1})),
        ),
    ]);
    let dir = temp_dir("coverage-push");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 2)
        .unwrap();
    let coverage = camera_coverage(vec![(
        "cam-a".to_string(),
        vec![(1_790_000_000_000, 1_790_000_060_000)],
    )]);

    assert!(node.push_coverage(coverage).await.unwrap());
    server.join().unwrap();

    let requests = captured.lock().unwrap();
    assert_eq!(requests[0]["operation"], COVERAGE_OPERATION);
    let report = &requests[1];
    assert_eq!(report["challenge"], "coverage-challenge");
    assert_eq!(report["auth_epoch"], 2);
    assert_eq!(
        report["cameras"][0]["ranges"][0]["start_at"],
        "2026-09-21T14:13:20Z"
    );
    let public = URL_SAFE_NO_PAD.encode(node.lock().unwrap().key.verifying_key().as_bytes());
    assert!(verify_signed(
        &public,
        report["signature"].as_str().unwrap(),
        &without_signature(report)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn scheduler_reports_recording_coverage_after_the_inventory() {
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let challenge = |operation: &str, value: &str| {
        json!({"protocol_version": 1, "audience": NODE_AUDIENCE, "operation": operation,
               "expires_at": "2099-01-01T00:01:00+00:00", "challenge": value})
    };
    let (endpoint, captured, server) = serve_scripted(vec![
        (201, Some(challenge(OPERATION, "check-in"))),
        (
            200,
            Some(
                json!({"node_id": node_id, "auth_epoch": 1, "checked_in_at": "2099-01-01T00:00:01Z"}),
            ),
        ),
        (201, Some(challenge(INVENTORY_OPERATION, "inventory"))),
        (
            200,
            Some(json!({"node_id": node_id, "accepted": true, "camera_count": 1})),
        ),
        (201, Some(challenge(COVERAGE_OPERATION, "coverage"))),
        (
            200,
            Some(json!({"node_id": node_id, "accepted": true, "camera_count": 1})),
        ),
    ]);
    let dir = temp_dir("coverage-scheduler");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 1)
        .unwrap();
    let inventory: InventorySource = Arc::new(|| {
        Box::pin(async {
            camera_inventory(
                &[camera("cam-a", "Front door", true)],
                &std::collections::HashMap::new(),
            )
        })
    });
    let coverage: CoverageSource = Arc::new(|| {
        Box::pin(async {
            camera_coverage(vec![(
                "cam-a".to_string(),
                vec![(1_790_000_000_000, 1_790_000_060_000)],
            )])
        })
    });

    let handle = CloudScheduler::new(
        node.shared(),
        Duration::from_secs(3600),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    )
    .with_inventory(inventory)
    .with_coverage(coverage)
    .spawn();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while captured.lock().unwrap().len() < 6 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handle.shutdown().await;
    let finished = captured.lock().unwrap().len() >= 6;
    if finished {
        server.join().unwrap();
    }

    let requests = captured.lock().unwrap();
    assert!(
        finished,
        "the scheduler stopped after {} request(s)",
        requests.len()
    );
    assert_eq!(requests[4]["operation"], COVERAGE_OPERATION);
    assert_eq!(requests[5]["cameras"][0]["camera_id"], "cam-a");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn departure_is_signed_over_its_own_fresh_challenge() {
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let (endpoint, captured, server) = serve_scripted(vec![
        (
            201,
            Some(json!({
                "protocol_version": 1,
                "audience": NODE_AUDIENCE,
                "operation": DEPARTURE_OPERATION,
                "expires_at": "2099-01-01T00:01:00+00:00",
                "challenge": "server-one-time-challenge"
            })),
        ),
        (204, None),
    ]);
    let dir = temp_dir("departure");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 3)
        .unwrap();

    node.announce_departure().await.unwrap();
    server.join().unwrap();

    let requests = captured.lock().unwrap();
    assert_eq!(requests[0]["operation"], DEPARTURE_OPERATION);
    let proof = &requests[1];
    assert_eq!(proof["challenge"], "server-one-time-challenge");
    assert_eq!(proof["audience"], NODE_AUDIENCE);
    assert_eq!(proof["node_id"], node_id);
    assert_eq!(proof["auth_epoch"], 3);
    let public = URL_SAFE_NO_PAD.encode(node.lock().unwrap().key.verifying_key().as_bytes());
    assert!(verify_signed(
        &public,
        proof["signature"].as_str().unwrap(),
        &without_signature(proof)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_unlinked_node_announces_no_departure() {
    let dir = temp_dir("departure-unlinked");
    let node = CloudNode::open(dir.clone()).unwrap();
    assert!(matches!(
        node.announce_departure().await,
        Err(CloudError::State | CloudError::NotConfigured)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_newly_visible_camera_gets_a_snapshot_at_once_then_every_thirty_seconds() {
    let start = std::time::Instant::now();
    let at = |secs: u64| start + Duration::from_secs(secs);
    let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    let mut schedule = ThumbnailSchedule::default();

    assert_eq!(schedule.due(&ids(&["a", "b"]), at(0)), ids(&["a", "b"]));
    schedule.uploaded(&ids(&["a", "b"]), at(0));
    assert!(schedule.due(&ids(&["a", "b"]), at(5)).is_empty());
    // Paging to a new camera must not wait for the others' refresh.
    assert_eq!(schedule.due(&ids(&["a", "c"]), at(10)), ids(&["c"]));
    schedule.uploaded(&ids(&["c"]), at(10));
    assert_eq!(schedule.due(&ids(&["a", "c"]), at(30)), ids(&["a"]));
    // A camera that left the page and came back is fresh demand again.
    assert_eq!(schedule.due(&ids(&["b"]), at(31)), ids(&["b"]));
}

#[test]
fn a_failed_capture_is_retried_on_the_next_poll() {
    let start = std::time::Instant::now();
    let mut schedule = ThumbnailSchedule::default();
    let demand = vec!["a".to_string()];
    assert_eq!(schedule.due(&demand, start), demand);
    // Nothing recorded as uploaded: still due five seconds later.
    assert_eq!(
        schedule.due(&demand, start + Duration::from_secs(5)),
        demand
    );
}

#[test]
fn a_waiting_demand_poll_ends_before_the_http_client_gives_up() {
    // The cloud client times requests out after 20 s.
    assert!(THUMBNAIL_DEMAND_WAIT < Duration::from_secs(20));
    assert_eq!(THUMBNAIL_REFRESH, Duration::from_secs(30));
}

#[test]
fn the_demand_poll_waits_only_until_the_next_snapshot_is_due() {
    let start = std::time::Instant::now();
    let demand = vec!["a".to_string(), "b".to_string()];
    let mut schedule = ThumbnailSchedule::default();
    assert_eq!(schedule.next_due_in(&[], start), None, "nothing on screen");
    assert_eq!(
        schedule.next_due_in(&demand, start),
        Some(Duration::ZERO),
        "new cameras"
    );
    schedule.uploaded(&demand, start);
    assert_eq!(
        schedule.next_due_in(&demand, start + Duration::from_secs(10)),
        Some(THUMBNAIL_REFRESH - THUMBNAIL_DUE_SLACK - Duration::from_secs(10))
    );
}

#[test]
fn a_camera_that_could_not_be_captured_is_retried_every_few_seconds_not_every_poll() {
    let start = std::time::Instant::now();
    let demand = vec!["down".to_string()];
    let mut schedule = ThumbnailSchedule::default();
    assert_eq!(schedule.due(&demand, start), demand);
    schedule.missed(&demand, start);
    assert!(schedule
        .due(&demand, start + Duration::from_secs(1))
        .is_empty());
    assert_eq!(
        schedule.due(&demand, start + THUMBNAIL_MISSED_RETRY),
        demand
    );
}

#[test]
fn the_demand_request_says_how_long_to_wait_and_what_the_node_already_has() {
    let url = thumbnail_demand_url(
        &reqwest::Url::parse("http://127.0.0.1:8000/").unwrap(),
        "node-1",
        Duration::from_secs(15),
        &["cam-b".to_string(), "cam-a".to_string()],
    )
    .unwrap();
    assert_eq!(
        url.as_str(),
        "http://127.0.0.1:8000/v1/nodes/node-1/thumbnail-demands?wait=15&known=cam-a%2Ccam-b"
    );
}

#[test]
fn a_snapshot_uploaded_just_after_a_poll_is_still_refreshed_on_the_thirty_second_poll() {
    let start = std::time::Instant::now();
    let demand = vec!["a".to_string()];
    let mut schedule = ThumbnailSchedule::default();
    schedule.uploaded(&demand, start + Duration::from_millis(600));
    assert!(schedule
        .due(&demand, start + THUMBNAIL_REFRESH - Duration::from_secs(5))
        .is_empty());
    assert_eq!(schedule.due(&demand, start + THUMBNAIL_REFRESH), demand);
}

#[test]
fn a_camera_status_change_is_reported_within_seconds_but_not_more_than_every_ten() {
    let start = std::time::Instant::now();
    let snap = |status: &'static str| {
        vec![CameraSnapshot {
            camera_id: "cam-a".into(),
            name: "Door".into(),
            status,
            recording: false,
            live: None,
            transcode: None,
            formats: None,
            hardware: None,
            held: false,
            event_sources: None,
        }]
    };
    let reported = (snap("connecting"), start);
    // Nothing reported yet: the regular check-in cycle sends the first one.
    assert!(!inventory_change_due(None, &snap("streaming"), start, None));
    assert!(!inventory_change_due(
        Some(&reported),
        &snap("connecting"),
        start + Duration::from_secs(30),
        None
    ));
    assert!(!inventory_change_due(
        Some(&reported),
        &snap("streaming"),
        start + Duration::from_secs(5),
        None
    ));
    assert!(inventory_change_due(
        Some(&reported),
        &snap("streaming"),
        start + INVENTORY_CHANGE_MIN_GAP,
        None
    ));
}

#[test]
fn a_camera_still_connecting_is_reported_once_it_settles_or_after_a_while() {
    let start = std::time::Instant::now();
    let snap = |status: &'static str| {
        vec![CameraSnapshot {
            camera_id: "cam-a".into(),
            name: "Door".into(),
            status,
            recording: false,
            live: None,
            transcode: None,
            formats: None,
            hardware: None,
            held: false,
            event_sources: None,
        }]
    };
    let reported = (Vec::new(), start);
    let later = start + Duration::from_secs(60);
    // Just added and still connecting: held back.
    assert!(!inventory_change_due(
        Some(&reported),
        &snap("connecting"),
        later,
        Some(later)
    ));
    // Streaming a moment later: reported at once.
    assert!(inventory_change_due(
        Some(&reported),
        &snap("streaming"),
        later + Duration::from_secs(2),
        Some(later)
    ));
    // Still connecting after the settle time: reported as connecting.
    assert!(inventory_change_due(
        Some(&reported),
        &snap("connecting"),
        later + INVENTORY_SETTLE,
        Some(later)
    ));
}

#[test]
fn a_camera_is_reported_recording_when_a_segment_is_open_not_from_its_own_switch() {
    // "Record all cameras" records cameras whose own switch is off.
    let cameras = vec![
        camera("all-cams", "Recorded by the global switch", false),
        camera("switched-on", "Own switch on, segment not open yet", true),
        camera("down", "Own switch on, camera offline", true),
    ];
    let states = std::collections::HashMap::from([
        ("all-cams".to_string(), "recording_ready".to_string()),
        ("switched-on".to_string(), "streaming".to_string()),
        ("down".to_string(), "offline".to_string()),
    ]);
    let recording: Vec<bool> = camera_inventory(&cameras, &states)
        .iter()
        .map(|camera| camera.recording)
        .collect();
    assert_eq!(recording, vec![true, false, false]);
}

#[tokio::test]
async fn the_cloud_counts_as_reachable_only_after_a_recent_successful_request() {
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let challenge = json!({
        "protocol_version": 1,
        "audience": NODE_AUDIENCE,
        "operation": THUMBNAIL_DEMAND_OPERATION,
        "expires_at": "2099-01-01T00:01:00+00:00",
        "challenge": "server-one-time-challenge"
    });
    let (endpoint, _captured, server) = serve_scripted(vec![
        (201, Some(challenge.clone())),
        (200, Some(json!({"camera_ids": []}))),
        (201, Some(challenge)),
        (500, Some(json!({"message": "down"}))),
    ]);
    let dir = temp_dir("reachable");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 3)
        .unwrap();
    assert!(!node.report().unwrap().cloud_reachable, "nothing heard yet");

    node.pull_thumbnail_demands(Duration::ZERO, &[])
        .await
        .unwrap();
    assert!(node.report().unwrap().cloud_reachable);

    // A failure does not refresh it, and it lapses once the last success is old.
    assert!(node
        .pull_thumbnail_demands(Duration::ZERO, &[])
        .await
        .is_err());
    server.join().unwrap();
    node.lock().unwrap().last_contact =
        Some(std::time::Instant::now() - CLOUD_REACHABLE_WITHIN - Duration::from_secs(1));
    assert!(!node.report().unwrap().cloud_reachable);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_cloud_that_refuses_this_node_is_reported_as_a_link_problem_until_it_accepts_again() {
    // Unlinking or revoking a recorder in the web portal leaves it "linked"
    // locally; the portal then answers every signed request with 401.
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let challenge = json!({
        "protocol_version": 1,
        "audience": NODE_AUDIENCE,
        "operation": THUMBNAIL_DEMAND_OPERATION,
        "expires_at": "2099-01-01T00:01:00+00:00",
        "challenge": "server-one-time-challenge"
    });
    let (endpoint, _captured, server) = serve_scripted(vec![
        (401, Some(json!({"code": "unauthenticated"}))),
        (201, Some(challenge)),
        (200, Some(json!({"camera_ids": []}))),
    ]);
    let dir = temp_dir("refused");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, node_id, 3)
        .unwrap();
    assert_eq!(node.report().unwrap().cloud_problem, None);

    let refused = node.pull_thumbnail_demands(Duration::ZERO, &[]).await;
    assert!(
        matches!(refused, Err(CloudError::Refused(401))),
        "{refused:?}"
    );
    let report = node.report().unwrap();
    assert_eq!(report.cloud_problem, Some("link_refused"));
    assert!(!report.cloud_reachable);

    node.pull_thumbnail_demands(Duration::ZERO, &[])
        .await
        .unwrap();
    server.join().unwrap();
    let report = node.report().unwrap();
    assert_eq!(report.cloud_problem, None);
    assert!(report.cloud_reachable);
    fs::remove_dir_all(dir).unwrap();
}

/// The reply key scalar of the browsers in these tests.
const BROWSER_REPLY_SCALAR: [u8; 32] = [21; 32];
/// The pairing code the tests' browsers were shown.
const BROWSER_PAIRING_SECRET: [u8; 10] = [31; 10];
const BROWSER_USER: &str = "2b9e4c1a-6f0d-4a52-9d3e-7c1b0a8f5e21";

fn identity_public(node: &CloudNode) -> [u8; 32] {
    node.lock().unwrap().key.verifying_key().to_bytes()
}

/// The `device_trust` a configuration pull carries now.
fn device_trust_now(node: &CloudNode) -> device_trust::DeviceTrustProof {
    let proof = node
        .with_devices(|devices, link, now, at| devices.proof(link, now, at))
        .unwrap()
        .expect("the approved device list is usable");
    device_trust::DeviceTrustProof::from_json(&proof).unwrap()
}

/// A relayed request for `method`: `p` signed by `device` and sealed to the
/// recorder's current sealing key, as a browser sends it.
fn browser_request(
    node: &CloudNode,
    device: &SigningKey,
    method: &str,
    request_id: &str,
    p: &Value,
) -> RemoteConfigRequest {
    let proof = device_trust_now(node);
    browser_request_with(
        node,
        proof.rn,
        &proof.sealing,
        device,
        method,
        request_id,
        p,
    )
}

/// [`browser_request`] made with the freshness value `rn` and the sealing
/// key of `sealing`, as a browser that read an earlier pull sends it.
fn browser_request_with(
    node: &CloudNode,
    rn: [u8; 16],
    sealing: &device_trust::SealingKeyStatement,
    device: &SigningKey,
    method: &str,
    request_id: &str,
    p: &Value,
) -> RemoteConfigRequest {
    let ik_pub = identity_public(node);
    let to = device_trust::Recipient {
        node_id: NODE,
        ik_pub: &ik_pub,
        seal_pub: &sealing.seal_pub,
    };
    let now = u64::try_from(OffsetDateTime::now_utc().unix_timestamp()).unwrap();
    let p = device_trust::wire::canonical_text(p);
    let fields = device_trust::SignedFields {
        id: request_id,
        rn,
        iat: now,
        exp: now + 60,
        reply_key: device_trust::wire::x25519_public(&BROWSER_REPLY_SCALAR),
        p: &p,
    };
    let inner = device_trust::InnerRequest::sign(device, &to, method, &fields).unwrap();
    let envelope = device_trust::seal_request_with(
        &[22; 32],
        &[23; 12],
        &sealing.seal_pub,
        sealing.gen,
        NODE,
        method,
        &inner.to_text(),
    )
    .unwrap();
    RemoteConfigRequest {
        request_id: request_id.into(),
        method: method.into(),
        params: json!({"sealed": envelope.to_json()}),
        session_id: None,
    }
}

/// The sealed answer to `request`, opened as its browser does.
fn open_browser_reply(
    request: &RemoteConfigRequest,
    answer: &Value,
) -> serde_json::Map<String, Value> {
    device_trust::open_reply(
        &BROWSER_REPLY_SCALAR,
        NODE,
        &request.method,
        &request.request_id,
        &answer["sealed"],
    )
    .unwrap()
}

/// Route `request` here and open its sealed answer.
fn route_sealed(node: &CloudNode, request: &RemoteConfigRequest) -> serde_json::Map<String, Value> {
    match node.route_portal_request(request) {
        devices::Routed::Done(Ok(answer)) => open_browser_reply(request, &answer),
        devices::Routed::Done(Err(code)) => panic!("refused without a sealed answer: {code}"),
        devices::Routed::Handle { .. } => panic!("{} went to the handler", request.method),
    }
}

/// Whether `request` is refused with the plain `code` (no sealed answer).
fn refused_plain(node: &CloudNode, request: &RemoteConfigRequest, code: &str) -> bool {
    matches!(
        node.route_portal_request(request),
        devices::Routed::Done(Err(refused)) if refused == code
    )
}

/// The `devices.pair` parameters for the browser key `public` of `user_id`
/// in `tenant`, with the MAC under `secret`.
fn pairing_params(
    node: &CloudNode,
    secret: &device_trust::PairingSecret,
    public: [u8; 32],
    user_id: &str,
    tenant: &str,
) -> Value {
    let ik_pub = identity_public(node);
    let pairing = device_trust::PairingDevice {
        public,
        label: "Office laptop".into(),
        user_id: user_id.into(),
        tenant: tenant.into(),
    };
    let record = device_trust::device_record_bytes(&pairing).unwrap();
    let mac = device_trust::pairing_mac(secret, NODE, &ik_pub, &public, &record).unwrap();
    device_trust::PairingRequest {
        device: pairing,
        mac,
    }
    .to_json()
}

/// A code for `role` made at the recorder, and the `devices.pair` request
/// `device` sends for `user_id` once the code was entered.
fn pairing_request(
    node: &CloudNode,
    device: &SigningKey,
    user_id: &str,
    role: device_trust::DeviceRole,
    request_id: &str,
) -> RemoteConfigRequest {
    node.with_devices(|devices, _, _, at| {
        devices
            .codes_mut()
            .create_with(
                device_trust::PairingSecret::from_bytes(BROWSER_PAIRING_SECRET),
                Some(role),
                device_trust::DeviceKind::Browser,
                false,
                at,
            )
            .map(|_| ())
    })
    .unwrap()
    .unwrap();
    let p = pairing_params(
        node,
        &device_trust::PairingSecret::from_bytes(BROWSER_PAIRING_SECRET),
        device.verifying_key().to_bytes(),
        user_id,
        TENANT,
    );
    browser_request(node, device, "devices.pair", request_id, &p)
}

/// Pair `device` for `user_id` with a code for `role`, as a browser does
/// once the code was entered; returns what the recorder confirmed.
fn pair_browser(
    node: &CloudNode,
    device: &SigningKey,
    user_id: &str,
    role: device_trust::DeviceRole,
) -> device_trust::PairResult {
    let request = pairing_request(node, device, user_id, role, &"e".repeat(32));
    let reply = route_sealed(node, &request);
    assert_eq!(reply["ok"], true, "{reply:?}");
    device_trust::PairResult::from_json(&reply["result"]).unwrap()
}

/// A request sealed by an approved device runs here in plaintext, as that
/// device, and its answer goes back sealed: the cloud sees neither.
#[tokio::test]
async fn an_approved_devices_sealed_request_runs_here_as_that_device_and_goes_back_sealed() {
    let (endpoint, captured, server) = serve_scripted(vec![
        (
            201,
            Some(json!({
                "protocol_version": 1, "audience": NODE_AUDIENCE, "operation": CONFIG_RESULT_OPERATION,
                "expires_at": "2099-01-01T00:01:00+00:00", "challenge": "server-one-time-challenge"
            })),
        ),
        (204, None),
    ]);
    let dir = temp_dir("sealed-request");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, NODE, 3)
        .unwrap();
    let browser = SigningKey::from_bytes(&[41; 32]);
    let paired = pair_browser(
        &node,
        &browser,
        BROWSER_USER,
        device_trust::DeviceRole::Admin,
    );
    assert_eq!(paired.device.role, Some(device_trust::DeviceRole::Admin));
    assert_eq!(
        paired.sealing.seal_pub,
        device_trust_now(&node).sealing.seal_pub
    );

    let request = browser_request(
        &node,
        &browser,
        "camera.discovery.profiles",
        "feedfacefeedfacefeedfacefeedface",
        &json!({
            "candidate_id": "c1", "username": "admin", "password_b64": "c2VjcmV0",
            "_portal_viewer": {"id": BROWSER_USER, "tenant_id": TENANT, "role": "owner"}
        }),
    );
    let seen = StdArc::new(StdMutex::new(Vec::new()));
    let record = StdArc::clone(&seen);
    let handler: RemoteConfigHandler = Arc::new(move |method, params, actor| {
        record.lock().unwrap().push((method, params, actor));
        Box::pin(async { Ok(json!({"streams": [{"stream_id": "s1", "name": "10.0.10.23 main"}]})) })
    });

    run_remote_request(node.shared(), handler, request.clone()).await;
    server.join().unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "camera.discovery.profiles");
    assert_eq!(seen[0].1["password_b64"], "c2VjcmV0");
    assert!(
        seen[0].1.get("_portal_viewer").is_none(),
        "who asks is never taken from the request"
    );
    assert_eq!(
        seen[0].2,
        device_trust::PortalActor {
            device_id: device_trust::device_id(&browser.verifying_key().to_bytes()),
            user_id: BROWSER_USER.into(),
            tenant: TENANT.into(),
            role: Some(device_trust::DeviceRole::Admin),
            kind: device_trust::DeviceKind::Browser,
            mcp: None,
        }
    );
    let body = captured.lock().unwrap()[1].clone();
    let text = body.to_string();
    assert!(
        !text.contains("10.0.10.23") && !text.contains("c2VjcmV0"),
        "{text}"
    );
    let result: Value = serde_json::from_str(body["result_json"].as_str().unwrap()).unwrap();
    let reply = open_browser_reply(&request, &result);
    assert_eq!(reply["ok"], true);
    assert_eq!(
        reply["result"],
        json!({"streams": [{"stream_id": "s1", "name": "10.0.10.23 main"}]})
    );
    assert!(
        reply["head"].is_object(),
        "every reply carries the list head"
    );
    fs::remove_dir_all(dir).unwrap();
}

/// Only devices on the recorder's own list are served, each within its
/// role and once per request; refusals go back sealed to the browser. Of
/// unsealed requests only the relay's own device change is taken.
#[test]
fn portal_requests_are_served_only_for_approved_devices_within_their_role() {
    let dir = temp_dir("sealed-refusals");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test("http://127.0.0.1:9", TENANT, NODE, 3)
        .unwrap();
    let viewer = SigningKey::from_bytes(&[42; 32]);
    let viewer_public = viewer.verifying_key().to_bytes();
    pair_browser(
        &node,
        &viewer,
        BROWSER_USER,
        device_trust::DeviceRole::Viewer,
    );

    let stranger = SigningKey::from_bytes(&[43; 32]);
    let request = browser_request(&node, &stranger, "events.list", &"1".repeat(32), &json!({}));
    let reply = route_sealed(&node, &request);
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["code"], "device_not_approved");

    let request = browser_request(
        &node,
        &viewer,
        "camera.update",
        &"2".repeat(32),
        &json!({"id": "cam-1"}),
    );
    assert_eq!(route_sealed(&node, &request)["code"], "not_allowed");

    let request = browser_request(&node, &viewer, "events.list", &"3".repeat(32), &json!({}));
    assert!(matches!(
        node.route_portal_request(&request),
        devices::Routed::Handle { .. }
    ));
    assert_eq!(route_sealed(&node, &request)["code"], "replayed");

    let request = browser_request(&node, &viewer, "devices.list", &"4".repeat(32), &json!({}));
    let reply = route_sealed(&node, &request);
    let listed = device_trust::ListResult::from_json(&reply["result"]).unwrap();
    assert!(listed
        .devices
        .iter()
        .any(|device| device.device_id == device_trust::device_id(&viewer_public)));

    for method in [
        "events.list",
        "camera.update",
        "devices.list",
        "devices.pair",
    ] {
        let request = RemoteConfigRequest {
            request_id: "5".repeat(32),
            method: method.into(),
            params: json!({"id": "cam-1"}),
            session_id: None,
        };
        assert!(
            refused_plain(&node, &request, "sealed_required"),
            "{method}"
        );
    }

    // The relay may revoke a browser (its user left the organisation).
    let o = node
        .with_devices(|devices, link, now, _| {
            let log = devices.log().unwrap();
            let iat = log.state().clock(now);
            device_trust::Operation {
                op_id: [7; 16],
                node: NODE.into(),
                node_key: device_trust::ops::node_key(&link.ik.verifying_key().to_bytes()),
                tenant: TENANT.into(),
                list: *log.list_id(),
                iat,
                exp: iat + 60,
                signer: device_trust::OpSigner::Relay,
                target: device_trust::Target::Revoke {
                    public: viewer_public,
                },
            }
            .to_text()
        })
        .unwrap();
    let routed = node.route_portal_request(&RemoteConfigRequest {
        request_id: "6".repeat(32),
        method: "devices.apply".into(),
        params: json!({"ops": [{"o": o}]}),
        session_id: None,
    });
    let devices::Routed::Done(Ok(applied)) = routed else {
        panic!("the relay's change was not answered");
    };
    let applied = device_trust::ApplyResult::from_json(&applied).unwrap();
    assert_eq!(applied.results[0].result, "accept");
    let request = browser_request(&node, &viewer, "events.list", &"7".repeat(32), &json!({}));
    assert_eq!(route_sealed(&node, &request)["code"], "device_not_approved");
    fs::remove_dir_all(dir).unwrap();
}

/// The list survives a restart. A database without the list the anchor
/// remembers (a restored backup) is refused until a local admin resets it.
#[test]
fn a_device_list_behind_its_anchor_is_refused_until_it_is_reset() {
    let dir = temp_dir("devices-rolled-back");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    let db = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    node.attach_devices(StdArc::clone(&db), None).unwrap();
    node.install_linked_for_test("http://127.0.0.1:9", TENANT, NODE, 3)
        .unwrap();
    assert!(dir.join(devices::ANCHOR_FILE).is_file());
    let browser = SigningKey::from_bytes(&[44; 32]);
    pair_browser(
        &node,
        &browser,
        BROWSER_USER,
        device_trust::DeviceRole::Owner,
    );
    let report = node.report().unwrap();
    assert_eq!(
        report.devices,
        json!({"count": 1, "owners": 1, "problem": null})
    );
    assert_eq!(
        report.fingerprint,
        devices::recorder_fingerprint(&node.lock().unwrap().key)
    );
    let sealing = device_trust_now(&node).sealing;

    // A restart with the same database: the same list and sealing key.
    node.attach_devices(StdArc::clone(&db), None).unwrap();
    assert_eq!(node.report().unwrap().devices["count"], 1);
    assert_eq!(device_trust_now(&node).sealing.seal_pub, sealing.seal_pub);

    let restored = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    node.attach_devices(restored, None).unwrap();
    assert_eq!(node.report().unwrap().devices["problem"], "rolled_back");
    let proof = node
        .with_devices(|devices, link, now, at| devices.proof(link, now, at))
        .unwrap();
    assert!(
        proof.is_none(),
        "browsers are not offered a list that went back"
    );
    let request = RemoteConfigRequest {
        request_id: "8".repeat(32),
        method: "events.list".into(),
        params: json!({"sealed": {}}),
        session_id: None,
    };
    assert!(refused_plain(&node, &request, "device_list_rolled_back"));

    let reset = node
        .with_devices(|devices, link, now, at| devices.reset(link, now, at))
        .unwrap()
        .unwrap();
    assert_eq!(reset["seq"], 0);
    assert_eq!(
        node.report().unwrap().devices,
        json!({"count": 0, "owners": 0, "problem": null})
    );
    assert!(device_trust_now(&node).sealing.gen >= sealing.gen);
    fs::remove_dir_all(dir).unwrap();
}

/// Unlinking removes the list and its anchor; linking again starts an
/// empty list with a new sealing key of a higher generation.
#[test]
fn unlinking_removes_the_device_list_and_a_new_link_starts_a_new_one() {
    let dir = temp_dir("devices-unlink");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test("http://127.0.0.1:9", TENANT, NODE, 3)
        .unwrap();
    let browser = SigningKey::from_bytes(&[45; 32]);
    pair_browser(
        &node,
        &browser,
        BROWSER_USER,
        device_trust::DeviceRole::Owner,
    );
    let before = device_trust_now(&node).sealing;

    node.unlink_local().unwrap();
    assert!(!dir.join(devices::ANCHOR_FILE).exists());
    assert!(node.with_devices(|_, _, _, _| ()).is_err(), "not linked");
    assert_eq!(node.report().unwrap().devices["count"], 0);

    node.install_linked_for_test("http://127.0.0.1:9", TENANT, NODE, 4)
        .unwrap();
    assert_eq!(node.report().unwrap().devices["count"], 0);
    let after = device_trust_now(&node).sealing;
    assert_ne!(after.seal_pub, before.seal_pub);
    assert!(after.gen > before.gen);
    let request = browser_request(&node, &browser, "events.list", &"9".repeat(32), &json!({}));
    assert_eq!(route_sealed(&node, &request)["code"], "device_not_approved");
    fs::remove_dir_all(dir).unwrap();
}

const DAY_SECS: u64 = 86_400;

/// This computer's own time, in Unix seconds.
fn system_secs() -> u64 {
    u64::try_from(OffsetDateTime::now_utc().unix_timestamp()).unwrap()
}

fn browser_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn public_of(key: &SigningKey) -> [u8; 32] {
    key.verifying_key().to_bytes()
}

/// A request id (32 lowercase hex characters) for `n`.
fn request_id(n: u64) -> String {
    format!("{n:032x}")
}

type SharedDb = StdArc<StdMutex<rusqlite::Connection>>;

/// A linked node whose device list is kept in a database the test holds.
fn linked_with_db(
    name: &str,
    audit: Option<StdArc<crate::audit::AuditLog>>,
) -> (CloudNode, PathBuf, SharedDb) {
    let dir = temp_dir(name);
    let mut node = CloudNode::open(dir.clone()).unwrap();
    let db = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    node.attach_devices(StdArc::clone(&db), audit).unwrap();
    node.install_linked_for_test("http://127.0.0.1:9", TENANT, NODE, 3)
        .unwrap();
    (node, dir, db)
}

/// The highest sealing-key generation stored for the link.
fn stored_gen(db: &SharedDb) -> u32 {
    let gen: i64 = db
        .lock()
        .unwrap()
        .query_row(
            "SELECT highest_sealing_gen FROM device_trust_state WHERE node_id = ?1",
            [NODE],
            |row| row.get(0),
        )
        .unwrap();
    u32::try_from(gen).unwrap()
}

fn stored_entries(db: &SharedDb) -> i64 {
    db.lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM device_log", [], |row| row.get(0))
        .unwrap()
}

fn read_anchor_file(dir: &std::path::Path) -> device_trust::Anchor {
    let text = fs::read_to_string(dir.join(devices::ANCHOR_FILE)).unwrap();
    device_trust::Anchor::parse_text(&text).unwrap()
}

/// The `device_trust` of a pull made with this computer's clock `ahead`
/// seconds on and the monotonic clock `later` on.
fn device_trust_later(
    node: &CloudNode,
    ahead: u64,
    later: Duration,
) -> device_trust::DeviceTrustProof {
    let proof = node
        .with_devices(|devices, link, now, at| devices.proof(link, now + ahead, at + later))
        .unwrap()
        .expect("the approved device list is usable");
    device_trust::DeviceTrustProof::from_json(&proof).unwrap()
}

/// Route `request` with this computer's clock `ahead` seconds on and the
/// monotonic clock `later` on.
fn route_later(
    node: &CloudNode,
    request: &RemoteConfigRequest,
    ahead: u64,
    later: Duration,
) -> devices::Routed {
    node.with_devices(|devices, link, now, at| {
        devices.route(
            link,
            &request.method,
            &request.request_id,
            &request.params,
            now + ahead,
            at + later,
        )
    })
    .unwrap()
}

fn reset_list(node: &CloudNode) -> Result<Value> {
    node.with_devices(|devices, link, now, at| devices.reset(link, now, at))
        .unwrap()
}

/// An operation on the current list signed by the approved device `signer`.
fn signed_op(
    node: &CloudNode,
    signer: &SigningKey,
    op_id: u8,
    iat: u64,
    exp: u64,
    target: device_trust::Target,
) -> device_trust::SignedOp {
    let list = node
        .with_devices(|devices, _, _, _| *devices.log().unwrap().list_id())
        .unwrap();
    device_trust::Operation {
        op_id: [op_id; 16],
        node: NODE.into(),
        node_key: device_trust::ops::node_key(&identity_public(node)),
        tenant: TENANT.into(),
        list,
        iat,
        exp,
        signer: device_trust::OpSigner::Device(public_of(signer)),
        target,
    }
    .sign(signer)
    .unwrap()
}

/// The cloud relay's own (unsigned, unsealed) `devices.apply` of `target`.
fn relay_apply(node: &CloudNode, op_id: u8, target: device_trust::Target) -> RemoteConfigRequest {
    let o = node
        .with_devices(|devices, link, now, _| {
            let log = devices.log().unwrap();
            let iat = log.state().clock(now);
            device_trust::Operation {
                op_id: [op_id; 16],
                node: NODE.into(),
                node_key: device_trust::ops::node_key(&link.ik.verifying_key().to_bytes()),
                tenant: TENANT.into(),
                list: *log.list_id(),
                iat,
                exp: iat + 60,
                signer: device_trust::OpSigner::Relay,
                target,
            }
            .to_text()
        })
        .unwrap();
    RemoteConfigRequest {
        request_id: request_id(u64::from(op_id) + 9000),
        method: "devices.apply".into(),
        params: json!({"ops": [{"o": o}]}),
        session_id: None,
    }
}

fn add_browser(
    public: [u8; 32],
    role: device_trust::DeviceRole,
    expires_at: Option<u64>,
) -> device_trust::Target {
    device_trust::Target::Add(device_trust::AddTarget {
        public,
        kind: device_trust::DeviceKind::Browser,
        user_id: BROWSER_USER.into(),
        role: Some(role),
        label: "Second laptop".into(),
        policy: Value::Null,
        expires_at,
    })
}

fn is_handled(routed: &devices::Routed) -> bool {
    matches!(routed, devices::Routed::Handle { .. })
}

/// An approved owner sends signed operations in a sealed `devices.apply`:
/// each is applied in order, one refused does not stop the rest, and the
/// sealed result names each operation's outcome.
#[test]
fn a_sealed_devices_apply_applies_each_signed_operation_in_order() {
    let (node, dir, _db) = linked_with_db("devices-sealed-apply", None);
    let owner = browser_key(50);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let second = browser_key(51);
    let never = browser_key(52);
    let now = system_secs();
    let ops = [
        signed_op(
            &node,
            &owner,
            1,
            now - 60,
            now + 600,
            add_browser(public_of(&second), device_trust::DeviceRole::Viewer, None),
        ),
        signed_op(
            &node,
            &owner,
            2,
            now - 60,
            now + 600,
            device_trust::Target::Revoke {
                public: public_of(&never),
            },
        ),
        signed_op(
            &node,
            &owner,
            3,
            now - 60,
            now + 600,
            add_browser(public_of(&second), device_trust::DeviceRole::Admin, None),
        ),
        signed_op(
            &node,
            &owner,
            4,
            now - 60,
            now + 600,
            device_trust::Target::SetRole {
                public: public_of(&second),
                role: device_trust::DeviceRole::Viewer,
            },
        ),
    ];
    let signed: Vec<Value> = ops.iter().map(device_trust::SignedOp::to_json).collect();
    let p = json!({ "ops": signed });
    let request = browser_request(&node, &owner, "devices.apply", &request_id(1), &p);
    let reply = route_sealed(&node, &request);
    assert_eq!(reply["ok"], true, "{reply:?}");
    assert!(reply["head"].is_object());
    let applied = device_trust::ApplyResult::from_json(&reply["result"]).unwrap();
    let results: Vec<(Option<[u8; 16]>, &str)> = applied
        .results
        .iter()
        .map(|result| (result.op_id, result.result.as_str()))
        .collect();
    assert_eq!(
        results,
        [
            (Some([1; 16]), "accept"),
            (Some([2; 16]), "accept"),
            (Some([3; 16]), "already_active"),
            (Some([4; 16]), "no_change"),
        ]
    );
    let listed = node
        .with_devices(|devices, _, _, _| devices.log().unwrap().seq())
        .unwrap();
    assert_eq!(listed, 3, "the pairing and two changes");
    let request = browser_request(&node, &second, "events.list", &request_id(2), &json!({}));
    assert!(is_handled(&node.route_portal_request(&request)));
    // The key revoked before it was ever added can never be paired.
    let request = pairing_request(
        &node,
        &never,
        BROWSER_USER,
        device_trust::DeviceRole::Viewer,
        &request_id(3),
    );
    let reply = route_sealed(&node, &request);
    assert_eq!(
        (&reply["ok"], &reply["code"]),
        (&json!(false), &json!("tombstoned"))
    );
    fs::remove_dir_all(dir).unwrap();
}

/// A request made with a freshness value no longer accepted is answered
/// sealed, with the current value so the browser can send it once more,
/// and is not used up.
#[test]
fn a_stale_request_is_answered_sealed_with_the_current_freshness_value() {
    let (node, dir, _db) = linked_with_db("devices-stale", None);
    let owner = browser_key(53);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let proof = device_trust_now(&node);
    let stale = browser_request_with(
        &node,
        [0xab; 16],
        &proof.sealing,
        &owner,
        "events.list",
        &request_id(10),
        &json!({}),
    );
    let reply = route_sealed(&node, &stale);
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["code"], "stale");
    assert_eq!(reply["rn"], device_trust::wire::b64(&proof.rn));
    assert!(reply["head"].is_object());
    assert_eq!(
        node.with_devices(|devices, _, _, _| devices.replay_len())
            .unwrap(),
        0
    );
    // Sent again with the current value, the same request runs.
    let again = browser_request_with(
        &node,
        proof.rn,
        &proof.sealing,
        &owner,
        "events.list",
        &request_id(10),
        &json!({}),
    );
    assert!(is_handled(&node.route_portal_request(&again)));
    fs::remove_dir_all(dir).unwrap();
}

/// When the sealing key is replaced, the previous key still opens requests
/// for 10 minutes; after that the browser is told to fetch the new key.
#[test]
fn the_previous_sealing_key_opens_requests_for_ten_minutes_after_a_rotation() {
    let (node, dir, _db) = linked_with_db("devices-rotation-grace", None);
    let owner = browser_key(54);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let before = device_trust_now(&node);
    let first = browser_request_with(
        &node,
        before.rn,
        &before.sealing,
        &owner,
        "events.list",
        &request_id(20),
        &json!({}),
    );
    let second = browser_request_with(
        &node,
        before.rn,
        &before.sealing,
        &owner,
        "events.list",
        &request_id(21),
        &json!({}),
    );
    // 31 days on, the key is replaced at the next pull.
    let rotated = device_trust_later(&node, 31 * DAY_SECS, Duration::ZERO);
    assert_eq!(rotated.sealing.gen, before.sealing.gen + 1);
    assert_ne!(rotated.sealing.seal_pub, before.sealing.seal_pub);
    assert!(is_handled(&route_later(
        &node,
        &first,
        31 * DAY_SECS,
        Duration::from_secs(60),
    )));
    assert!(matches!(
        route_later(&node, &second, 31 * DAY_SECS, Duration::from_secs(11 * 60)),
        devices::Routed::Done(Err(code)) if code == "sealing_key_changed"
    ));
    fs::remove_dir_all(dir).unwrap();
}

/// A new sealing key's generation is stored before the key file is
/// written: when it cannot be stored, the key is neither written nor used.
#[cfg(unix)]
#[test]
fn a_new_sealing_keys_generation_is_stored_before_its_file_is_written() {
    let (node, dir, db) = linked_with_db("devices-rotation-stored", None);
    let file_gen = || {
        let bytes = fs::read(dir.join(devices::SEALING_KEY_FILE)).unwrap();
        device_trust::SealingKey::from_file_bytes(&bytes)
            .unwrap()
            .gen()
    };
    let start = device_trust_now(&node).sealing.gen;
    assert_eq!((file_gen(), stored_gen(&db)), (start, start));

    let rotated = device_trust_later(&node, 31 * DAY_SECS, Duration::ZERO)
        .sealing
        .gen;
    assert_eq!(rotated, start + 1);
    assert_eq!((file_gen(), stored_gen(&db)), (rotated, rotated));

    // The generation cannot be stored now: no new key is written or shown.
    db.lock()
        .unwrap()
        .execute("DELETE FROM device_trust_state", [])
        .unwrap();
    let kept = device_trust_later(&node, 62 * DAY_SECS, Duration::ZERO).sealing;
    assert_eq!(kept.gen, rotated);
    assert_eq!(file_gen(), rotated);
    fs::remove_dir_all(dir).unwrap();
}

/// A start that can neither read nor write the sealing key file uses a new
/// key one generation up, from memory only; the list still works.
#[cfg(unix)]
#[test]
fn a_start_without_a_usable_sealing_key_file_uses_a_new_key_from_memory() {
    let (node, dir, db) = linked_with_db("devices-key-in-memory", None);
    let owner = browser_key(55);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let before = device_trust_now(&node).sealing;
    let key_file = dir.join(devices::SEALING_KEY_FILE);
    fs::remove_file(&key_file).unwrap();
    fs::create_dir(&key_file).unwrap();

    node.attach_devices(StdArc::clone(&db), None).unwrap();
    let after = device_trust_now(&node).sealing;
    assert!(after.gen > before.gen);
    assert_ne!(after.seal_pub, before.seal_pub);
    assert_eq!(stored_gen(&db), after.gen);
    assert!(node
        .with_devices(|devices, _, _, _| devices.key_in_memory_only())
        .unwrap());
    assert!(key_file.is_dir(), "nothing was written over it");
    assert_eq!(
        node.report().unwrap().devices,
        json!({"count": 1, "owners": 1, "problem": null})
    );
    let request = browser_request(&node, &owner, "events.list", &request_id(30), &json!({}));
    assert!(is_handled(&node.route_portal_request(&request)));
    fs::remove_dir_all(dir).unwrap();
}

/// A list whose stored entries cannot be read is damaged: portal requests,
/// the relay and pairing are refused until a local admin resets it.
#[test]
fn a_damaged_device_list_refuses_portal_requests_until_it_is_reset() {
    let (node, dir, db) = linked_with_db("devices-damaged", None);
    let owner = browser_key(56);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let request = browser_request(&node, &owner, "events.list", &request_id(40), &json!({}));
    let relay = relay_apply(
        &node,
        40,
        device_trust::Target::Revoke {
            public: public_of(&owner),
        },
    );
    db.lock()
        .unwrap()
        .execute(
            "INSERT INTO device_log \
             SELECT node_id, list_id, seq + 1, origin, o, sig, x'00', applied_at \
             FROM device_log WHERE seq = 1",
            [],
        )
        .unwrap();

    node.attach_devices(StdArc::clone(&db), None).unwrap();
    assert_eq!(node.report().unwrap().devices["problem"], "damaged");
    assert!(node
        .with_devices(|devices, link, now, at| devices.proof(link, now, at))
        .unwrap()
        .is_none());
    assert!(refused_plain(&node, &request, "device_list_damaged"));
    assert!(refused_plain(&node, &relay, "device_list_damaged"));
    assert!(node
        .with_devices(|devices, link, now, at| {
            devices.pair_code(link, None, device_trust::DeviceKind::Browser, now, at)
        })
        .unwrap()
        .is_err());

    assert_eq!(reset_list(&node).unwrap()["seq"], 0);
    assert_eq!(
        node.report().unwrap().devices,
        json!({"count": 0, "owners": 0, "problem": null})
    );
    fs::remove_dir_all(dir).unwrap();
}

/// A database ahead of its anchor (a crash after the commit) is used, and
/// the anchor is brought up to date.
#[test]
fn a_database_ahead_of_its_anchor_is_used_and_the_anchor_rewritten() {
    let (node, dir, db) = linked_with_db("devices-db-ahead", None);
    let anchor_path = dir.join(devices::ANCHOR_FILE);
    let empty_anchor = fs::read(&anchor_path).unwrap();
    let owner = browser_key(57);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    assert_eq!(read_anchor_file(&dir).seq, 1);
    // The anchor written before the pairing, as if the recorder stopped
    // between the commit and the anchor.
    fs::write(&anchor_path, &empty_anchor).unwrap();
    assert_eq!(read_anchor_file(&dir).seq, 0);

    node.attach_devices(StdArc::clone(&db), None).unwrap();
    assert_eq!(
        node.report().unwrap().devices,
        json!({"count": 1, "owners": 1, "problem": null})
    );
    let anchor = read_anchor_file(&dir);
    let head = device_trust_now(&node).head;
    assert_eq!(
        (anchor.seq, anchor.head, anchor.list),
        (1, head.head, head.list)
    );
    let request = browser_request(&node, &owner, "events.list", &request_id(50), &json!({}));
    assert!(is_handled(&node.route_portal_request(&request)));
    fs::remove_dir_all(dir).unwrap();
}

/// A local reset of a working list starts over: a new, empty list, a new
/// sealing key of a higher generation (the previous one dropped at once),
/// a new freshness value and an empty replay cache. A request captured
/// before the reset is never served after it, not even once the same
/// browser key is paired again.
#[test]
fn a_reset_of_a_healthy_list_starts_over_with_a_new_sealing_key_and_freshness() {
    let (node, dir, db) = linked_with_db("devices-reset", None);
    let owner = browser_key(58);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let before = device_trust_now(&node);
    let captured = browser_request_with(
        &node,
        before.rn,
        &before.sealing,
        &owner,
        "events.list",
        &request_id(60),
        &json!({}),
    );
    let served = browser_request(&node, &owner, "events.list", &request_id(61), &json!({}));
    assert!(is_handled(&node.route_portal_request(&served)));
    assert_eq!(
        node.with_devices(|devices, _, _, _| devices.replay_len())
            .unwrap(),
        1
    );

    let reset = reset_list(&node).unwrap();
    assert_eq!(reset["seq"], 0);
    assert_ne!(reset["list"], device_trust::wire::b64(&before.head.list));
    assert_eq!(
        node.report().unwrap().devices,
        json!({"count": 0, "owners": 0, "problem": null})
    );
    assert_eq!(stored_entries(&db), 0);
    assert_eq!(
        node.with_devices(|devices, _, _, _| devices.replay_len())
            .unwrap(),
        0
    );
    let after = device_trust_now(&node);
    assert!(after.sealing.gen > before.sealing.gen);
    assert_eq!(stored_gen(&db), after.sealing.gen);
    assert_ne!(after.rn, before.rn);
    assert_eq!(after.head.seq, 0);
    let anchor = read_anchor_file(&dir);
    assert_eq!((anchor.list, anchor.seq), (after.head.list, 0));

    assert!(refused_plain(&node, &captured, "sealing_key_changed"));
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    assert!(refused_plain(&node, &captured, "sealing_key_changed"));
    // Sealed to the new key but with the freshness value from before.
    let current = device_trust_now(&node);
    let old_rn = browser_request_with(
        &node,
        before.rn,
        &current.sealing,
        &owner,
        "events.list",
        &request_id(60),
        &json!({}),
    );
    let reply = route_sealed(&node, &old_rn);
    assert_eq!(reply["code"], "stale");
    assert_eq!(reply["rn"], device_trust::wire::b64(&current.rn));
    fs::remove_dir_all(dir).unwrap();
}

/// Once a reset has emptied the stored list, the old list is not served
/// from memory: when the new anchor cannot be written, the reset fails and
/// every remote device stays refused until a reset succeeds.
#[cfg(unix)]
#[test]
fn a_reset_whose_anchor_cannot_be_written_leaves_remote_devices_refused() {
    let (node, dir, db) = linked_with_db("devices-reset-fails", None);
    let owner = browser_key(59);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let request = browser_request(&node, &owner, "events.list", &request_id(70), &json!({}));
    let relay = relay_apply(
        &node,
        70,
        device_trust::Target::Revoke {
            public: public_of(&owner),
        },
    );
    let anchor = dir.join(devices::ANCHOR_FILE);
    fs::remove_file(&anchor).unwrap();
    fs::create_dir(&anchor).unwrap();

    let refused_everywhere = |node: &CloudNode| {
        assert_eq!(node.report().unwrap().devices["problem"], "unavailable");
        assert!(refused_plain(node, &request, "device_list_unavailable"));
        assert!(refused_plain(node, &relay, "device_list_unavailable"));
        assert!(node
            .with_devices(|devices, link, now, at| devices.proof(link, now, at))
            .unwrap()
            .is_none());
        assert!(node
            .with_devices(|devices, link, now, at| {
                devices.pair_code(link, None, device_trust::DeviceKind::Browser, now, at)
            })
            .unwrap()
            .is_err());
        let listed = node
            .with_devices(|devices, link, now, at| devices.local_list(link, now, at))
            .unwrap();
        assert_eq!(listed["problem"], "unavailable");
        assert_eq!(listed["devices"], json!([]));
    };

    assert!(reset_list(&node).is_err());
    assert_eq!(stored_entries(&db), 0, "the database step was made");
    refused_everywhere(&node);

    // A reset without a usable stored state fails the same way.
    db.lock()
        .unwrap()
        .execute("DELETE FROM device_trust_state", [])
        .unwrap();
    assert!(reset_list(&node).is_err());
    refused_everywhere(&node);

    // Once the anchor can be written, a reset brings back an empty list.
    fs::remove_dir(&anchor).unwrap();
    assert_eq!(reset_list(&node).unwrap()["seq"], 0);
    assert_eq!(
        node.report().unwrap().devices,
        json!({"count": 0, "owners": 0, "problem": null})
    );
    assert_eq!(read_anchor_file(&dir).seq, 0);
    let request = browser_request(&node, &owner, "events.list", &request_id(71), &json!({}));
    assert_eq!(route_sealed(&node, &request)["code"], "device_not_approved");
    fs::remove_dir_all(dir).unwrap();
}

/// A local admin raises and lowers roles and revokes devices, by device id
/// or (for a key never on the list) by key.
#[test]
fn a_local_admin_changes_roles_and_revokes_approved_devices() {
    let (node, dir, _db) = linked_with_db("devices-local-admin", None);
    let owner = browser_key(60);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let viewer = browser_key(61);
    pair_browser(
        &node,
        &viewer,
        BROWSER_USER,
        device_trust::DeviceRole::Viewer,
    );
    let viewer_id = device_trust::device_id(&public_of(&viewer));
    let set_role = |params: Value| {
        node.with_devices(|devices, link, now, at| {
            devices.set_role(link, params.as_object().unwrap(), now, at)
        })
        .unwrap()
    };
    let revoke = |params: Value| {
        node.with_devices(|devices, link, now, at| {
            devices.revoke(link, params.as_object().unwrap(), now, at)
        })
        .unwrap()
    };

    let request = browser_request(
        &node,
        &viewer,
        "camera.update",
        &request_id(80),
        &json!({"id": "cam-1"}),
    );
    assert_eq!(route_sealed(&node, &request)["code"], "not_allowed");
    assert_eq!(
        set_role(json!({"device_id": viewer_id, "role": "admin"})).unwrap(),
        json!({"result": "accept", "device_id": viewer_id, "role": "admin"})
    );
    let request = browser_request(
        &node,
        &viewer,
        "camera.update",
        &request_id(81),
        &json!({"id": "cam-1"}),
    );
    assert!(is_handled(&node.route_portal_request(&request)));
    assert_eq!(
        set_role(json!({"device_id": viewer_id, "role": "admin"})).unwrap()["result"],
        "no_change"
    );
    assert!(set_role(json!({"device_id": viewer_id, "role": "root"})).is_err());
    assert!(set_role(json!({"device_id": "no-such-device", "role": "viewer"})).is_err());

    assert_eq!(
        revoke(json!({"device_id": viewer_id})).unwrap(),
        json!({"result": "accept", "device_id": viewer_id})
    );
    let request = browser_request(&node, &viewer, "events.list", &request_id(82), &json!({}));
    assert_eq!(route_sealed(&node, &request)["code"], "device_not_approved");

    let never = browser_key(62);
    let never_id = device_trust::device_id(&public_of(&never));
    assert_eq!(
        revoke(json!({"pub": device_trust::wire::b64(&public_of(&never))})).unwrap(),
        json!({"result": "accept", "device_id": never_id})
    );
    assert!(revoke(json!({"pub": "not a key"})).is_err());
    let request = pairing_request(
        &node,
        &never,
        BROWSER_USER,
        device_trust::DeviceRole::Viewer,
        &request_id(83),
    );
    assert_eq!(route_sealed(&node, &request)["code"], "tombstoned");
    let listed = node
        .with_devices(|devices, link, now, at| devices.local_list(link, now, at))
        .unwrap();
    assert_eq!(listed["devices"].as_array().unwrap().len(), 1);
    fs::remove_dir_all(dir).unwrap();
}

/// Every change to the list is audited as who made it: a pairing and a
/// device's own change as that portal user and device, the relay's change
/// as the portal, and a list found rolled back as the recorder itself.
#[tokio::test]
async fn changes_to_the_device_list_are_audited_as_who_made_them() {
    let audit_db: SharedDb = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    let audit = StdArc::new(crate::audit::AuditLog::new(StdArc::clone(&audit_db)));
    let (node, dir, _db) = linked_with_db("devices-audit", Some(StdArc::clone(&audit)));
    let owner = browser_key(63);
    let owner_id = device_trust::device_id(&public_of(&owner));
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let viewer = browser_key(64);
    let viewer_id = device_trust::device_id(&public_of(&viewer));
    pair_browser(
        &node,
        &viewer,
        BROWSER_USER,
        device_trust::DeviceRole::Viewer,
    );
    let now = system_secs();
    let raise = signed_op(
        &node,
        &owner,
        90,
        now - 60,
        now + 600,
        device_trust::Target::SetRole {
            public: public_of(&viewer),
            role: device_trust::DeviceRole::Admin,
        },
    );
    let request = browser_request(
        &node,
        &owner,
        "devices.apply",
        &request_id(90),
        &json!({"ops": [raise.to_json()]}),
    );
    assert_eq!(route_sealed(&node, &request)["ok"], true);
    let relay = relay_apply(
        &node,
        91,
        device_trust::Target::Revoke {
            public: public_of(&viewer),
        },
    );
    assert!(matches!(
        node.route_portal_request(&relay),
        devices::Routed::Done(Ok(_))
    ));
    // A database put back without the list the anchor names.
    let restored: SharedDb = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    node.attach_devices(restored, Some(StdArc::clone(&audit)))
        .unwrap();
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
    let portal_user = format!("portal:{BROWSER_USER}");
    let expected: Vec<Seen> = vec![
        (
            "device_added".to_owned(),
            portal_user.clone(),
            format!("cloud:{owner_id}"),
            owner_id.clone(),
            json!({"by": "local"}),
        ),
        (
            "device_added".to_owned(),
            portal_user.clone(),
            format!("cloud:{viewer_id}"),
            viewer_id.clone(),
            json!({"by": "local"}),
        ),
        (
            "device_role_changed".to_owned(),
            portal_user,
            format!("cloud:{owner_id}"),
            viewer_id.clone(),
            json!({"by": "device", "from": "viewer", "to": "admin"}),
        ),
        (
            "device_revoked".to_owned(),
            "portal".to_owned(),
            "cloud".to_owned(),
            viewer_id,
            json!({"by": "relay"}),
        ),
        (
            "device_list_rolled_back".to_owned(),
            "system".to_owned(),
            String::new(),
            NODE.to_owned(),
            json!({"stored_seq": null, "anchor_seq": 4}),
        ),
    ];
    assert_eq!(seen, expected);
    fs::remove_dir_all(dir).unwrap();
}

/// What the logs are given while pairing: the reason a pairing was
/// refused, never the code, its QR address or a MAC.
#[derive(Clone, Default)]
struct CapturedLog(StdArc<StdMutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A pairing code comes with its QR code twice: as SVG for the desktop app
/// and as Unicode text for a terminal, both of the same pairing address.
#[test]
fn a_pairing_code_carries_its_qr_code_for_the_app_and_a_terminal() {
    let (node, dir, _db) = linked_with_db("devices-pair-code-qr", None);
    let shown = node
        .with_devices(|devices, link, now, at| {
            devices.pair_code(
                link,
                Some(device_trust::DeviceRole::Admin),
                device_trust::DeviceKind::Phone,
                now,
                at,
            )
        })
        .unwrap()
        .unwrap();
    let url = shown["qr_url"].as_str().unwrap();
    assert!(url.starts_with(device_trust::pairing::PAIR_URL));
    assert!(shown["qr_svg"].as_str().unwrap().contains("<svg"));
    let terminal = shown["qr_terminal"].as_str().unwrap();
    assert_eq!(
        terminal,
        device_trust::pairing::qr_unicode(url).unwrap(),
        "the terminal QR code encodes the pairing address"
    );
    assert!(terminal.lines().count() > 10);
    assert_eq!(shown["code"].as_str().unwrap().replace('-', "").len(), 16);
    assert_eq!(shown["role"], "admin");
    assert_eq!(shown["kind"], "phone");
    assert_eq!(shown["expires_in_secs"], 600);
    assert_eq!(shown["fingerprint"], node.report().unwrap().fingerprint);
    fs::remove_dir_all(dir).unwrap();
}

/// Every `devices.pair` refused before its MAC matched gets the same sealed
/// answer, so a key not on the list cannot learn whether an admin is
/// pairing; tries are counted as before; the reason is in the recorder's
/// log, and the pairing code, its QR address and the MACs never are.
#[test]
fn every_pairing_refusal_gets_one_answer_and_the_code_is_never_logged() {
    let log = CapturedLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    let secrets = tracing::subscriber::with_default(subscriber, || {
        let (node, dir, _db) = linked_with_db("devices-pairing-refusals", None);
        let browser = browser_key(65);
        let other = browser_key(66);
        let new_code = || {
            node.with_devices(|devices, link, now, at| {
                devices.pair_code(link, None, device_trust::DeviceKind::Browser, now, at)
            })
            .unwrap()
            .unwrap()
        };
        let shown = new_code();
        let code = shown["code"].as_str().unwrap().to_owned();
        let secret = device_trust::PairingSecret::parse(&code).unwrap();
        let wrong = device_trust::PairingSecret::from_bytes([0x11; 10]);
        let good = pairing_params(&node, &secret, public_of(&browser), BROWSER_USER, TENANT);
        let mut claims_role = good.clone();
        claims_role["role"] = json!("owner");
        let mut n = 100;
        let mut send = |signer: &SigningKey, p: &Value| {
            n += 1;
            let request = browser_request(&node, signer, "devices.pair", &request_id(n), p);
            route_sealed(&node, &request)
        };
        let failures = || {
            node.with_devices(|devices, link, now, at| devices.local_list(link, now, at))
                .unwrap()["pairing"]["failures"]
                .clone()
        };
        let mut refusals = vec![
            // A MAC under another code: one try.
            send(
                &browser,
                &pairing_params(&node, &wrong, public_of(&browser), BROWSER_USER, TENANT),
            ),
            // Another organisation, another signer, a bad user id, a role
            // claimed: no try.
            send(
                &browser,
                &pairing_params(
                    &node,
                    &secret,
                    public_of(&browser),
                    BROWSER_USER,
                    "another-tenant",
                ),
            ),
            send(&other, &good),
            send(
                &browser,
                &pairing_params(&node, &secret, public_of(&browser), "user:owner", TENANT),
            ),
            send(&browser, &claims_role),
        ];
        assert_eq!(failures(), 1, "only a wrong MAC uses a try");
        // Four more wrong MACs end the code; then there is none.
        for _ in 0..4 {
            refusals.push(send(
                &browser,
                &pairing_params(&node, &wrong, public_of(&browser), BROWSER_USER, TENANT),
            ));
        }
        assert_eq!(failures(), Value::Null, "the code has ended");
        refusals.push(send(&browser, &good));
        // A code that has expired.
        let expired_code = new_code();
        let expired_secret =
            device_trust::PairingSecret::parse(expired_code["code"].as_str().unwrap()).unwrap();
        let later = Duration::from_secs(11 * 60);
        let proof = device_trust_later(&node, 0, later);
        let expired = browser_request_with(
            &node,
            proof.rn,
            &proof.sealing,
            &browser,
            "devices.pair",
            &request_id(200),
            &pairing_params(
                &node,
                &expired_secret,
                public_of(&browser),
                BROWSER_USER,
                TENANT,
            ),
        );
        match route_later(&node, &expired, 0, later) {
            devices::Routed::Done(Ok(answer)) => {
                refusals.push(open_browser_reply(&expired, &answer))
            }
            _ => panic!("the expired code was not answered sealed"),
        }

        for reply in &refusals {
            assert_eq!(reply["ok"], false, "{reply:?}");
            assert_eq!(reply["code"], device_trust::PAIRING_REFUSED, "{reply:?}");
            assert_eq!(reply["error"], "The pairing request was refused");
            assert!(reply.get("rn").is_none());
        }
        assert_eq!(refusals.len(), 11);

        // With a current code, the same browser pairs.
        let last = new_code();
        let last_secret =
            device_trust::PairingSecret::parse(last["code"].as_str().unwrap()).unwrap();
        let last_params = pairing_params(
            &node,
            &last_secret,
            public_of(&browser),
            BROWSER_USER,
            TENANT,
        );
        let paired = send(&browser, &last_params);
        assert_eq!(paired["ok"], true, "{paired:?}");
        fs::remove_dir_all(dir).unwrap();

        let mut secrets = Vec::new();
        for shown in [&shown, &expired_code, &last] {
            let code = shown["code"].as_str().unwrap().to_owned();
            secrets.push(code.replace('-', ""));
            secrets.push(shown["qr_url"].as_str().unwrap().to_owned());
            secrets.push(code);
        }
        for p in [&good, &last_params] {
            secrets.push(p["mac"].as_str().unwrap().to_owned());
        }
        secrets
    });
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for reason in [
        "wrong_mac",
        "wrong_tenant",
        "wrong_signer",
        "bad_device",
        "malformed",
        "too_many_failures",
        "no_code",
        "expired",
    ] {
        assert!(
            logged.contains(&format!("reason=\"{reason}\""))
                || logged.contains(&format!("reason={reason}")),
            "{reason} is not logged"
        );
    }
    for secret in secrets {
        assert!(!logged.contains(&secret), "logged: {secret}");
    }
}

/// The device rules follow this computer's own clock: moving the
/// cloud-corrected clock by nearly two days either way changes no grant's
/// `iat` or `exp` check, no device's expiry, and no time the list records.
#[test]
fn device_rules_follow_this_computers_clock_whatever_the_cloud_says() {
    let (node, dir, db) = linked_with_db("devices-local-clock", None);
    let owner = browser_key(67);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let clock = node.clock();
    let nearly_two_days = TimeDuration::hours(48) - TimeDuration::minutes(1);
    for (n, shift) in [nearly_two_days, -nearly_two_days, TimeDuration::ZERO]
        .into_iter()
        .enumerate()
    {
        let local_time = clock.system_now();
        let server = (local_time + shift)
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        clock.observe_server_time(&server, local_time, local_time);
        let applied = clock.now() - clock.system_now();
        assert!(
            (applied - shift).abs() < TimeDuration::seconds(1),
            "{n}: the cloud's clock is {applied} off"
        );

        let local = system_secs();
        let given = node.with_devices(|_, _, now, _| now).unwrap();
        assert!(
            given.abs_diff(local) <= 5,
            "{n}: {given} given, {local} here"
        );
        let seed = 70 + u8::try_from(n).unwrap() * 3;
        let expiring = browser_key(seed + 2);
        let ops = [
            // Issued more than a day ahead of this computer's clock.
            signed_op(
                &node,
                &owner,
                seed,
                local + DAY_SECS + 3600,
                local + DAY_SECS + 7200,
                add_browser(
                    public_of(&browser_key(seed)),
                    device_trust::DeviceRole::Viewer,
                    None,
                ),
            ),
            // Expired by this computer's clock.
            signed_op(
                &node,
                &owner,
                seed + 1,
                local - 7200,
                local - 60,
                add_browser(
                    public_of(&browser_key(seed + 1)),
                    device_trust::DeviceRole::Viewer,
                    None,
                ),
            ),
            // Valid now, for a browser approved for an hour.
            signed_op(
                &node,
                &owner,
                seed + 2,
                local - 60,
                local + 600,
                add_browser(
                    public_of(&expiring),
                    device_trust::DeviceRole::Viewer,
                    Some(local + 3600),
                ),
            ),
        ];
        let results = node
            .with_devices(|devices, link, now, at| {
                ops.iter()
                    .map(|op| devices.apply_signed_for_test(link, op, now, at))
                    .collect::<Vec<_>>()
            })
            .unwrap();
        assert_eq!(results, ["future_iat", "expired", "accept"], "{n}");

        // The browser approved for an hour is served and counted.
        let request = browser_request(
            &node,
            &expiring,
            "events.list",
            &request_id(300 + n as u64),
            &json!({}),
        );
        assert!(is_handled(&node.route_portal_request(&request)), "{n}");
        assert_eq!(node.report().unwrap().devices["count"], 2 + n, "{n}");

        // The entry, the head and the sealing key carry this computer's time.
        let applied_at: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT MAX(applied_at) FROM device_log", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(
            u64::try_from(applied_at).unwrap().abs_diff(local) <= 5,
            "{n}"
        );
        let proof = device_trust_now(&node);
        assert!(proof.head.signed_at.abs_diff(local) <= 5, "{n}");
        assert!(proof.sealing.not_before.abs_diff(local) <= 120, "{n}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_pinned_build_accepts_only_its_own_cloud() {
    let options = CloudOptions::pinned_to(Some("https://cloud.example.com/"));
    assert_eq!(
        options.endpoint.as_deref(),
        Some("https://cloud.example.com")
    );
    assert!(!options.policy.allow_loopback_http);

    for own in ["https://cloud.example.com", "https://cloud.example.com/"] {
        assert!(
            CloudEndpoint::parse_with(own, options.policy).is_ok(),
            "{own}"
        );
    }
    for other in [
        "https://other.example.com",
        "https://cloud.example.com.evil.example",
        "http://127.0.0.1:8000",
    ] {
        let error = CloudEndpoint::parse_with(other, options.policy).unwrap_err();
        assert!(
            error.to_string().contains("links only to NeuroWatch Cloud"),
            "{other}: {error}"
        );
    }
}

#[test]
fn a_release_build_links_only_to_neurowatch_cloud_whatever_its_settings() {
    for (endpoint, loopback) in [
        (None, None),
        (Some("http://127.0.0.1:8000"), Some("1")),
        (Some("https://other.example.com"), None),
    ] {
        let options = CloudOptions::for_build(false, endpoint, loopback);
        assert_eq!(options, CloudOptions::pinned_to(Some(NEUROWATCH_CLOUD)));
        assert_eq!(options.endpoint.as_deref(), Some("https://neurowatch.app"));
        assert!(!options.policy.allow_loopback_http);
    }
}

#[test]
fn a_development_build_uses_its_development_cloud_else_neurowatch_cloud() {
    let dev = CloudOptions::for_build(true, Some("http://127.0.0.1:8000/"), Some("1"));
    assert_eq!(dev.endpoint.as_deref(), Some("http://127.0.0.1:8000"));
    assert!(dev.policy.allow_loopback_http);
    assert_eq!(dev.policy.pinned, None);
    for unset in [None, Some(""), Some("  ")] {
        assert_eq!(
            CloudOptions::for_build(true, unset, None),
            CloudOptions::pinned_to(Some(NEUROWATCH_CLOUD))
        );
    }
}

#[test]
fn a_release_built_without_a_cloud_url_links_nowhere() {
    let options = CloudOptions::pinned_to(None);
    assert_eq!(options.endpoint, None);
    let error = CloudEndpoint::parse_with("https://cloud.example.com", options.policy).unwrap_err();
    assert!(
        error.to_string().contains("not linked to a cloud"),
        "{error}"
    );
}

#[test]
fn a_pinned_node_refuses_a_link_started_with_another_url() {
    let dir = temp_dir("pinned-claim");
    let mut node = CloudNode::open_with_options(
        dir.clone(),
        CloudOptions::pinned_to(Some("https://cloud.example.com")),
    )
    .unwrap();
    let refused = node.prepare_claim(EnrollmentInput {
        endpoint: "https://other.example.com".into(),
        enrollment_id: "enr".into(),
        tenant_id: "ten".into(),
        expires_at: "2099-01-01T00:00:00Z".into(),
        challenge: "challenge".into(),
        transfer_proof: "proof".into(),
        display_label: "Office".into(),
    });
    assert!(refused.is_err());
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    let _ = fs::remove_dir_all(dir);
}

// ---------------------------------------------------------------------------
// A recorder whose clock is wrong (e.g. a Windows PC with the wrong time zone)
// ---------------------------------------------------------------------------

type CloudReply = Box<dyn Fn(&str, &Value) -> (u16, Value) + Send>;

/// A cloud that behaves like the portal on time: every answer carries a `Date`
/// header from the real clock, enrollment codes expire five minutes from now,
/// and signed requests whose `issued_at` is more than 15 s ahead of it or
/// whose `expires_at` has passed are refused with 401.
fn serve_real_clock_cloud(
    replies: Vec<CloudReply>,
) -> (String, StdArc<StdMutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let captured = StdArc::new(StdMutex::new(Vec::new()));
    let output = StdArc::clone(&captured);
    let task = thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut buffer).unwrap();
                bytes.extend_from_slice(&buffer[..read]);
                if let Some(position) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break position + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]).to_string();
            let path = headers
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            let length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(str::to_owned)
                })
                .unwrap()
                .parse::<usize>()
                .unwrap();
            while bytes.len() - header_end < length {
                let read = stream.read(&mut buffer).unwrap();
                bytes.extend_from_slice(&buffer[..read]);
            }
            let request: Value =
                serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap();
            output.lock().unwrap().push(request.clone());
            let now = OffsetDateTime::now_utc();
            let parse = |key: &str| {
                request[key].as_str().map(|raw| {
                    OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
                        .unwrap()
                })
            };
            let skewed = parse("issued_at")
                .is_some_and(|issued| issued > now + TimeDuration::seconds(15))
                || parse("expires_at")
                    .is_some_and(|expires| request.get("issued_at").is_some() && expires <= now);
            let (status, body) = if skewed {
                (401, json!({"detail": "node authentication failed"}))
            } else {
                reply(&path, &request)
            };
            let body = serde_json::to_vec(&body).unwrap();
            let date = now
                .format(&time::format_description::well_known::Rfc2822)
                .unwrap()
                .replace("+0000", "GMT");
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nDate: {date}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    (format!("http://{address}/"), captured, task)
}

fn in_minutes(minutes: i64) -> String {
    fmt_time(OffsetDateTime::now_utc() + TimeDuration::minutes(minutes)).unwrap()
}

fn claim_parameters_reply() -> CloudReply {
    Box::new(|_, _| {
        (
            200,
            json!({
                "protocol_version": 1, "audience": ENROLLMENT_AUDIENCE,
                "enrollment_id": ENROLLMENT, "tenant_id": TENANT,
                "expires_at": in_minutes(5),
                "challenge": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            }),
        )
    })
}

fn challenge_reply(operation: &'static str) -> CloudReply {
    Box::new(move |_, _| {
        (
            201,
            json!({"protocol_version": 1, "audience": NODE_AUDIENCE, "operation": operation,
                   "challenge": "server-one-time-challenge", "expires_at": in_minutes(2)}),
        )
    })
}

fn check_in_reply() -> CloudReply {
    Box::new(|_, request| {
        (
            200,
            json!({"node_id": request["node_id"], "auth_epoch": request["auth_epoch"],
                   "checked_in_at": fmt_time(OffsetDateTime::now_utc()).unwrap()}),
        )
    })
}

/// Sri Lanka is UTC+5:30: a PC showing the right local time with its time
/// zone set to UTC has a UTC clock 5 h 30 min ahead.
const WRONG_TIME_ZONE: TimeDuration = TimeDuration::minutes(330);

#[tokio::test]
async fn a_recorder_whose_clock_is_hours_ahead_links_and_checks_in_by_the_clouds_clock() {
    let replies: Vec<CloudReply> = vec![
        claim_parameters_reply(),
        Box::new(|_, _| {
            (
                200,
                json!({"claim_id": "6ba7b813-9dad-11d1-80b4-00c04fd430c8"}),
            )
        }),
        Box::new(|_, request| {
            (
                200,
                json!({"status": "linked", "node_id": request["node_id"]}),
            )
        }),
        challenge_reply(OPERATION),
        check_in_reply(),
    ];
    let (base, captured, server) = serve_real_clock_cloud(replies);
    let dir = temp_dir("skewed-link");
    let options = CloudOptions {
        endpoint: Some(base.trim_end_matches('/').to_owned()),
        ..dev_options()
    };
    let mut node = CloudNode::open_with_options(dir.clone(), options).unwrap();
    node.websocket = None;
    node.clock.set_local_skew(WRONG_TIME_ZONE);

    node.begin_with_code(&code(), "Colombo office".into())
        .await
        .expect("the code's expiry is judged by the cloud's clock");
    node.confirm_remote().await.unwrap();
    assert_eq!(node.status().phase, LinkPhase::Linked);
    node.check_in_once()
        .await
        .expect("signed times follow the cloud's clock");
    server.join().unwrap();

    let requests = captured.lock().unwrap();
    let issued = OffsetDateTime::parse(
        requests[4]["issued_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert!((issued - OffsetDateTime::now_utc()).abs() < TimeDuration::seconds(5));
    assert!(requests[4]["issued_at"].as_str().unwrap().ends_with('Z'));

    let report = node.report().unwrap();
    let offset = report.clock_offset_sec.unwrap();
    assert!((offset + 330 * 60).abs() <= 2, "{offset}");
    let warning = report.clock_warning.unwrap();
    assert!(
        warning.contains("5 h 30 min ahead of NeuroWatch Cloud"),
        "{warning}"
    );
    assert!(report.status.last_check_in.is_some());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_portals_server_time_is_preferred_over_the_date_header() {
    let replies: Vec<CloudReply> = vec![
        Box::new(|_, _| {
            (
                200,
                json!({
                    "protocol_version": 1, "audience": ENROLLMENT_AUDIENCE,
                    "enrollment_id": ENROLLMENT, "tenant_id": TENANT,
                    "expires_at": in_minutes(5),
                    "challenge": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "server_time": OffsetDateTime::now_utc()
                        .format(&time::format_description::well_known::Rfc3339).unwrap(),
                }),
            )
        }),
        Box::new(|_, _| {
            (
                200,
                json!({"claim_id": "6ba7b813-9dad-11d1-80b4-00c04fd430c8"}),
            )
        }),
    ];
    let (base, _captured, server) = serve_real_clock_cloud(replies);
    let dir = temp_dir("skewed-server-time");
    let options = CloudOptions {
        endpoint: Some(base.trim_end_matches('/').to_owned()),
        ..dev_options()
    };
    let mut node = CloudNode::open_with_options(dir.clone(), options).unwrap();
    node.websocket = None;
    node.clock.set_local_skew(-WRONG_TIME_ZONE);

    node.begin_with_code(&code(), "Colombo office".into())
        .await
        .unwrap();
    server.join().unwrap();
    let estimate = node.clock.measured_offset().unwrap();
    // Precise to the round trip, not just to the Date header's second.
    assert!((estimate - WRONG_TIME_ZONE).abs() < TimeDuration::milliseconds(500));
    assert!(node
        .report()
        .unwrap()
        .clock_warning
        .unwrap()
        .contains("5 h 30 min behind"));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_refusal_for_a_wrong_clock_teaches_the_offset_and_the_next_check_in_succeeds() {
    // Linked earlier, then this computer's clock fell 10 minutes behind.
    let replies: Vec<CloudReply> = vec![
        // Never reached: the cloud refuses the stale challenge request first.
        Box::new(|_, _| (500, json!({}))),
        challenge_reply(OPERATION),
        check_in_reply(),
    ];
    let (base, captured, server) = serve_real_clock_cloud(replies);
    let dir = temp_dir("skewed-refusal");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&base, TENANT, NODE, 3)
        .unwrap();
    node.clock.set_local_skew(-TimeDuration::minutes(10));

    assert!(matches!(
        node.check_in_once().await,
        Err(CloudError::Refused(401))
    ));
    node.check_in_once().await.unwrap();
    server.join().unwrap();
    assert_eq!(captured.lock().unwrap().len(), 3);
    let report = node.report().unwrap();
    assert!(report.cloud_reachable);
    assert!(report.clock_warning.unwrap().contains("10 min behind"));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn without_any_cloud_time_an_expired_looking_code_says_to_check_the_clock() {
    let (base, _captured, server) = serve_scripted(vec![(
        200,
        Some(json!({
            "protocol_version": 1, "audience": ENROLLMENT_AUDIENCE,
            "enrollment_id": ENROLLMENT, "tenant_id": TENANT,
            "expires_at": in_minutes(5),
            "challenge": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        })),
    )]);
    let dir = temp_dir("skewed-no-date");
    let options = CloudOptions {
        endpoint: Some(base.trim_end_matches('/').to_owned()),
        ..dev_options()
    };
    let mut node = CloudNode::open_with_options(dir.clone(), options).unwrap();
    node.clock.set_local_skew(WRONG_TIME_ZONE);

    let error = node
        .begin_with_code(&code(), "Colombo office".into())
        .await
        .unwrap_err()
        .to_string();
    server.join().unwrap();
    assert!(error.contains("enrollment code has expired"), "{error}");
    assert!(error.contains("time zone"), "{error}");
    assert_eq!(node.status().phase, LinkPhase::Unlinked);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_correct_clock_reports_no_offset_until_the_cloud_answers_and_no_warning() {
    let dir = temp_dir("clock-status");
    let node = CloudNode::open(dir.clone()).unwrap();
    let report = node.report().unwrap();
    assert_eq!(report.clock_offset_sec, None);
    assert_eq!(report.clock_warning, None);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["clock_offset_sec"], Value::Null);
    assert!(json.get("clock_warning").is_none());
    fs::remove_dir_all(dir).unwrap();
}

fn export_challenge(operation: &str, value: &str) -> Value {
    json!({
        "protocol_version": 1,
        "audience": NODE_AUDIENCE,
        "operation": operation,
        "challenge": value,
        "expires_at": "2099-01-01T00:01:00Z"
    })
}

fn linked_export_node(endpoint: &str, name: &str) -> (CloudNode, PathBuf) {
    let dir = temp_dir(name);
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(
        endpoint,
        "6ba7b811-9dad-11d1-80b4-00c04fd430c8",
        "6ba7b812-9dad-11d1-80b4-00c04fd430c8",
        7,
    )
    .unwrap();
    (node, dir)
}

#[tokio::test]
async fn export_jobs_are_pulled_with_a_signed_proof_and_checked() {
    let job = json!({
        "export_id": "0123456789abcdef0123456789abcdef", "camera_id": "cam-1",
        "start_ms": 1_000, "end_ms": 61_000, "max_bytes": 1_000_000
    });
    let (endpoint, captured, server) = serve_scripted(vec![
        (
            201,
            Some(export_challenge(
                EXPORT_PULL_OPERATION,
                "pull-challenge-000000000001",
            )),
        ),
        (200, Some(json!({"exports": [job]}))),
        (
            201,
            Some(export_challenge(
                EXPORT_PULL_OPERATION,
                "pull-challenge-000000000002",
            )),
        ),
        // A job with an id that is not one: nothing is run.
        (
            200,
            Some(
                json!({"exports": [{"export_id": "../../etc", "camera_id": "cam-1",
            "start_ms": 1, "end_ms": 2, "max_bytes": 1}]}),
            ),
        ),
    ]);
    let (node, dir) = linked_export_node(&endpoint, "export-pull");
    let jobs = node.pull_exports(Duration::from_secs(0)).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].camera_id, "cam-1");
    assert_eq!((jobs[0].start_ms, jobs[0].end_ms), (1_000, 61_000));
    assert!(matches!(
        node.pull_exports(Duration::from_secs(0)).await,
        Err(CloudError::Network(message)) if message == "invalid export jobs"
    ));
    server.join().unwrap();
    let requests = captured.lock().unwrap();
    assert_eq!(requests[0]["operation"], EXPORT_PULL_OPERATION);
    assert_eq!(requests[1]["challenge"], "pull-challenge-000000000001");
    assert!(requests[1]["signature"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    drop(requests);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn export_progress_is_reported_and_the_reply_says_what_next() {
    use super::exports::{ExportProgress, ExportReply};
    let (endpoint, captured, server) = serve_scripted(vec![
        (
            201,
            Some(export_challenge(
                EXPORT_REPORT_OPERATION,
                "report-challenge-0000000001",
            )),
        ),
        (200, Some(json!({"cancel": false}))),
        (
            201,
            Some(export_challenge(
                EXPORT_REPORT_OPERATION,
                "report-challenge-0000000002",
            )),
        ),
        (
            200,
            Some(
                json!({"cancel": false, "upload_url": "https://objects.example.com/e.mp4?X-Amz-Signature=1"}),
            ),
        ),
        (
            201,
            Some(export_challenge(
                EXPORT_REPORT_OPERATION,
                "report-challenge-0000000003",
            )),
        ),
        (200, Some(json!({"cancel": true}))),
    ]);
    let (node, dir) = linked_export_node(&endpoint, "export-report");
    let id = "0123456789abcdef0123456789abcdef";
    let running = ExportProgress {
        state: "running",
        progress: 0.5,
        ..ExportProgress::default()
    };
    assert_eq!(
        node.report_export(id, &running).await.unwrap(),
        ExportReply::default()
    );
    let ready = ExportProgress {
        state: "ready",
        progress: 1.0,
        size_bytes: Some(4_321),
        duration_ms: Some(60_000),
        first_ms: Some(1_000),
        audio: Some(false),
        error: None,
    };
    let reply = node.report_export(id, &ready).await.unwrap();
    assert!(!reply.cancel);
    assert!(reply
        .upload_url
        .is_some_and(|url| url.starts_with("https://objects.example.com/")));
    let failed = ExportProgress {
        state: "failed",
        error: Some("no recordings".into()),
        ..ExportProgress::default()
    };
    assert!(node.report_export(id, &failed).await.unwrap().cancel);
    server.join().unwrap();
    let requests = captured.lock().unwrap();
    assert_eq!(requests[1]["export_id"], id);
    assert_eq!(requests[1]["state"], "running");
    assert_eq!(requests[3]["size_bytes"], 4_321);
    assert_eq!(requests[5]["error"], "no recordings");
    drop(requests);
    fs::remove_dir_all(dir).unwrap();
}

type SeenRequests = StdArc<StdMutex<Vec<(String, Value)>>>;

/// A path-aware cloud that answers every request concurrently: challenges
/// are issued for whatever operation the request names, anything else goes to
/// `route(path, body)`. Status 204 sends no body.
fn serve_routes(
    route: impl Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
) -> (String, SeenRequests) {
    serve_routes_with(|_| None, route)
}

/// [`serve_routes`], with `challenge` answering the challenge requests for
/// the operations it chooses (`None`: the usual challenge).
fn serve_routes_with(
    challenge: impl Fn(&str) -> Option<(u16, Value)> + Send + Sync + 'static,
    route: impl Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
) -> (String, SeenRequests) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let seen = StdArc::new(StdMutex::new(Vec::new()));
    let log = StdArc::clone(&seen);
    let route = StdArc::new(route);
    let challenge = StdArc::new(challenge);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (route, log) = (StdArc::clone(&route), StdArc::clone(&log));
            let challenge = StdArc::clone(&challenge);
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 8192];
                let end = loop {
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                    if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let head = String::from_utf8_lossy(&bytes[..end]).to_string();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let length: usize = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|v| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while bytes.len() < end + length {
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let body: Value =
                    serde_json::from_slice(&bytes[end..end + length]).unwrap_or(Value::Null);
                let (status, reply) = if path.ends_with("/node-auth/challenges") {
                    let operation = body["operation"].as_str().unwrap_or_default();
                    challenge(operation).unwrap_or_else(|| {
                        (
                            201,
                            export_challenge(operation, "routes-challenge-00000001"),
                        )
                    })
                } else {
                    log.lock().unwrap().push((path.clone(), body.clone()));
                    route(&path, &body)
                };
                let payload = if status == 204 {
                    Vec::new()
                } else {
                    serde_json::to_vec(&reply).unwrap()
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
            });
        }
    });
    (format!("http://{address}/"), seen)
}

async fn until_seen(seen: &SeenRequests, mut done: impl FnMut(&[(String, Value)]) -> bool) {
    for _ in 0..2000 {
        if done(&seen.lock().unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the cloud never saw the expected requests");
}

fn seen_count(seen: &[(String, Value)], part: &str) -> usize {
    seen.iter().filter(|(path, _)| path.contains(part)).count()
}

#[tokio::test]
async fn thumbnail_demand_is_read_and_batches_are_counted() {
    let (endpoint, seen) = serve_routes(|path, body| {
        if path.contains("thumbnail-demands") {
            return (200, json!({"camera_ids": ["cam-a", "cam-a", "cam-b_1"]}));
        }
        if path.contains("thumbnail-batches") {
            let sent = body["images"].as_array().map_or(0, Vec::len);
            return (200, json!({ "accepted": sent }));
        }
        (404, json!({}))
    });
    let (node, dir) = linked_export_node(&endpoint, "thumbnail-demand");
    let demand = node
        .pull_thumbnail_demands(Duration::from_secs(0), &["cam-a".to_owned()])
        .await
        .unwrap();
    assert_eq!(demand, ["cam-a", "cam-b_1"], "duplicates dropped");
    let images = vec![
        ThumbnailImage {
            camera_id: "cam-a".into(),
            jpeg_b64: "/9g=".into(),
        },
        ThumbnailImage {
            camera_id: "cam-b_1".into(),
            jpeg_b64: "/9g=".into(),
        },
    ];
    assert_eq!(node.push_thumbnail_batch(images).await.unwrap(), 2);
    // Nothing to send, or too much at once, never reaches the cloud.
    assert!(node.push_thumbnail_batch(vec![]).await.is_err());
    let many = (0..17)
        .map(|n| ThumbnailImage {
            camera_id: format!("c{n}"),
            jpeg_b64: "/9g=".into(),
        })
        .collect();
    assert!(node.push_thumbnail_batch(many).await.is_err());
    assert_eq!(seen_count(&seen.lock().unwrap(), "thumbnail-demands"), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn bad_thumbnail_replies_are_refused() {
    let replies = StdArc::new(StdMutex::new(vec![
        json!({"camera_ids": ["../etc"]}),
        json!({"camera_ids": [7]}),
        json!({"nothing": true}),
        json!({"camera_ids": (0..257).map(|n| format!("c{n}")).collect::<Vec<_>>()}),
        json!({"accepted": 9}),
        json!({"accepted": "many"}),
    ]));
    let queue = StdArc::clone(&replies);
    let (endpoint, _) = serve_routes(move |_, _| {
        let mut queue = queue.lock().unwrap();
        (200, queue.remove(0))
    });
    let (node, dir) = linked_export_node(&endpoint, "thumbnail-bad");
    for _ in 0..4 {
        assert!(node
            .pull_thumbnail_demands(Duration::from_secs(0), &[])
            .await
            .is_err());
    }
    let one = || {
        vec![ThumbnailImage {
            camera_id: "cam-a".into(),
            jpeg_b64: "/9g=".into(),
        }]
    };
    assert!(node.push_thumbnail_batch(one()).await.is_err());
    assert!(node.push_thumbnail_batch(one()).await.is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scheduler_runs_the_portals_thumbnail_settings_diagnostics_and_directive_loops() {
    let diagnostics_asked = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
    let config_asked = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
    let (asked, pulled) = (
        StdArc::clone(&diagnostics_asked),
        StdArc::clone(&config_asked),
    );
    let node_id = "6ba7b812-9dad-11d1-80b4-00c04fd430c8";
    let (endpoint, seen) = serve_routes(move |path, _| {
        use std::sync::atomic::Ordering::SeqCst;
        if path.contains("metadata-check-ins") {
            return (
                200,
                json!({"node_id": node_id, "auth_epoch": 7, "checked_in_at": "2099-01-01T00:00:01Z"}),
            );
        }
        if path.contains("thumbnail-demands") {
            return (200, json!({"camera_ids": ["cam-a"]}));
        }
        if path.contains("thumbnail-batches") {
            return (200, json!({"accepted": 1}));
        }
        if path.contains("config-requests/pull") {
            let requests = if pulled.fetch_add(1, SeqCst) == 0 {
                json!([{"request_id": "0123456789abcdef0123456789abcdef",
                    "method": "settings.get", "params": {}}])
            } else {
                json!([])
            };
            return (200, json!({ "requests": requests }));
        }
        if path.contains("config-results") {
            return (204, Value::Null);
        }
        if path.contains("diagnostics-reports") {
            // A page opens on the first report, and closes after the second.
            return (200, json!({"wanted": asked.fetch_add(1, SeqCst) == 0}));
        }
        if path.contains("publish-directives") {
            return (
                200,
                serde_json::to_value(empty_publish_directive_batch()).unwrap(),
            );
        }
        (404, json!({}))
    });
    let (node, dir) = linked_export_node(&endpoint, "scheduler-loops");

    let photographed = StdArc::new(StdMutex::new(Vec::<Vec<String>>::new()));
    let log = StdArc::clone(&photographed);
    let preview: PreviewSource = Arc::new(move |cameras| {
        log.lock().unwrap().push(cameras.clone());
        Box::pin(async move {
            cameras
                .into_iter()
                .map(|camera_id| ThumbnailImage {
                    camera_id,
                    jpeg_b64: "/9g=".into(),
                })
                .collect()
        })
    });
    let methods = StdArc::new(StdMutex::new(Vec::<String>::new()));
    let handled = StdArc::clone(&methods);
    let remote: RemoteConfigHandler = Arc::new(move |method, _params, _actor| {
        handled.lock().unwrap().push(method);
        Box::pin(async { Ok(json!({"applied": true})) })
    });
    let diagnostics: DiagnosticsSource = Arc::new(|| Box::pin(async { json!({"cpu": 1}) }));
    let batches = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = StdArc::clone(&batches);
    let sink: DirectiveSink = Arc::new(move |_batch| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {})
    });

    let handle = CloudScheduler::new(
        node.shared(),
        Duration::from_secs(3600),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    )
    .with_preview(preview)
    .with_remote_config(remote)
    .with_diagnostics(diagnostics)
    .with_directives(sink)
    .spawn();
    until_seen(&seen, |seen| {
        seen_count(seen, "thumbnail-batches") >= 1
            && seen_count(seen, "config-results") >= 1
            && seen_count(seen, "diagnostics-reports") >= 2
            && seen_count(seen, "publish-directives") >= 1
    })
    .await;
    handle.shutdown().await;

    assert_eq!(photographed.lock().unwrap()[0], ["cam-a"]);
    // An unsealed request never reaches the handler; it is answered refused.
    assert!(methods.lock().unwrap().is_empty());
    assert!(batches.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    let seen = seen.lock().unwrap();
    let result = seen
        .iter()
        .find(|(path, _)| path.contains("config-results"))
        .unwrap();
    assert_eq!(result.1["request_id"], "0123456789abcdef0123456789abcdef");
    assert_eq!(result.1["ok"], false);
    assert_eq!(result.1["error"], "sealed_required");
    // The second diagnostics report carried a snapshot; the first did not.
    let reports: Vec<_> = seen
        .iter()
        .filter(|(path, _)| path.contains("diagnostics-reports"))
        .collect();
    assert!(reports[0].1["snapshot_json"].is_null());
    assert!(!reports[1].1["snapshot_json"].is_null(), "{}", reports[1].1);
    drop(seen);
    fs::remove_dir_all(dir).unwrap();
}

/// The browser's signed request to watch arrives in the answer that carries
/// its session, and runs like every other request: as the device that signed
/// it, answered sealed. The portal names the session it opened for the
/// request, and never replaces one the browser named itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_request_to_watch_comes_with_the_directives_and_is_answered() {
    let waiting = StdArc::new(StdMutex::new(Vec::<Value>::new()));
    let queued = StdArc::clone(&waiting);
    let (endpoint, seen) = serve_routes(move |path, _| {
        if path.contains("metadata-check-ins") {
            return (
                200,
                json!({"node_id": NODE, "auth_epoch": 3, "checked_in_at": "2099-01-01T00:00:01Z"}),
            );
        }
        if path.contains("config-results") {
            return (204, Value::Null);
        }
        if path.contains("publish-directives") {
            return (
                200,
                json!({
                    "protocol_version":
                        nw_cloud_protocol::media_session::PUBLISH_DIRECTIVE_PROTOCOL_VERSION,
                    "directives": [], "active_session_ids": [],
                    "requests": std::mem::take(&mut *queued.lock().unwrap()),
                }),
            );
        }
        // No request comes by the configuration pull.
        (404, json!({}))
    });
    let dir = temp_dir("directive-requests");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    let db = StdArc::new(StdMutex::new(
        crate::db::connection::open_in_memory().unwrap(),
    ));
    node.attach_devices(db, None).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, NODE, 3)
        .unwrap();
    let viewer = browser_key(61);
    pair_browser(
        &node,
        &viewer,
        BROWSER_USER,
        device_trust::DeviceRole::Viewer,
    );
    let asked = json!({"action": "live", "camera_id": "cam-1"});
    let again = json!({"action": "live", "camera_id": "cam-1", "session_id": "session-1"});
    for (id, params) in [(70, &asked), (71, &again)] {
        let request = browser_request(&node, &viewer, "media.watch", &request_id(id), params);
        waiting
            .lock()
            .unwrap()
            .push(json!({"request_id": request.request_id,
            "method": request.method, "params": request.params, "session_id": "session-2"}));
    }

    let handled = StdArc::new(StdMutex::new(Vec::<(String, Value)>::new()));
    let log = StdArc::clone(&handled);
    let remote: RemoteConfigHandler = Arc::new(move |method, params, _actor| {
        log.lock().unwrap().push((method, params));
        Box::pin(async { Ok(json!({"allowed": true})) })
    });
    let handle = CloudScheduler::new(
        node.shared(),
        Duration::from_secs(3600),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    )
    .with_remote_config(remote)
    .with_directives(Arc::new(|_| Box::pin(async {})))
    .spawn();
    until_seen(&seen, |seen| seen_count(seen, "config-results") >= 2).await;
    handle.shutdown().await;

    let mut handled = std::mem::take(&mut *handled.lock().unwrap());
    handled.sort_by_key(|(_, params)| params["session_id"].to_string());
    let named = json!({"action": "live", "camera_id": "cam-1", "session_id": "session-2"});
    assert_eq!(
        handled,
        [again, named].map(|params| ("media.watch".to_owned(), params))
    );
    let seen = seen.lock().unwrap();
    for (_, result) in seen
        .iter()
        .filter(|(path, _)| path.contains("config-results"))
    {
        assert_eq!(result["ok"], true, "{result}");
    }
    drop(seen);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_without_these_services_is_not_pestered_and_a_failed_batch_is_retried_later() {
    let (endpoint, seen) = serve_routes(move |path, _| {
        if path.contains("metadata-check-ins") {
            return (
                200,
                json!({"node_id": "6ba7b812-9dad-11d1-80b4-00c04fd430c8", "auth_epoch": 7,
                    "checked_in_at": "2099-01-01T00:00:01Z"}),
            );
        }
        if path.contains("thumbnail-demands") {
            return (200, json!({"camera_ids": ["cam-a"]}));
        }
        // Batches are refused; config and diagnostics do not exist here.
        (404, json!({}))
    });
    let (node, dir) = linked_export_node(&endpoint, "scheduler-404");
    let preview: PreviewSource = Arc::new(|cameras| {
        Box::pin(async move {
            cameras
                .into_iter()
                .map(|camera_id| ThumbnailImage {
                    camera_id,
                    jpeg_b64: "/9g=".into(),
                })
                .collect()
        })
    });
    let remote: RemoteConfigHandler = Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) }));
    let diagnostics: DiagnosticsSource = Arc::new(|| Box::pin(async { json!({}) }));
    let handle = CloudScheduler::new(
        node.shared(),
        Duration::from_secs(3600),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    )
    .with_preview(preview)
    .with_remote_config(remote)
    .with_diagnostics(diagnostics)
    .spawn();
    until_seen(&seen, |seen| {
        seen_count(seen, "thumbnail-batches") >= 1
            && seen_count(seen, "config-requests/pull") >= 1
            && seen_count(seen, "diagnostics-reports") >= 1
    })
    .await;
    handle.shutdown().await;
    let seen = seen.lock().unwrap();
    assert_eq!(seen_count(&seen, "config-requests/pull"), 1, "backs off");
    assert_eq!(seen_count(&seen, "diagnostics-reports"), 1, "backs off");
    drop(seen);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_config_result_is_sent_as_text_unless_it_is_too_large_or_failed() {
    let key = SigningKey::from_bytes(&[9u8; 32]);
    let status = CloudStatus {
        phase: LinkPhase::Linked,
        endpoint: None,
        tenant_id: Some("t".into()),
        node_id: Some("n".into()),
        auth_epoch: Some(1),
        last_check_in: None,
    };
    let issued = OffsetDateTime::from_unix_timestamp(1_790_000_000).unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let body = |outcome: std::result::Result<Value, String>| {
        config_result_body(&key, &status, "c", id, &outcome, issued).unwrap()
    };
    let ok = body(Ok(json!({"a": 1})));
    assert_eq!(
        (ok["ok"].clone(), ok["result_json"].clone()),
        (json!(true), json!(r#"{"a":1}"#))
    );
    let large = body(Ok(json!("x".repeat(MAX_CONFIG_RESULT_BYTES + 1))));
    assert_eq!(large["ok"], json!(false));
    assert_eq!(large["error"], "the answer is too large to send");
    assert!(large["result_json"].is_null());
    let refused = body(Err("é".repeat(MAX_CONFIG_ERROR_CHARS + 50)));
    assert_eq!(
        refused["error"].as_str().unwrap().chars().count(),
        MAX_CONFIG_ERROR_CHARS
    );
    assert!(!refused["signature"].as_str().unwrap().is_empty());
}

// ---- Email alerts: event notice demand and notices, the cursor, the timezone ----

fn notice_out(
    id: i64,
    kind: &'static str,
    camera: Option<&str>,
    live: bool,
) -> event_notices::EventNoticeOut {
    event_notices::EventNoticeOut {
        id,
        kind,
        source: "camera",
        plugin: None,
        label: None,
        camera_id: camera.map(str::to_owned),
        started_at_ms: 1_764_300_000_000 + id,
        live,
    }
}

#[tokio::test]
async fn the_event_notice_demand_is_signed_read_and_bounded() {
    let (endpoint, seen) = serve_routes(|path, _| {
        if path.contains("event-notice-demands") {
            return (
                200,
                json!({"generation": "a1b2c3", "cameras": {"cam-1": ["intrusion", "person", "motion", "nonsense"]},
                       "camera_plugins": {"cam-1": ["nw.detect"]}, "all_camera_plugins": ["nw.motion"],
                       "all_cameras": ["camera_offline", "bookmark", "backend_started"],
                       "recorder_kinds": ["disk_low"], "min_gap_sec": 60}),
            );
        }
        (404, json!({}))
    });
    let (node, dir) = linked_export_node(&endpoint, "event-demand");
    let public = URL_SAFE_NO_PAD.encode(node.lock().unwrap().key.verifying_key().to_bytes());
    let demand = node
        .pull_event_notice_demand(Duration::from_secs(7), "old-generation")
        .await
        .unwrap();
    assert_eq!(demand.generation, "a1b2c3");
    use nw_core::event::EventKind;
    assert!(demand.wants(Some("cam-1"), EventKind::Intrusion, None));
    assert!(demand.wants(Some("cam-1"), EventKind::Motion, None));
    assert!(!demand.wants(Some("cam-2"), EventKind::Intrusion, None));
    assert!(demand.wants(Some("cam-2"), EventKind::CameraOffline, None));
    assert!(demand.wants(None, EventKind::DiskLow, None));
    assert!(!demand.wants(Some("cam-1"), EventKind::Bookmark, None));
    assert!(!demand.wants(None, EventKind::BackendStarted, None));
    // Plugins are asked for by id: per camera, or on any camera.
    assert!(demand.wants(Some("cam-1"), EventKind::Object, Some("nw.detect")));
    assert!(!demand.wants(Some("cam-2"), EventKind::Object, Some("nw.detect")));
    assert!(demand.wants(Some("cam-2"), EventKind::Motion, Some("nw.motion")));
    assert!(!demand.wants(Some("cam-1"), EventKind::Object, Some("nw.other")));
    assert_eq!(
        demand.min_gap,
        Duration::from_secs(900),
        "the gap is never under 15 minutes"
    );
    let (path, body) = seen
        .lock()
        .unwrap()
        .iter()
        .find(|(path, _)| path.contains("event-notice-demands"))
        .cloned()
        .unwrap();
    assert_eq!(
        path,
        "/v1/nodes/6ba7b812-9dad-11d1-80b4-00c04fd430c8/event-notice-demands?wait=7&known=old-generation"
    );
    assert_eq!(body["audience"], NODE_AUDIENCE);
    assert_eq!(body["challenge"], "routes-challenge-00000001");
    assert!(verify_signed(
        &public,
        body["signature"].as_str().unwrap(),
        &without_signature(&body)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_malformed_event_notice_demand_is_refused() {
    let replies = StdArc::new(StdMutex::new(vec![
        json!([]),
        json!({"cameras": {"../etc": ["motion"]}}),
        json!({"cameras": {"cam-1": "motion"}}),
        json!({"all_cameras": [7]}),
        json!({"generation": "x".repeat(65)}),
        json!({"min_gap_sec": -1}),
        json!({}),
    ]));
    let queue = StdArc::clone(&replies);
    let (endpoint, _) = serve_routes(move |_, _| (200, queue.lock().unwrap().remove(0)));
    let (node, dir) = linked_export_node(&endpoint, "event-demand-bad");
    for _ in 0..6 {
        assert!(node
            .pull_event_notice_demand(Duration::ZERO, "")
            .await
            .is_err());
    }
    let empty = node
        .pull_event_notice_demand(Duration::ZERO, "")
        .await
        .unwrap();
    assert!(empty.is_empty(), "an empty demand reports nothing");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn event_notices_are_signed_carry_only_five_fields_and_say_how_far_the_cloud_got() {
    let (endpoint, seen) = serve_routes(|path, body| {
        if path.ends_with("/event-notices") {
            let count = body["notices"].as_array().map_or(0, Vec::len);
            let last = body["notices"][count - 1]["id"].as_i64().unwrap_or(0);
            return (200, json!({"accepted": count, "through_id": last}));
        }
        (404, json!({}))
    });
    let (node, dir) = linked_export_node(&endpoint, "event-notices");
    let public = URL_SAFE_NO_PAD.encode(node.lock().unwrap().key.verifying_key().to_bytes());
    let batch = vec![
        {
            let mut plugin = notice_out(1234, "object", Some("cam-1"), true);
            plugin.source = "plugin";
            plugin.plugin = Some("nw.detect".into());
            plugin.label = Some("Person".into());
            plugin
        },
        {
            let mut problem = notice_out(1235, "disk_low", None, false);
            problem.source = "recorder";
            problem
        },
    ];
    let receipt = node.push_event_notices(&batch).await.unwrap();
    assert_eq!((receipt.accepted, receipt.through_id), (2, 1235));
    let (path, body) = seen
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _)| p.ends_with("/event-notices"))
        .cloned()
        .unwrap();
    assert_eq!(
        path,
        "/v1/nodes/6ba7b812-9dad-11d1-80b4-00c04fd430c8/event-notices"
    );
    assert_eq!(
        body["notices"],
        json!([
            {"id": 1234, "kind": "object", "source": "plugin", "plugin": "nw.detect", "label": "Person",
             "camera_id": "cam-1", "started_at_ms": 1_764_300_001_234_i64, "live": true},
            {"id": 1235, "kind": "disk_low", "source": "recorder", "plugin": null, "label": null,
             "camera_id": null, "started_at_ms": 1_764_300_001_235_i64, "live": false},
        ])
    );
    assert!(verify_signed(
        &public,
        body["signature"].as_str().unwrap(),
        &without_signature(&body)
    ));
    // Nothing, or more than 50, never reaches the cloud.
    assert!(node.push_event_notices(&[]).await.is_err());
    let many: Vec<_> = (1..=51)
        .map(|n| notice_out(n, "motion", Some("c"), true))
        .collect();
    assert!(node.push_event_notices(&many).await.is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_bad_event_notice_reply_is_refused() {
    let replies = StdArc::new(StdMutex::new(vec![
        json!({"accepted": 9, "through_id": 5}),
        json!({"accepted": 1}),
        json!({"accepted": 1, "through_id": -4}),
        json!({"accepted": "one", "through_id": 5}),
    ]));
    let queue = StdArc::clone(&replies);
    let (endpoint, _) = serve_routes(move |_, _| (200, queue.lock().unwrap().remove(0)));
    let (node, dir) = linked_export_node(&endpoint, "event-notices-bad");
    for _ in 0..4 {
        assert!(node
            .push_event_notices(&[notice_out(5, "motion", Some("c"), true)])
            .await
            .is_err());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_event_notice_cursor_is_durable_and_cleared_by_an_unlink() {
    let dir = temp_dir("event-cursor");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    // Not linked: nothing to remember.
    node.set_event_notice_cursor(40).unwrap();
    assert_eq!(node.event_notice_cursor(), None);
    node.install_linked_for_test(
        "http://127.0.0.1:9/",
        "6ba7b811-9dad-11d1-80b4-00c04fd430c8",
        "6ba7b812-9dad-11d1-80b4-00c04fd430c8",
        7,
    )
    .unwrap();
    assert_eq!(node.event_notice_cursor(), None);
    node.set_event_notice_cursor(1236).unwrap();
    assert_eq!(node.event_notice_cursor(), Some(1236));
    drop(node);
    let mut node = CloudNode::open(dir.clone()).unwrap();
    assert_eq!(
        node.event_notice_cursor(),
        Some(1236),
        "kept across a restart"
    );
    node.unlink_local().unwrap();
    assert_eq!(node.event_notice_cursor(), None);
    drop(node);
    let node = CloudNode::open(dir.clone()).unwrap();
    assert_eq!(node.event_notice_cursor(), None, "cleared for good");
    fs::remove_dir_all(dir).unwrap();
}

fn inventory_routes(
    refuse: impl Fn(&Value) -> bool + Send + Sync + 'static,
) -> (String, SeenRequests) {
    serve_routes(move |path, body| {
        if path.ends_with("/inventory-snapshots") {
            if refuse(body) {
                return (422, json!({"code": "validation"}));
            }
            return (
                200,
                json!({"node_id": "6ba7b812-9dad-11d1-80b4-00c04fd430c8", "accepted": true}),
            );
        }
        (404, json!({}))
    })
}

fn inventory_bodies(seen: &SeenRequests) -> Vec<Value> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.ends_with("/inventory-snapshots"))
        .map(|(_, body)| body.clone())
        .collect()
}

fn snapshot_of(id: &str, held: bool) -> inventory::CameraSnapshot {
    inventory::CameraSnapshot {
        camera_id: id.into(),
        name: id.into(),
        status: "streaming",
        recording: true,
        live: None,
        transcode: None,
        formats: None,
        hardware: None,
        held,
        event_sources: None,
    }
}

#[tokio::test]
async fn the_inventory_carries_the_recorders_timezone_only_when_known() {
    let (endpoint, seen) = inventory_routes(|_| false);
    let (node, dir) = linked_export_node(&endpoint, "inventory-timezone");
    assert!(node
        .push_inventory_in(vec![], Some("Asia/Colombo".into()))
        .await
        .unwrap());
    assert!(node.push_inventory_in(vec![], None).await.unwrap());
    let bodies = inventory_bodies(&seen);
    assert_eq!(bodies[0]["timezone"], "Asia/Colombo");
    assert!(bodies[1].get("timezone").is_none(), "{}", bodies[1]);
    fs::remove_dir_all(dir).unwrap();
}

/// Each report reads the recorder's time zone again: a time zone chosen,
/// changed or cleared in the app is what the next report carries.
#[tokio::test]
async fn the_inventory_reports_the_recorders_time_zone_setting_live() {
    let _zone = crate::local_time::testing::change().await;
    let (endpoint, seen) = inventory_routes(|_| false);
    let (node, dir) = linked_export_node(&endpoint, "inventory-timezone-setting");
    let system = inventory::recorder_timezone();
    for setting in [Some("Asia/Tokyo"), Some("America/New_York"), None] {
        crate::local_time::set_zone(setting).expect("valid");
        assert!(node.push_inventory(vec![]).await.unwrap());
    }
    let bodies = inventory_bodies(&seen);
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0]["timezone"], "Asia/Tokyo");
    assert_eq!(bodies[1]["timezone"], "America/New_York");
    // Cleared: the system zone, or nothing when the recorder has no name for it.
    assert_eq!(
        bodies[2].get("timezone").and_then(Value::as_str),
        system.as_deref(),
        "{}",
        bodies[2]
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_plain_iana_names_are_reported_as_the_timezone() {
    for good in [
        "Asia/Colombo",
        "UTC",
        "America/Argentina/Buenos_Aires",
        "Etc/GMT+5",
    ] {
        assert!(inventory::is_timezone_name(good), "{good}");
    }
    for bad in ["", "Not A Zone", "Europe/Zürich", &"x".repeat(65), "a\nb"] {
        assert!(!inventory::is_timezone_name(bad), "{bad:?}");
    }
}

#[tokio::test]
async fn a_portal_that_refuses_the_timezone_gets_none_for_six_hours() {
    let (endpoint, seen) = inventory_routes(|body| body.get("timezone").is_some());
    let (node, dir) = linked_export_node(&endpoint, "inventory-timezone-422");
    // The first report is retried without the timezone and accepted.
    assert!(node
        .push_inventory_in(vec![], Some("Asia/Colombo".into()))
        .await
        .unwrap());
    let bodies = inventory_bodies(&seen);
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].get("timezone").is_some());
    assert!(bodies[1].get("timezone").is_none());
    // Then it is not offered again: one request, without it.
    assert!(node
        .push_inventory_in(vec![], Some("Asia/Colombo".into()))
        .await
        .unwrap());
    let bodies = inventory_bodies(&seen);
    assert_eq!(bodies.len(), 3);
    assert!(bodies[2].get("timezone").is_none());
    // After the pause the portal is asked again.
    *node.timezone_refused_until.lock().unwrap() =
        Some(std::time::Instant::now() - Duration::from_secs(1));
    assert!(node
        .push_inventory_in(vec![], Some("Asia/Colombo".into()))
        .await
        .unwrap());
    assert!(inventory_bodies(&seen)[3].get("timezone").is_some());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_inventory_fallbacks_drop_the_newest_field_first_and_combine() {
    // A portal from before the timezone and before held cameras.
    let (endpoint, seen) = inventory_routes(|body| {
        body.get("timezone").is_some()
            || body["cameras"]
                .as_array()
                .is_some_and(|c| c.iter().any(|camera| camera.get("held").is_some()))
    });
    let (node, dir) = linked_export_node(&endpoint, "inventory-fallbacks");
    let cameras = vec![snapshot_of("cam-1", false), snapshot_of("cam-2", true)];
    assert!(node
        .push_inventory_in(cameras, Some("Asia/Colombo".into()))
        .await
        .unwrap());
    let bodies = inventory_bodies(&seen);
    assert_eq!(bodies.len(), 3, "full, without the timezone, without held");
    assert!(bodies[0].get("timezone").is_some());
    assert_eq!(bodies[0]["cameras"].as_array().unwrap().len(), 2);
    assert!(bodies[1].get("timezone").is_none());
    assert_eq!(bodies[1]["cameras"].as_array().unwrap().len(), 2);
    assert!(bodies[2].get("timezone").is_none());
    assert_eq!(bodies[2]["cameras"].as_array().unwrap().len(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_refusal_nothing_can_explain_is_returned_not_retried_forever() {
    let (endpoint, seen) = inventory_routes(|_| true);
    let (node, dir) = linked_export_node(&endpoint, "inventory-always-422");
    assert!(node
        .push_inventory_in(vec![snapshot_of("cam-1", false)], Some("UTC".into()))
        .await
        .is_err());
    assert_eq!(
        inventory_bodies(&seen).len(),
        2,
        "with, then without the timezone"
    );
    fs::remove_dir_all(dir).unwrap();
}

fn with_event_sources(mut camera: inventory::CameraSnapshot) -> inventory::CameraSnapshot {
    camera.event_sources = Some(crate::event_sources::CameraSources {
        onvif: vec!["motion", "tamper"],
        onvif_assumed: false,
        plugins: vec![crate::event_sources::EventPlugin {
            id: "nw.detect".into(),
            name: "NeuroWatch Detect".into(),
        }],
    });
    camera
}

#[tokio::test]
async fn the_inventory_carries_each_cameras_event_sources_exactly_as_the_contract_names_them() {
    let (endpoint, seen) = inventory_routes(|_| false);
    let (node, dir) = linked_export_node(&endpoint, "inventory-event-sources");
    let cameras = vec![
        with_event_sources(snapshot_of("cam-1", false)),
        snapshot_of("cam-2", false),
    ];
    assert!(node.push_inventory_in(cameras, None).await.unwrap());
    let bodies = inventory_bodies(&seen);
    assert_eq!(
        bodies[0]["cameras"][0]["event_sources"],
        json!({"onvif": ["motion", "tamper"], "onvif_assumed": false,
               "plugins": [{"id": "nw.detect", "name": "NeuroWatch Detect"}]})
    );
    assert!(
        bodies[0]["cameras"][1].get("event_sources").is_none(),
        "unknown is left out"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn event_sources_are_set_by_the_reported_camera_id() {
    let mut cameras = vec![snapshot_of("cam-1", false), snapshot_of("camera-2", false)];
    let sources = |plugin: &str| crate::event_sources::CameraSources {
        onvif: vec![],
        onvif_assumed: false,
        plugins: vec![crate::event_sources::EventPlugin {
            id: plugin.into(),
            name: plugin.into(),
        }],
    };
    inventory::report_event_sources(
        &mut cameras,
        std::collections::HashMap::from([
            ("camera-2".to_owned(), sources("nw.b")),
            ("elsewhere".to_owned(), sources("nw.c")),
        ]),
    );
    assert!(cameras[0].event_sources.is_none());
    assert_eq!(
        cameras[1].event_sources.as_ref().unwrap().plugins[0].id,
        "nw.b"
    );
}

#[tokio::test]
async fn a_portal_that_refuses_event_sources_gets_the_inventory_without_them_for_six_hours() {
    let (endpoint, seen) = inventory_routes(|body| {
        body["cameras"]
            .as_array()
            .is_some_and(|c| c.iter().any(|camera| camera.get("event_sources").is_some()))
    });
    let (node, dir) = linked_export_node(&endpoint, "inventory-event-sources-422");
    let cameras = vec![with_event_sources(snapshot_of("cam-1", false))];
    assert!(node
        .push_inventory_in(cameras.clone(), Some("Asia/Colombo".into()))
        .await
        .unwrap());
    let bodies = inventory_bodies(&seen);
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1]["cameras"][0].get("event_sources").is_none());
    assert_eq!(
        bodies[1]["timezone"], "Asia/Colombo",
        "the timezone was not what it refused"
    );
    // Within the pause it is not even tried.
    assert!(node.push_inventory_in(cameras.clone(), None).await.unwrap());
    assert_eq!(inventory_bodies(&seen).len(), 3);
    assert!(inventory_bodies(&seen)[2]["cameras"][0]
        .get("event_sources")
        .is_none());
    // After the pause the portal is asked again.
    *node.event_sources_refused_until.lock().unwrap() =
        Some(std::time::Instant::now() - Duration::from_secs(1));
    assert!(node.push_inventory_in(cameras, None).await.unwrap());
    let bodies = inventory_bodies(&seen);
    assert!(bodies[3]["cameras"][0].get("event_sources").is_some());
    assert_eq!(bodies.len(), 5, "refused again, then without");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_422_drops_event_sources_first_then_the_timezone_then_held_then_hardware() {
    // A portal from before all four: it refuses whichever of them it sees.
    let (endpoint, seen) = inventory_routes(|body| {
        body.get("timezone").is_some()
            || body["cameras"].as_array().is_some_and(|cameras| {
                cameras.iter().any(|camera| {
                    camera.get("event_sources").is_some()
                        || camera.get("held").is_some()
                        || camera.get("hardware").is_some()
                })
            })
    });
    let (node, dir) = linked_export_node(&endpoint, "inventory-drop-order");
    let mut running = with_event_sources(snapshot_of("cam-1", false));
    running.hardware = Some(crate::camera_identity::CameraHardware {
        mac: Some("aa:bb:cc:dd:ee:ff".into()),
        ..Default::default()
    });
    let held = with_event_sources(snapshot_of("cam-2", true));
    assert!(node
        .push_inventory_in(vec![running, held], Some("Asia/Colombo".into()))
        .await
        .unwrap());
    let bodies = inventory_bodies(&seen);
    assert_eq!(bodies.len(), 5, "full, then each field dropped in turn");
    let state = |body: &Value| {
        let cameras = body["cameras"].as_array().unwrap();
        (
            cameras.iter().any(|c| c.get("event_sources").is_some()),
            body.get("timezone").is_some(),
            cameras.iter().any(|c| c.get("held").is_some()),
            cameras.iter().any(|c| c.get("hardware").is_some()),
            cameras.len(),
        )
    };
    assert_eq!(state(&bodies[0]), (true, true, true, true, 2));
    assert_eq!(
        state(&bodies[1]),
        (false, true, true, true, 2),
        "event_sources first"
    );
    assert_eq!(
        state(&bodies[2]),
        (false, false, true, true, 2),
        "then the timezone"
    );
    assert_eq!(
        state(&bodies[3]),
        (false, false, false, true, 1),
        "then held"
    );
    assert_eq!(
        state(&bodies[4]),
        (false, false, false, false, 1),
        "then hardware"
    );
    fs::remove_dir_all(dir).unwrap();
}

/// `p` with what only the recorder sets added by the browser, each naming
/// someone else or a weaker rule: who asks as an owner (as the relay used to
/// vouch), a plugin page's viewer, the watermark user and the discovery flag.
fn with_forged_context(p: Value) -> Value {
    let mut p = p;
    for (name, value) in [
        (
            "_portal_viewer",
            json!({"id": "someone-else", "tenant_id": TENANT, "role": "owner"}),
        ),
        (
            "_nw_web_viewer",
            json!({"user": format!("portal:{TENANT}:someone-else"), "role": "admin"}),
        ),
        ("_nw_watermark_user", json!("someone-else")),
        ("_portal", json!(false)),
    ] {
        p[name] = value;
    }
    p
}

/// `request` as the relay hands it on in a configuration pull: with the
/// relay's own `requester` word, or none.
fn as_relayed(request: &RemoteConfigRequest, requester: Option<&Value>) -> RemoteConfigRequest {
    let mut relayed = json!({
        "request_id": request.request_id,
        "method": request.method,
        "params": request.params,
    });
    if let Some(requester) = requester {
        relayed["requester"] = requester.clone();
    }
    serde_json::from_value(relayed).unwrap()
}

/// The plugin methods that change the recorder's plugin set-up, each with
/// fields that would change something.
fn plugin_changes() -> [(&'static str, Value); 4] {
    [
        (
            "plugins.approve",
            json!({"server": "motion", "public_key": "ab".repeat(32)}),
        ),
        ("plugins.set", json!({"servers": [], "bindings": []})),
        (
            "plugins.add",
            json!({"address": "unix:/run/user/1000/neurowatch/plugins/m.sock", "id": "motion"}),
        ),
        (
            "plugins.credentials",
            json!({"server": "motion", "credential": "vendor-token"}),
        ),
    ]
}

/// What the relay may say about who asks: nothing, an owner, a viewer, or a
/// role the recorder does not know. None of it is ever taken.
fn relay_requesters() -> [Option<Value>; 4] {
    [
        None,
        Some(json!({"id": BROWSER_USER, "tenant_id": TENANT, "role": "owner"})),
        Some(json!({"id": BROWSER_USER, "tenant_id": TENANT, "role": "viewer"})),
        Some(json!({"id": BROWSER_USER, "tenant_id": TENANT, "role": "operator"})),
    ]
}

/// A viewer's browser that seals itself an owner (`_portal_viewer`) is still
/// a viewer: its plugin changes are refused here, sealed, and never reach the
/// handler, whatever the relay's `requester` says and when it says nothing.
#[test]
fn a_viewer_claiming_to_be_an_owner_cannot_change_plugins() {
    let (node, dir, _db) = linked_with_db("plugins-forged-owner", None);
    let viewer = browser_key(70);
    pair_browser(
        &node,
        &viewer,
        BROWSER_USER,
        device_trust::DeviceRole::Viewer,
    );
    let mut n = 1_000;
    for (method, p) in plugin_changes() {
        for requester in relay_requesters() {
            n += 1;
            let request = browser_request(
                &node,
                &viewer,
                method,
                &request_id(n),
                &with_forged_context(p.clone()),
            );
            let relayed = as_relayed(&request, requester.as_ref());
            let reply = route_sealed(&node, &relayed);
            assert_eq!(reply["ok"], false, "{method}, {requester:?}: {reply:?}");
            assert_eq!(
                reply["code"], "not_allowed",
                "{method}, {requester:?}: {reply:?}"
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

/// An owner's or admin's plugin changes reach the handler as that device,
/// as the recorder's own list records it, with only the method's own fields:
/// what the browser sealed as who asks (or as anything else only the
/// recorder sets) is gone, and the relay's `requester`, there or not,
/// changes nothing.
#[test]
fn a_managers_plugin_changes_reach_the_handler_as_the_listed_device_only() {
    let (node, dir, _db) = linked_with_db("plugins-managers", None);
    let owner = browser_key(71);
    let admin = browser_key(72);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    pair_browser(&node, &admin, BROWSER_USER, device_trust::DeviceRole::Admin);
    let mut n = 2_000;
    for (key, role) in [
        (&owner, device_trust::DeviceRole::Owner),
        (&admin, device_trust::DeviceRole::Admin),
    ] {
        let listed = device_trust::PortalActor {
            device_id: device_trust::device_id(&public_of(key)),
            user_id: BROWSER_USER.into(),
            tenant: TENANT.into(),
            role: Some(role),
            kind: device_trust::DeviceKind::Browser,
            mcp: None,
        };
        for (method, p) in plugin_changes() {
            for requester in relay_requesters() {
                n += 1;
                let request = browser_request(
                    &node,
                    key,
                    method,
                    &request_id(n),
                    &with_forged_context(p.clone()),
                );
                let routed = node.route_portal_request(&as_relayed(&request, requester.as_ref()));
                let devices::Routed::Handle { actor, params, .. } = routed else {
                    panic!("{method}, {role:?}, {requester:?}: {routed:?}");
                };
                assert_eq!(actor, listed, "{method}, {requester:?}");
                assert_eq!(params, p, "{method}, {role:?}, {requester:?}");
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

/// Not only the plugin methods: every method that reaches the handler
/// arrives without any parameter only the recorder sets, so a method added
/// later cannot take who asks from the browser either.
#[test]
fn no_relayed_method_passes_on_what_only_the_recorder_sets() {
    let (node, dir, _db) = linked_with_db("recorder-context", None);
    let owner = browser_key(73);
    pair_browser(&node, &owner, BROWSER_USER, device_trust::DeviceRole::Owner);
    let own_fields = json!({
        "id": "cam-1",
        "camera_id": "cam-1",
        "settings": {"_nested_fields_stay": true},
    });
    let mut handled = 0;
    for (n, method) in device_trust::roles::all_mapped_methods().enumerate() {
        // The device list's own methods are answered by the link itself.
        if method.starts_with("devices.") {
            continue;
        }
        let request = browser_request(
            &node,
            &owner,
            method,
            &request_id(3_000 + n as u64),
            &with_forged_context(own_fields.clone()),
        );
        let routed = node.route_portal_request(&as_relayed(&request, None));
        let devices::Routed::Handle { actor, params, .. } = routed else {
            panic!("{method}: {routed:?}");
        };
        assert_eq!(params, own_fields, "{method}");
        assert_eq!(actor.role, Some(device_trust::DeviceRole::Owner));
        handled += 1;
    }
    assert!(handled > 50, "{handled} methods checked");
    fs::remove_dir_all(dir).unwrap();
}

#[path = "device_ops_tests.rs"]
mod device_ops_tests;

#[path = "assistant_route_tests.rs"]
mod assistant_route_tests;

#[tokio::test]
async fn combined_streams_refused_by_an_older_portal_over_https_leave_the_link_alone() {
    let (endpoint, captured, server) = serve_scripted(vec![(401, None)]);
    let dir = temp_dir("smart-streams-older");
    let mut node = CloudNode::open(dir.clone()).unwrap();
    node.install_linked_for_test(&endpoint, TENANT, "6ba7b812-9dad-11d1-80b4-00c04fd430c8", 3)
        .unwrap();
    let pushed = node.push_smart_streams(&json!({"streams": []})).await;
    server.join().unwrap();
    assert!(
        matches!(&pushed, Err(CloudError::NotOffered(op)) if op == "smart_streams"),
        "{pushed:?}"
    );
    assert_eq!(captured.lock().unwrap()[0]["operation"], "smart_streams");
    assert_eq!(node.report().unwrap().cloud_problem, None);
    let _ = std::fs::remove_dir_all(dir);
}
