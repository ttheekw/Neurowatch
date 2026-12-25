use super::*;
use crate::config::AppConfig;
use crate::license::testing as licenses;
use crate::pipeline::hwaccel::HwAccelKind;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn recorder(dir: &std::path::Path, token: Option<&str>) -> Arc<RwLock<AppState>> {
    let mut state = AppState::with_database(
        AppConfig::default(),
        dir.join("config.json"),
        HwAccelKind::Software,
        crate::db::connection::open_in_memory().unwrap(),
    );
    state.license = licenses::state(dir);
    if let Some(token) = token {
        state.use_license(token).unwrap();
    }
    Arc::new(RwLock::new(state))
}

/// A portal answering one request; its address and the request it got.
async fn portal(status: &'static str, answer: Value) -> (String, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        // Until the JSON body is complete.
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            seen.extend_from_slice(&buf[..n]);
            if n == 0 || seen.ends_with(b"}") {
                break;
            }
        }
        let body = answer.to_string();
        let reply = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(reply.as_bytes()).await.unwrap();
        String::from_utf8(seen).unwrap()
    });
    (address, served)
}

#[tokio::test]
async fn an_upgrade_on_the_website_reaches_the_recorder() {
    let dir = licenses::temp_dir("checkin-upgrade");
    let state = recorder(&dir, Some(&licenses::token(32)));
    let (address, served) = portal("200 OK", json!({"license_token": licenses::token(64)})).await;
    assert_eq!(check(&state, &address).await, Ok(true));
    assert_eq!(state.read().await.license.camera_limit(), 64);
    assert_eq!(licenses::state(&dir).camera_limit(), 64, "saved");
    let request = served.await.unwrap();
    assert!(
        request.starts_with("POST /v1/licenses/heartbeat "),
        "{request}"
    );
    let sent: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(sent["license_id"], "lic-test-1");
    assert_eq!(sent["license_token"], licenses::token(32));
    assert_eq!(sent["machine_id"], licenses::machine().display());
    let mut names: Vec<_> = sent.as_object().unwrap().keys().cloned().collect();
    names.sort();
    // The portal refuses any other field.
    assert_eq!(
        names,
        [
            "activation_id",
            "app_version",
            "install_label",
            "license_id",
            "license_token",
            "machine_id",
            "token_serial"
        ]
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn nothing_the_portal_says_lowers_or_removes_a_license() {
    let soon = crate::license::now_epoch() + 1000;
    for (status, answer) in [
        (
            "200 OK",
            json!({"license_token": null, "status": "refunded", "active": false}),
        ),
        (
            "200 OK",
            json!({"license_token": licenses::token(32), "tier": 32}),
        ),
        (
            "200 OK",
            json!({"license_token": licenses::trial_token(256, soon)}),
        ),
        ("200 OK", json!({"license_token": "NW1-forged.token"})),
        ("401 Unauthorized", json!({"message": "unknown license"})),
        ("503 Service Unavailable", json!({})),
    ] {
        let dir = licenses::temp_dir("checkin-keeps");
        let state = recorder(&dir, Some(&licenses::token(64)));
        let (address, _served) = portal(status, answer.clone()).await;
        assert_ne!(check(&state, &address).await, Ok(true), "{answer}");
        assert_eq!(state.read().await.license.camera_limit(), 64, "{answer}");
        assert_eq!(licenses::state(&dir).camera_limit(), 64, "{answer}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn without_a_license_or_a_portal_there_is_only_a_message() {
    let dir = licenses::temp_dir("checkin-none");
    let free = recorder(&dir, None);
    assert!(check(&free, "http://127.0.0.1:9").await.is_err());
    let state = recorder(&dir, Some(&licenses::token(32)));
    assert!(check(&state, "http://127.0.0.1:9").await.is_err());
    // Activated offline (as the test license is): never asks by itself.
    daily(&state).await;
    assert_eq!(state.read().await.license.camera_limit(), 32);
    let _ = std::fs::remove_dir_all(dir);
}
