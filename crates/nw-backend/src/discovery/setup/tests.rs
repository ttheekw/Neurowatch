//! Setup jobs end to end on loopback: a mock Reolink JSON API, an RTSP port
//! that opens, the shared sign-in budget with stream checks, stopping, and
//! the brand look of a stream check that finds no RTSP port.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::common::Limits;
use super::{reolink, SetupConfig, SetupKind, SetupOutcome, SetupRequest, SetupStatus};
use crate::discovery::detect::tests::{closed_port, credentials, PASS};
use crate::discovery::detect::{DetectOutcome, DetectRequest};
use crate::discovery::progress::StepStatus;
use crate::discovery::DiscoveryService;

/// How the mock Reolink camera behaves.
#[derive(Clone)]
struct Camera {
    password: &'static str,
    /// Its port settings, as `GetNetPort` gives them.
    net_port: Value,
    /// Never answers `Login` (to test stopping).
    hang_on_login: bool,
    /// Answers with a web page instead of the API.
    not_reolink: bool,
}

impl Camera {
    fn new(rtsp_port: u16) -> Self {
        Self {
            password: PASS,
            net_port: json!({
                "httpEnable": 1, "httpPort": 80, "httpsEnable": 0, "httpsPort": 443,
                "mediaPort": 9000, "onvifEnable": 0, "onvifPort": 8000,
                "rtmpEnable": 0, "rtmpPort": 1935, "rtspEnable": 0, "rtspPort": rtsp_port,
                "someFutureField": "kept"
            }),
            hang_on_login: false,
            not_reolink: false,
        }
    }
}

/// What the mock saw: each command and its JSON body.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).into_owned();
            let length = head
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while data.len() < end + 4 + length {
                let n = stream.read(&mut buf).await.ok()?;
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
            }
            let body = data[end + 4..].to_vec();
            let target = head
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            return Some((target, body));
        }
    }
}

async fn mock_reolink(camera: Camera) -> (u16, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let camera = camera.clone();
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let Some((target, body)) = read_request(&mut stream).await else {
                    return;
                };
                if camera.not_reolink {
                    let page = "<html><body>Router</body></html>";
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                        page.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    return;
                }
                let cmd = target
                    .split(['?', '&'])
                    .find_map(|p| p.strip_prefix("cmd="))
                    .unwrap_or_default()
                    .to_owned();
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                log.lock().unwrap().push((cmd.clone(), request.clone()));
                let answer = match cmd.as_str() {
                    "GetDevInfo" => json!([{"cmd": "GetDevInfo", "code": 1,
                        "error": {"detail": "please login first", "rspCode": -6}}]),
                    "Login" => {
                        if camera.hang_on_login {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        let password = &request[0]["param"]["User"]["password"];
                        if password == camera.password {
                            json!([{"cmd": "Login", "code": 0,
                                "value": {"Token": {"leaseTime": 3600, "name": "tok-9Qz"}}}])
                        } else {
                            json!([{"cmd": "Login", "code": 1,
                                "error": {"detail": "login failed", "rspCode": -7}}])
                        }
                    }
                    "GetNetPort" => json!([{"cmd": "GetNetPort", "code": 0,
                        "value": {"NetPort": camera.net_port}}]),
                    "SetNetPort" => json!([{"cmd": "SetNetPort", "code": 0,
                        "value": {"rspCode": 200}}]),
                    "Logout" => json!([{"cmd": "Logout", "code": 0, "value": {"rspCode": 200}}]),
                    _ => {
                        json!([{"cmd": cmd, "code": 1, "error": {"detail": "not support", "rspCode": -9}}])
                    }
                };
                let text = answer.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    (port, seen)
}

fn logins(seen: &Seen) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(cmd, _)| cmd == "Login")
        .count()
}

fn config(http: u16) -> SetupConfig {
    SetupConfig {
        reolink: reolink::Ports {
            http,
            https: closed_port(),
        },
        ezviz_port: closed_port(),
        rtsp_port: closed_port(),
        limits: Limits {
            connect: Duration::from_millis(300),
            reply: Duration::from_millis(600),
        },
        reolink_wait: Duration::from_millis(600),
        ezviz_wait: Duration::from_millis(600),
        poll: Duration::from_millis(50),
        max_auth_failures: 2,
        deadline: Duration::from_secs(8),
        idle_abandon: Duration::from_secs(5),
    }
}

fn service(config: SetupConfig) -> DiscoveryService {
    DiscoveryService::for_detect_test(vec![closed_port()]).with_setup_config(config)
}

fn request(password: &str) -> SetupRequest {
    SetupRequest {
        address: "127.0.0.1".into(),
        kind: SetupKind::Reolink,
        credentials: Some(credentials(password)),
        allow_http: true,
    }
}

async fn finished(service: &DiscoveryService, setup_id: &str) -> SetupStatus {
    for _ in 0..800 {
        let status = service.setup_status(setup_id).expect("status");
        if status.status == "done" {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the setup did not finish");
}

async fn run(service: &DiscoveryService, request: SetupRequest) -> SetupStatus {
    let started = service.setup_start(request).await.expect("started");
    finished(service, &started.setup_id).await
}

fn step(status: &SetupStatus, id: &str) -> StepStatus {
    status
        .steps
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.status)
        .expect("step")
}

#[tokio::test]
async fn reolink_rtsp_and_onvif_are_turned_on_and_nothing_else_changes() {
    let rtsp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rtsp_port = rtsp.local_addr().unwrap().port();
    let (http, seen) = mock_reolink(Camera::new(rtsp_port)).await;
    let service = service(config(http));
    let status = run(&service, request(PASS)).await;
    assert_eq!(status.outcome, Some(SetupOutcome::Enabled), "{status:?}");
    assert!(status.rtsp_ready);
    assert_eq!(status.rtsp_port, Some(rtsp_port));
    assert_eq!((status.brand, status.label), ("reolink", "Reolink"));
    for id in ["connect", "sign_in", "read", "enable", "wait"] {
        assert_eq!(step(&status, id), StepStatus::Ok, "{id}: {status:?}");
    }
    assert!(status.steps[0]
        .detail
        .as_deref()
        .is_some_and(|d| d.contains("plain HTTP")));
    assert_eq!(status.sign_ins_unaccepted, 0);
    let seen = seen.lock().unwrap().clone();
    let set = seen
        .iter()
        .find(|(cmd, _)| cmd == "SetNetPort")
        .map(|(_, body)| body[0]["param"]["NetPort"].clone())
        .expect("SetNetPort");
    let mut expected = Camera::new(rtsp_port).net_port;
    expected["rtspEnable"] = json!(1);
    expected["onvifEnable"] = json!(1);
    assert_eq!(set, expected, "only RTSP and ONVIF change");
    assert!(seen.iter().any(|(cmd, _)| cmd == "Logout"));
    drop(rtsp);
}

#[tokio::test]
async fn reolink_already_on_changes_nothing() {
    let rtsp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rtsp_port = rtsp.local_addr().unwrap().port();
    let mut camera = Camera::new(rtsp_port);
    camera.net_port["rtspEnable"] = json!(1);
    camera.net_port["onvifEnable"] = json!(1);
    let (http, seen) = mock_reolink(camera).await;
    let status = run(&service(config(http)), request(PASS)).await;
    assert_eq!(
        status.outcome,
        Some(SetupOutcome::AlreadyEnabled),
        "{status:?}"
    );
    assert!(seen
        .lock()
        .unwrap()
        .iter()
        .all(|(cmd, _)| cmd != "SetNetPort"));
    drop(rtsp);
}

#[tokio::test]
async fn a_port_that_does_not_open_in_time_is_a_warning_not_a_failure() {
    let (http, _seen) = mock_reolink(Camera::new(closed_port())).await;
    let status = run(&service(config(http)), request(PASS)).await;
    assert_eq!(
        status.outcome,
        Some(SetupOutcome::EnabledNotReady),
        "{status:?}"
    );
    assert_eq!(step(&status, "enable"), StepStatus::Ok);
    assert_eq!(step(&status, "wait"), StepStatus::Warning);
    assert!(!status.rtsp_ready);
}

#[tokio::test]
async fn wrong_passwords_share_the_two_try_budget_with_stream_checks() {
    let (http, seen) = mock_reolink(Camera::new(closed_port())).await;
    let service = service(config(http));
    let first = run(&service, request("Wr0ng-pw!")).await;
    assert_eq!(
        first.outcome,
        Some(SetupOutcome::CredentialsRejected),
        "{first:?}"
    );
    assert_eq!(step(&first, "sign_in"), StepStatus::Failed);
    assert_eq!(first.sign_ins_unaccepted, 1);
    assert!(
        first.message.contains("at its local sign-in"),
        "{}",
        first.message
    );
    assert!(!first.message.contains("Wr0ng-pw!"));
    let second = run(&service, request("Wr0ng-pw!")).await;
    assert_eq!(second.sign_ins_unaccepted, 2);
    assert!(second.message.contains("stops there"), "{}", second.message);
    // Spent: neither a third setup nor a stream check sends it again.
    let third = run(&service, request("Wr0ng-pw!")).await;
    assert_eq!(third.outcome, Some(SetupOutcome::CredentialsRejected));
    assert_eq!(logins(&seen), 2);
    let detect = service
        .detect_start(
            DetectRequest {
                address: "127.0.0.1".into(),
                port: None,
                credentials: Some(credentials("Wr0ng-pw!")),
                from_portal: false,
            },
            &[],
        )
        .await
        .expect("detect");
    assert_eq!(detect.status, "done");
    assert_eq!(detect.outcome, Some(DetectOutcome::CredentialsRejected));
    // Another password starts afresh.
    let right = run(&service, request(PASS)).await;
    assert_eq!(
        right.outcome,
        Some(SetupOutcome::EnabledNotReady),
        "{right:?}"
    );
    assert_eq!(logins(&seen), 3);
}

#[tokio::test]
async fn a_web_page_is_not_a_reolink_camera_and_gets_no_password() {
    let mut camera = Camera::new(closed_port());
    camera.not_reolink = true;
    let (http, seen) = mock_reolink(camera).await;
    let status = run(&service(config(http)), request(PASS)).await;
    assert_eq!(
        status.outcome,
        Some(SetupOutcome::NotThisBrand),
        "{status:?}"
    );
    assert_eq!(step(&status, "connect"), StepStatus::Failed);
    assert_eq!(step(&status, "sign_in"), StepStatus::Skipped);
    assert!(status.hint.is_some());
    assert_eq!(logins(&seen), 0);
    assert_eq!(status.sign_ins_unaccepted, 0);
}

#[tokio::test]
async fn plain_http_needs_the_operators_permission() {
    let (http, seen) = mock_reolink(Camera::new(closed_port())).await;
    let mut req = request(PASS);
    req.allow_http = false;
    let status = run(&service(config(http)), req).await;
    assert_eq!(
        status.outcome,
        Some(SetupOutcome::EncryptionUnavailable),
        "{status:?}"
    );
    assert!(status
        .hint
        .as_deref()
        .is_some_and(|h| h.contains("Allow sending the password unencrypted")));
    assert_eq!(logins(&seen), 0);
}

#[tokio::test]
async fn stopping_ends_a_setup_promptly_and_one_camera_is_set_up_at_a_time() {
    let mut camera = Camera::new(closed_port());
    camera.hang_on_login = true;
    let (http, _seen) = mock_reolink(camera).await;
    let mut cfg = config(http);
    cfg.limits.reply = Duration::from_secs(10);
    let service = service(cfg);
    let started = service.setup_start(request(PASS)).await.expect("started");
    assert_eq!(started.status, "running");
    // The same camera is not checked or set up twice at once.
    let again = service.setup_start(request(PASS)).await;
    assert!(again.is_err());
    let detect = service
        .detect_start(
            DetectRequest {
                address: "127.0.0.1".into(),
                port: None,
                credentials: Some(credentials(PASS)),
                from_portal: false,
            },
            &[],
        )
        .await;
    assert!(detect.is_err());
    tokio::time::sleep(Duration::from_millis(150)).await;
    let at = std::time::Instant::now();
    service.setup_cancel(&started.setup_id).expect("cancel");
    let status = finished(&service, &started.setup_id).await;
    assert!(at.elapsed() < Duration::from_secs(2));
    assert_eq!(status.outcome, Some(SetupOutcome::Cancelled), "{status:?}");
    assert!(service.setup_cancel("gone").is_err());
    assert!(service.setup_status("gone").is_err());
}

#[tokio::test]
async fn a_setup_needs_a_username() {
    let service = service(config(closed_port()));
    let mut req = request(PASS);
    req.credentials = None;
    assert!(service.setup_start(req).await.is_err());
    let mut req = request(PASS);
    req.credentials = Some(crate::discovery::onvif::Credentials {
        username: String::new(),
        password: PASS.into(),
        allow_password_text: false,
    });
    assert!(service.setup_start(req).await.is_err());
}

#[tokio::test]
async fn statuses_and_debug_output_never_carry_the_password() {
    let (http, _seen) = mock_reolink(Camera::new(closed_port())).await;
    let service = service(config(http));
    let req = request("Wr0ng-pw!");
    assert!(!format!("{req:?}").contains("Wr0ng-pw!"));
    let status = run(&service, req).await;
    let text = serde_json::to_string(&status).unwrap();
    for secret in ["Wr0ng-pw!", PASS, "tok-9Qz"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}

#[tokio::test]
async fn a_check_without_rtsp_offers_to_turn_a_reolink_cameras_rtsp_on() {
    use crate::discovery::setup::brands::ProbePorts;
    let (http, seen) = mock_reolink(Camera::new(closed_port())).await;
    let mut cfg = crate::discovery::detect::DetectConfig::real();
    cfg.onvif_ports = vec![http];
    cfg.rtsp_ports = vec![closed_port()];
    cfg.port_connect = Duration::from_millis(200);
    cfg.onvif_budget = Duration::from_secs(3);
    cfg.rtsp = crate::discovery::detect::tests::FAST;
    cfg.brand_probe = Some(ProbePorts {
        http,
        https: closed_port(),
        ezviz: closed_port(),
        tapo_onvif: closed_port(),
    });
    cfg.probe_limits = Limits {
        connect: Duration::from_millis(300),
        reply: Duration::from_millis(600),
    };
    let service = DiscoveryService::for_test(closed_port()).with_detect_config(cfg);
    let started = service
        .detect_start(
            DetectRequest {
                address: "127.0.0.1".into(),
                port: None,
                credentials: Some(credentials(PASS)),
                from_portal: false,
            },
            &[],
        )
        .await
        .expect("started");
    let mut status = started;
    for _ in 0..800 {
        if status.status == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        status = service.detect_status(&status.detect_id, &[]).unwrap();
    }
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::NoRtspPort),
        "{status:?}"
    );
    assert_eq!(status.brand_id, Some("reolink"));
    let offer = status.auto_enable.clone().expect("offer");
    assert_eq!(
        (offer.brand, offer.label, offer.confirmed),
        ("reolink", "Reolink", true)
    );
    assert!(status.message.contains("Reolink"), "{}", status.message);
    let identify = status.steps.iter().find(|s| s.id == "identify").unwrap();
    assert_eq!(identify.status, StepStatus::Ok, "{status:?}");
    let ports = status.steps.iter().find(|s| s.id == "rtsp_ports").unwrap();
    assert_eq!(ports.status, StepStatus::Failed);
    assert!(ports.hint.is_some());
    // Looking sent no password.
    assert_eq!(logins(&seen), 0);
}

// -- EZVIZ (port 8000) ----------------------------------------------------

fn ezviz_request(password: &str) -> SetupRequest {
    SetupRequest {
        address: "127.0.0.1".into(),
        kind: SetupKind::Ezviz,
        credentials: Some(credentials(password)),
        allow_http: false,
    }
}

#[tokio::test]
async fn ezviz_rtsp_is_turned_on_and_every_other_switch_is_kept() {
    use super::ezviz::tests::{serve, Answer, Camera, PASSWORD};
    let rtsp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let camera = Camera::new(Answer::Accept);
    let before = camera.switches.lock().unwrap().clone();
    let addr = serve(camera.clone()).await;
    let mut config = config(closed_port());
    config.ezviz_port = addr.port();
    config.rtsp_port = rtsp.local_addr().unwrap().port();
    let status = run(&service(config), ezviz_request(PASSWORD)).await;
    assert_eq!(status.outcome, Some(SetupOutcome::Enabled), "{status:?}");
    assert_eq!((status.brand, status.label), ("ezviz", "EZVIZ"));
    assert!(status.rtsp_ready);
    for id in ["connect", "sign_in", "read", "enable", "wait"] {
        assert_eq!(step(&status, id), StepStatus::Ok, "{id}: {status:?}");
    }
    let puts = camera.puts.lock().unwrap().clone();
    let mut expected = before;
    expected["servicesSwitch"]["rtsp"] = json!(1);
    assert_eq!(puts, vec![expected], "only the RTSP switch changes");
    assert!(!format!("{status:?}").contains(PASSWORD));
    drop(rtsp);
}

#[tokio::test]
async fn an_ezviz_refusal_is_counted_once_and_shown_with_its_label_hint() {
    use super::ezviz::tests::{serve, Answer, Camera, PASSWORD};
    let camera = Camera::new(Answer::Refuse);
    let addr = serve(camera.clone()).await;
    let mut config = config(closed_port());
    config.ezviz_port = addr.port();
    let service = service(config);
    let status = run(&service, ezviz_request(PASSWORD)).await;
    assert_eq!(
        status.outcome,
        Some(SetupOutcome::CredentialsRejected),
        "{status:?}"
    );
    assert_eq!(step(&status, "sign_in"), StepStatus::Failed);
    assert!(
        status
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("verification code")),
        "{status:?}"
    );
    assert!(camera.puts.lock().unwrap().is_empty());
    assert_eq!(
        camera
            .password_frames
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}
