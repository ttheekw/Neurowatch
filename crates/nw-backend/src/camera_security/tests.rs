use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use nw_core::camera::{CameraConfig, CameraStream, OnvifEndpoint};
use nw_core::camera_security::{CheckKind, FirmwareInfo, Severity};
use tokio::sync::RwLock;

use super::checks::{build_report, password_check, Facts};
use super::net::HostClass;
use super::weak_passwords::PasswordVerdict;
use super::*;
use crate::camera_tls::CertificateStatus;

fn camera(url: &str) -> CameraConfig {
    let mut camera = CameraConfig::new("Cam", url);
    camera.id = "cam".into();
    camera
}

fn onvif(device_url: &str, allow_password_text: bool) -> Option<OnvifEndpoint> {
    Some(OnvifEndpoint {
        device_url: device_url.into(),
        events_url: None,
        ptz_url: None,
        allow_password_text,
    })
}

fn facts(host: HostClass) -> Facts {
    Facts {
        tls: CertificateStatus::default(),
        firmware: FirmwareInfo::default(),
        host,
    }
}

fn severity_of(report: &CameraSecurityReport, check: CheckKind) -> Severity {
    report
        .findings
        .iter()
        .find(|finding| finding.check == check)
        .map(|finding| finding.severity)
        .unwrap()
}

fn with_password(mut camera: CameraConfig, username: &str, password: &str) -> CameraConfig {
    camera.username = Some(username.into());
    camera.password_b64 = Some(STANDARD.encode(password));
    camera
}

#[test]
fn a_report_lists_every_check_in_order_with_steps_for_each_problem() {
    let report = build_report(
        &with_password(camera("rtsp://192.168.1.64/live"), "admin", "admin"),
        &facts(HostClass::Private),
        42,
        false,
    );
    let checks: Vec<CheckKind> = report.findings.iter().map(|f| f.check).collect();
    assert_eq!(checks, CheckKind::ALL.to_vec());
    assert_eq!(report.overall, Severity::Critical);
    assert_eq!(report.checked_at_ms, 42);
    for finding in &report.findings {
        assert!(!finding.title.is_empty() && !finding.summary.is_empty());
        if finding.severity >= Severity::Warn {
            assert!(!finding.fix_steps.is_empty(), "{finding:?}");
        }
    }
}

#[test]
fn usb_and_local_cameras_get_no_network_checks() {
    for url in [
        "/dev/video0".to_owned(),
        crate::pipeline::capture::tests::mf_address(),
        "file:///tmp/clip.mp4".to_owned(),
    ] {
        let usb = with_password(camera(&url), "admin", "admin");
        let report = build_report(&usb, &facts(HostClass::NoHost), 1, false);
        assert_eq!(report.overall, Severity::NotApplicable, "{url}");
        assert!(report
            .findings
            .iter()
            .all(|finding| finding.severity == Severity::NotApplicable));
        // And through the shared state, whatever it has cached.
        let security = CameraSecurity::default();
        assert_eq!(security.report(&usb, 1).overall, Severity::NotApplicable);
    }
}

#[test]
fn every_saved_credential_is_checked_and_the_worst_wins() {
    let strong = "Tq7!rain-Lamp-42";
    assert_eq!(
        password_check(&camera("rtsp://10.0.0.5/live")),
        PasswordVerdict::NoCredentials
    );
    assert_eq!(
        password_check(&with_password(
            camera("rtsp://10.0.0.5/live"),
            "ops",
            strong
        )),
        PasswordVerdict::NotListed
    );
    assert_eq!(
        password_check(&with_password(
            camera("rtsp://10.0.0.5/live"),
            "ops",
            "123456"
        )),
        PasswordVerdict::KnownDefault
    );
    // In the stream URL, percent-encoded.
    assert_eq!(
        password_check(&camera("rtsp://ops:p%61ss@10.0.0.5/live")),
        PasswordVerdict::KnownDefault
    );
    assert_eq!(
        password_check(&camera("rtsp://ops:ops@10.0.0.5/live")),
        PasswordVerdict::SameAsUsername
    );
    // A user name in the URL without a password gives no verdict.
    assert_eq!(
        password_check(&camera("rtsp://ops@10.0.0.5/live")),
        PasswordVerdict::NoCredentials
    );
    // The sub stream and listed streams count too; the worst wins.
    let mut sub = with_password(camera("rtsp://10.0.0.5/live"), "ops", strong);
    sub.sub_url = Some("rtsp://ops:@10.0.0.5/sub".into());
    assert_eq!(password_check(&sub), PasswordVerdict::Empty);
    let mut listed = with_password(camera("rtsp://10.0.0.5/live"), "ops", strong);
    listed.streams.push(CameraStream {
        id: "1".into(),
        name: "Main".into(),
        url: "rtsp://viewer:888888@10.0.0.5/live".into(),
        width: None,
        height: None,
    });
    assert_eq!(password_check(&listed), PasswordVerdict::KnownDefault);
    // A user name saved alone: empty, unless a URL carries the password.
    let mut alone = camera("rtsp://10.0.0.5/live");
    alone.username = Some("ops".into());
    assert_eq!(password_check(&alone), PasswordVerdict::Empty);
    alone.url = format!("rtsp://ops:{strong}@10.0.0.5/live");
    assert_eq!(password_check(&alone), PasswordVerdict::NotListed);
}

#[test]
fn password_findings_never_warn_without_a_reason() {
    let report = |camera: &CameraConfig| {
        severity_of(
            &build_report(camera, &facts(HostClass::Private), 1, false),
            CheckKind::DefaultPassword,
        )
    };
    assert_eq!(report(&camera("rtsp://10.0.0.5/live")), Severity::Info);
    assert_eq!(
        report(&with_password(
            camera("rtsp://10.0.0.5/live"),
            "ops",
            "Tq7!rain-Lamp-42"
        )),
        Severity::Ok
    );
    assert_eq!(
        report(&with_password(
            camera("rtsp://10.0.0.5/live"),
            "root",
            "ubnt"
        )),
        Severity::Critical
    );
}

#[test]
fn a_short_password_is_a_warning_although_no_list_has_it() {
    let short = with_password(camera("rtsp://10.0.0.5/live"), "ops", "kR7!x");
    assert_eq!(password_check(&short), PasswordVerdict::Short);
    let report = build_report(&short, &facts(HostClass::Private), 1, false);
    assert_eq!(
        severity_of(&report, CheckKind::DefaultPassword),
        Severity::Warn
    );
}

#[test]
fn no_password_or_username_reaches_a_report() {
    let username = "svc-watcher-7";
    let passwords = ["Zq-unusual-77", "hikvision", "svc-watcher-7"];
    for password in passwords {
        let mut configured = with_password(camera("rtsp://192.168.1.64/live"), username, password);
        configured.sub_url = Some(format!("rtsp://{username}:{password}@192.168.1.64/sub"));
        configured.onvif = onvif("http://192.168.1.64/onvif/device_service", true);
        let security = CameraSecurity::default();
        let report = security.report(&configured, 1);
        let all = security.reports(std::slice::from_ref(&configured), 1);
        let encoded = STANDARD.encode(password);
        for text in [
            serde_json::to_string(&report).unwrap(),
            serde_json::to_string(&all).unwrap(),
            format!("{report:?}"),
            format!("{all:?}"),
        ] {
            for secret in [password, username, encoded.as_str(), "@", "192.168.1.64"] {
                assert!(
                    !text.to_lowercase().contains(&secret.to_lowercase()),
                    "{secret} leaked"
                );
            }
        }
    }
}

#[test]
fn unencrypted_connections_are_info_on_a_private_network_and_a_warning_otherwise() {
    let transport = |camera: &CameraConfig, host| {
        severity_of(
            &build_report(camera, &facts(host), 1, false),
            CheckKind::Transport,
        )
    };
    let plain = camera("rtsp://192.168.1.64/live");
    assert_eq!(transport(&plain, HostClass::Private), Severity::Info);
    assert_eq!(transport(&plain, HostClass::Unknown), Severity::Info);
    assert_eq!(transport(&plain, HostClass::Public), Severity::Warn);
    let mut encrypted = camera("rtsps://192.168.1.64/live");
    assert_eq!(transport(&encrypted, HostClass::Private), Severity::Ok);
    encrypted.onvif = onvif("https://192.168.1.64/onvif/device_service", false);
    assert_eq!(transport(&encrypted, HostClass::Private), Severity::Ok);
    // Plain ONVIF control is noted; a password allowed in the clear warns.
    encrypted.onvif = onvif("http://192.168.1.64/onvif/device_service", false);
    assert_eq!(transport(&encrypted, HostClass::Private), Severity::Info);
    encrypted.onvif = onvif("http://192.168.1.64/onvif/device_service", true);
    let report = build_report(&encrypted, &facts(HostClass::Private), 1, false);
    assert_eq!(severity_of(&report, CheckKind::Transport), Severity::Warn);
    let finding = &report.findings[1];
    assert!(finding.fix_steps[0].contains("Allow sending the password unencrypted"));
    // So does a plain event or PTZ service beside an encrypted device one.
    encrypted.onvif = onvif("https://192.168.1.64/onvif/device_service", false);
    if let Some(onvif) = &mut encrypted.onvif {
        onvif.ptz_url = Some("http://192.168.1.64/onvif/ptz".into());
    }
    assert_eq!(transport(&encrypted, HostClass::Private), Severity::Info);
    // An address of an unknown kind is never called encrypted.
    let odd = camera("srt://192.168.1.64:9000");
    assert_eq!(transport(&odd, HostClass::Private), Severity::Info);
    // A plain sub stream counts even when the main stream is encrypted.
    let mut mixed = camera("rtsps://192.168.1.64/live");
    mixed.sub_url = Some("rtsp://192.168.1.64/sub".into());
    assert_eq!(transport(&mixed, HostClass::Private), Severity::Info);
}

#[test]
fn the_certificate_check_reads_the_trust_status_only() {
    let certificate = |camera: &CameraConfig, tls: CertificateStatus| {
        severity_of(
            &build_report(
                camera,
                &Facts {
                    tls,
                    ..facts(HostClass::Private)
                },
                1,
                false,
            ),
            CheckKind::Certificate,
        )
    };
    let plain = camera("rtsp://192.168.1.64/live");
    assert_eq!(
        certificate(&plain, CertificateStatus::default()),
        Severity::NotApplicable
    );
    let tls = camera("rtsps://192.168.1.64/live");
    assert_eq!(
        certificate(&tls, CertificateStatus::default()),
        Severity::Info
    );
    let pinned = CertificateStatus {
        pinned_sha256: Some("AA".into()),
        ..CertificateStatus::default()
    };
    assert_eq!(certificate(&tls, pinned.clone()), Severity::Ok);
    let changed = CertificateStatus {
        rejected_sha256: Some("BB".into()),
        ..pinned
    };
    assert_eq!(certificate(&tls, changed), Severity::Critical);
    let skipped = CertificateStatus {
        skip_check: true,
        ..CertificateStatus::default()
    };
    assert_eq!(certificate(&tls, skipped), Severity::Warn);
}

#[test]
fn the_firmware_check_shows_the_version_and_its_change() {
    let firmware = |camera: &CameraConfig, firmware: FirmwareInfo| {
        let report = build_report(
            camera,
            &Facts {
                firmware,
                ..facts(HostClass::Private)
            },
            1,
            false,
        );
        let finding = report.findings[3].clone();
        assert_eq!(finding.check, CheckKind::Firmware);
        finding
    };
    let plain = camera("rtsp://192.168.1.64/live");
    assert_eq!(
        firmware(&plain, FirmwareInfo::default()).severity,
        Severity::NotApplicable
    );
    let mut with_onvif = plain.clone();
    with_onvif.onvif = onvif("http://192.168.1.64/onvif/device_service", false);
    assert_eq!(
        firmware(&with_onvif, FirmwareInfo::default()).severity,
        Severity::Info
    );
    let known = FirmwareInfo {
        current: Some("V5.5".into()),
        seen_at_ms: Some(1),
        ..FirmwareInfo::default()
    };
    let ok = firmware(&with_onvif, known.clone());
    assert_eq!(ok.severity, Severity::Ok);
    assert!(ok.summary.contains("V5.5"));
    let changed = firmware(
        &with_onvif,
        FirmwareInfo {
            previous: Some("V5.4".into()),
            changed_at_ms: Some(2),
            ..known
        },
    );
    assert_eq!(changed.severity, Severity::Info);
    assert!(changed.summary.contains("V5.4") && changed.summary.contains("V5.5"));
    assert!(!changed.fix_steps.is_empty());
}

#[test]
fn a_public_address_is_critical_and_a_host_name_waits_for_its_lookup() {
    let security = CameraSecurity::default();
    let exposure =
        |camera: &CameraConfig| severity_of(&security.report(camera, 1), CheckKind::Exposure);
    assert_eq!(exposure(&camera("rtsp://192.168.1.64/live")), Severity::Ok);
    assert_eq!(
        exposure(&camera("rtsp://81.2.69.160/live")),
        Severity::Critical
    );
    assert_eq!(exposure(&camera("rtsp://[fd00::5]/live")), Severity::Ok);
    assert_eq!(exposure(&camera("rtsp://cam.local/live")), Severity::Ok);
    let named = camera("rtsp://cam.example.com/live");
    assert_eq!(exposure(&named), Severity::Info);
    security.inner().dns.insert(
        "cam.example.com".into(),
        (Instant::now(), HostClass::Public),
    );
    assert_eq!(exposure(&named), Severity::Critical);
    // A failed lookup keeps the last answer.
    security.looked_up("cam.example.com", HostClass::Unknown);
    assert_eq!(exposure(&named), Severity::Critical);
    security.looked_up("cam.example.com", HostClass::Private);
    assert_eq!(exposure(&named), Severity::Ok);
    // Any of the camera's hosts counts: here its ONVIF service.
    let mut split = camera("rtsp://192.168.1.64/live");
    split.onvif = onvif("http://81.2.69.160/onvif/device_service", false);
    assert_eq!(exposure(&split), Severity::Critical);
}

#[test]
fn neither_the_portal_nor_the_assistant_may_call_the_security_check() {
    for method in [
        "camera.security.report",
        "camera.security.report_all",
        "camera.security.refresh",
    ] {
        assert!(!crate::cloud::mcp_policy::ASSISTANT_METHODS.contains(&method));
        assert_eq!(
            crate::accounts::access::required_role(method),
            crate::accounts::Role::Admin
        );
    }
}

// The background work against a loopback ONVIF device ----------------------

/// A loopback ONVIF device answering from `reply(body)`.
async fn device(
    reply: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let reply = Arc::new(reply);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let reply = Arc::clone(&reply);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let Ok(read) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buffer.len() >= end + 4 + length {
                        break String::from_utf8_lossy(&buffer[end + 4..end + 4 + length])
                            .into_owned();
                    }
                };
                let (status, text) = reply(&body);
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    text.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(text.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, task)
}

const INFO: &str = "<Envelope><Body><GetDeviceInformationResponse><Manufacturer>ACME</Manufacturer><Model>C1</Model><FirmwareVersion>V9.1</FirmwareVersion><SerialNumber>SN-1</SerialNumber></GetDeviceInformationResponse></Body></Envelope>";

fn state_with(cameras: Vec<CameraConfig>) -> Arc<RwLock<AppState>> {
    let mut config = crate::config::AppConfig::default();
    config.cameras = cameras;
    let dir = std::env::temp_dir().join(format!("nw-security-{}", uuid::Uuid::new_v4()));
    Arc::new(RwLock::new(AppState::with_database(
        config,
        dir.join("config.json"),
        crate::pipeline::hwaccel::HwAccelKind::Software,
        crate::db::connection::open_in_memory().unwrap(),
    )))
}

fn onvif_camera(port: u16, password: &str) -> CameraConfig {
    let mut camera = with_password(
        camera(&format!("rtsp://127.0.0.1:{port}/live")),
        "ops",
        password,
    );
    camera.onvif = onvif(
        &format!("http://127.0.0.1:{port}/onvif/device_service"),
        false,
    );
    camera
}

#[tokio::test]
async fn a_refused_password_costs_at_most_one_sign_in_and_nothing_is_retried() {
    let signed = Arc::new(AtomicUsize::new(0));
    let (port, server) = {
        let signed = Arc::clone(&signed);
        device(move |body| {
            if body.contains("GetSystemDateAndTime") {
                return (200, "<Envelope><Body/></Envelope>".into());
            }
            if body.contains("UsernameToken") {
                signed.fetch_add(1, Ordering::SeqCst);
            }
            (401, String::new())
        })
        .await
    };
    let state = state_with(vec![onvif_camera(port, "Wrong-But-Long-9")]);
    let security = CameraSecurity::default();
    security.recheck(&state, None).await;
    assert!(signed.load(Ordering::SeqCst) <= 1, "one sign-in at most");
    let before = signed.load(Ordering::SeqCst);
    // Asked again at once: within its read interval, nothing is sent.
    security.recheck(&state, None).await;
    assert_eq!(signed.load(Ordering::SeqCst), before);
    let camera = state.read().await.config.cameras[0].clone();
    assert_eq!(security.report(&camera, 1).firmware.current, None);
    server.abort();
}

#[tokio::test]
async fn a_recheck_reads_an_unknown_firmware_once_and_reuses_the_pollers_version() {
    let asked = Arc::new(AtomicUsize::new(0));
    let (port, server) = {
        let asked = Arc::clone(&asked);
        device(move |body| {
            if body.contains("<tds:GetDeviceInformation") {
                asked.fetch_add(1, Ordering::SeqCst);
                return (200, INFO.into());
            }
            (200, "<Envelope><Body/></Envelope>".into())
        })
        .await
    };
    let state = state_with(vec![onvif_camera(port, "Tq7!rain-Lamp-42")]);
    let security = CameraSecurity::default();
    security.recheck(&state, None).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let camera = state.read().await.config.cameras[0].clone();
    assert_eq!(
        security.report(&camera, 1).firmware.current.as_deref(),
        Some("V9.1")
    );
    security.recheck(&state, None).await;
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "not again within its interval"
    );

    // When the identity poller already knows the version, nothing is sent,
    // and a different version is a change.
    let other = CameraSecurity::default();
    other.observe("cam", "V9.0");
    state
        .read()
        .await
        .identities
        .set_firmware("cam", Some("V9.1"));
    other.recheck(&state, None).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let report = other.report(&camera, 1);
    assert_eq!(report.firmware.previous.as_deref(), Some("V9.0"));
    assert_eq!(severity_of(&report, CheckKind::Firmware), Severity::Info);
    server.abort();
}

#[tokio::test]
async fn a_refresh_returns_at_once_runs_alone_and_clears_its_flag() {
    let state = state_with(vec![camera("/dev/video0")]);
    let security = Arc::new(CameraSecurity::default());
    let started = security.refresh(Arc::clone(&state), None);
    assert!(started.started);
    let again = security.refresh(Arc::clone(&state), None);
    assert!(!again.started && again.retry_after_secs >= 1);
    tokio::time::timeout(Duration::from_secs(10), async {
        while security.is_refreshing() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the re-check ends");
    // Still within the cooldown after it ended.
    assert!(!security.refresh(Arc::clone(&state), None).started);
}

#[tokio::test]
async fn a_silent_device_is_cut_off_by_the_time_limits() {
    // Accepts connections and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let url = format!("http://127.0.0.1:{port}/onvif/device_service");
    let started = Instant::now();
    assert_eq!(read_firmware(&url, None).await, None);
    assert!(
        started.elapsed() < ONVIF_TIMEOUT * 2 + Duration::from_secs(5),
        "bounded"
    );
    server.abort();
}

#[tokio::test]
async fn the_run_loop_copies_versions_saves_them_and_forgets_removed_cameras() {
    let dir = std::env::temp_dir().join(format!("nw-security-run-{}", uuid::Uuid::new_v4()));
    let path = dir.join(FILE_NAME);
    // Saved by an earlier run: one camera since removed, one at an old version.
    let mut saved = FirmwareLog::default();
    saved.observe("cam", "V1", 1);
    saved.observe("gone", "V3", 1);
    saved.save(&path).unwrap();

    let mut configured = camera("rtsp://192.168.1.64/live");
    configured.onvif = onvif("http://192.168.1.64/onvif/device_service", false);
    let state = state_with(vec![configured.clone()]);
    state
        .read()
        .await
        .identities
        .set_firmware("cam", Some("V2"));
    let security = Arc::new(CameraSecurity::default());
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(run(
        Arc::clone(&state),
        Arc::clone(&security),
        Some(path.clone()),
        shutdown_rx,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let on_disk = FirmwareLog::load(&path);
            if on_disk.info("cam").current.as_deref() == Some("V2")
                && on_disk.info("gone").current.is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the change is saved");
    let report = security.report(&configured, 1);
    assert_eq!(report.firmware.previous.as_deref(), Some("V1"));
    assert_eq!(report.firmware.current.as_deref(), Some("V2"));
    shutdown.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_camera_the_limit_stopped_keeps_its_firmware_and_news_is_saved_once() {
    let dir = std::env::temp_dir().join(format!("nw-security-held-{}", uuid::Uuid::new_v4()));
    let path = dir.join(FILE_NAME);
    let security = CameraSecurity::default();
    security.load(path.clone()).await;
    security.observe("held", "V1");
    security.observe("gone", "V1");
    security.prune(&[], &["held".to_owned()]);
    security.save_news().await;
    let log = FirmwareLog::load(&path);
    assert_eq!(log.info("held").current.as_deref(), Some("V1"));
    assert_eq!(log.info("gone").current, None);
    std::fs::remove_file(&path).unwrap();
    security.observe("held", "V1");
    security.save_news().await;
    assert!(!path.exists(), "nothing new, nothing written");
    let _ = std::fs::remove_dir_all(&dir);
}
