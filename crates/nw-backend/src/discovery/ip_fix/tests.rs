//! Address changes of wrong-subnet cameras against loopback responders that
//! answer like the cameras do: Hikvision SADP `update` and the Xiongmai
//! message 1532, with the right password or not, or no answer at all; and
//! every guard (Dahua discovery-only, not activated, the shared sign-in
//! budget, one change at a time, cancellation).

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::time::Duration;

use nw_core::camera::CameraConfig;
use nw_core::camera_discovery::{
    DiscoveryCandidate, IpFixMode, IpFixState, IpFixStatus, ScanResults, ScanStatus,
};

use super::super::tests::{
    by_address, closed_port, dahua_device, fake_dahua, fake_link, finished, is_dahua_search,
    is_sadp_inquiry, is_xiongmai, mac_of, ports, sadp_reply, xiongmai_settings, FakeLink,
};
use super::super::{detect, onvif::Credentials, xiongmai, DiscoveryService, Ports, Scope};
use super::*;

const RECORDER: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 10);
const FACTORY: &str = "192.0.0.64";
const RIGHT: &str = "Right-pa55";

fn recorder() -> Recorder {
    Recorder {
        address: RECORDER,
        prefix: 24,
        gateway: Some(Ipv4Addr::new(192, 168, 50, 1)),
    }
}

fn ip(text: &str) -> Ipv4Addr {
    text.parse().expect("address")
}

#[test]
fn the_next_free_address_skips_the_recorder_the_gateway_and_addresses_in_use() {
    let none = HashSet::new();
    assert_eq!(propose(&recorder(), &none), Some(ip("192.168.50.11")));
    let taken: HashSet<Ipv4Addr> = [ip("192.168.50.11"), ip("192.168.50.12")].into();
    assert_eq!(propose(&recorder(), &taken), Some(ip("192.168.50.13")));
    // Wraps round past the broadcast address, never the gateway or itself.
    let high = Recorder {
        address: ip("192.168.50.254"),
        ..recorder()
    };
    assert_eq!(propose(&high, &none), Some(ip("192.168.50.2")));
    // No gateway known: the first address is kept for it.
    let unknown = Recorder {
        gateway: None,
        ..recorder()
    };
    assert_eq!(gateway_for(&unknown), Some(ip("192.168.50.1")));
    // A network too small, or full.
    let tiny = Recorder {
        prefix: 31,
        ..recorder()
    };
    assert_eq!(propose(&tiny, &none), None);
    let full: HashSet<Ipv4Addr> = (1..=254).map(|n| Ipv4Addr::new(192, 168, 50, n)).collect();
    assert_eq!(propose(&recorder(), &full), None);
}

#[test]
fn a_typed_address_must_keep_the_camera_reachable() {
    let mask = ip("255.255.255.0");
    let gw = ip("192.168.50.1");
    let none = HashSet::new();
    assert!(check_static(&recorder(), ip("192.168.50.20"), mask, gw, &none).is_ok());
    let error = |address: &str, mask: &str, gateway: &str, taken: &HashSet<Ipv4Addr>| {
        check_static(&recorder(), ip(address), ip(mask), ip(gateway), taken)
            .unwrap_err()
            .0
    };
    let m = "255.255.255.0";
    assert!(error("10.0.0.5", m, "10.0.0.1", &none).contains("not on this recorder's network"));
    assert!(error("192.168.50.10", m, "192.168.50.1", &none).contains("recorder's own address"));
    assert!(error("192.168.50.0", m, "192.168.50.1", &none).contains("network's own address"));
    assert!(error("192.168.50.255", m, "192.168.50.1", &none).contains("network's own address"));
    assert!(error("192.168.50.20", m, "10.0.0.1", &none).contains("gateway"));
    assert!(error("192.168.50.20", m, "192.168.50.20", &none).contains("gateway"));
    assert!(error("192.168.50.20", "255.0.255.0", "192.168.50.1", &none).contains("subnet mask"));
    // A narrower mask that leaves the recorder outside.
    assert!(
        error("192.168.50.200", "255.255.255.128", "192.168.50.129", &none)
            .contains("could not reach this recorder")
    );
    let taken: HashSet<Ipv4Addr> = [ip("192.168.50.20")].into();
    assert!(error("192.168.50.20", m, "192.168.50.1", &taken).contains("already uses"));
}

#[test]
fn camera_addresses_in_use_are_read_from_every_stream_and_onvif_url() {
    let mut camera = CameraConfig::new("Gate", "rtsp://admin@192.168.50.21:554/a");
    camera.sub_url = Some("rtsp://192.168.50.22/b".into());
    camera.onvif = Some(nw_core::camera::OnvifEndpoint {
        device_url: "http://192.168.50.23/onvif/device_service".into(),
        events_url: None,
        ptz_url: None,
        allow_password_text: false,
    });
    let inner = Inner::default();
    let taken = taken_addresses(&inner, &[camera]);
    for used in ["192.168.50.21", "192.168.50.22", "192.168.50.23"] {
        assert!(taken.contains(&ip(used)), "{used}");
    }
}

/// A Hikvision camera answering SADP: each inquiry with its `ProbeMatch`,
/// each `update` naming its MAC with `success` when the password is right
/// (`answer_updates`; otherwise never).
async fn fake_hikvision(address: &str, activated: bool, answer_updates: bool) -> FakeLink {
    let reply = sadp_reply(address, "SN-HIK", closed_port(), activated);
    let wire_mac = mac_of(address);
    fake_link(move |datagram| {
        let text = String::from_utf8_lossy(datagram);
        if is_sadp_inquiry(datagram) {
            return vec![reply.clone().into_bytes()];
        }
        if !answer_updates || !text.contains("<Types>update</Types>") || !text.contains(&wire_mac) {
            return Vec::new();
        }
        let result = if text.contains(&format!("<Password>{RIGHT}</Password>")) {
            "success"
        } else {
            "failed"
        };
        vec![format!(
            "<ProbeMatch><Uuid>U</Uuid><MAC>{wire_mac}</MAC><Types>update</Types><Result>{result}</Result></ProbeMatch>"
        )
        .into_bytes()]
    })
    .await
}

fn is_update(datagram: &[u8]) -> bool {
    String::from_utf8_lossy(datagram).contains("<Types>update</Types>")
}

fn field(datagram: &[u8], tag: &str) -> Option<String> {
    let text = String::from_utf8_lossy(datagram).into_owned();
    let open = format!("<{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&format!("</{tag}>"))? + start;
    Some(text[start..end].to_owned())
}

async fn searched(service: &DiscoveryService) -> ScanResults {
    let started = service
        .start(Scope::Cidr("127.0.0.1".into()), false)
        .expect("started");
    finished(service, &started.scan_id, &[]).await
}

fn service_with(ports: Ports) -> DiscoveryService {
    DiscoveryService::with_ports(ports).with_recorder(RECORDER, 24)
}

fn request(candidate: &DiscoveryCandidate, password: &str, mode: IpFixMode) -> IpFixRequest {
    IpFixRequest {
        candidate_id: candidate.candidate_id.clone(),
        confirm_mac: candidate.mac.clone().unwrap_or_default(),
        mode,
        address: Some(ip("192.168.50.11")),
        subnet_mask: Some(ip("255.255.255.0")),
        gateway: Some(ip("192.168.50.1")),
        credentials: Credentials {
            username: "admin".into(),
            password: password.into(),
            allow_password_text: false,
        },
    }
}

async fn ended(service: &DiscoveryService, status: IpFixStatus) -> IpFixStatus {
    for _ in 0..200 {
        let now = service.ip_fix_status(&status.fix_id).expect("status");
        if now.state != IpFixState::Running {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the address change did not end");
}

#[tokio::test]
async fn a_hikvision_camera_on_the_factory_address_gets_the_proposed_address() {
    let camera = fake_hikvision(FACTORY, true, true).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY);
    assert!(found.wrong_subnet);

    let plan = service
        .ip_fix_plan(&found.candidate_id, &[])
        .await
        .expect("plan");
    assert_eq!(plan.family, "Hikvision / Annke / EZVIZ");
    assert_eq!(plan.model.as_deref(), Some("DS-2CD2143G2-I"));
    assert_eq!(plan.mac, "bc:ba:c0:00:00:40");
    assert_eq!(plan.current_address, FACTORY);
    assert_eq!(plan.recorder_network, "192.168.50.10/24");
    assert_eq!(plan.proposed_address, "192.168.50.11");
    assert_eq!(
        (plan.subnet_mask.as_str(), plan.gateway.as_str()),
        ("255.255.255.0", "192.168.50.1")
    );
    assert_eq!(plan.modes, [IpFixMode::Static, IpFixMode::Dhcp]);
    assert_eq!(plan.max_attempts, 2);
    assert!(plan.how.contains("SADP"));

    // A camera added at the proposed address already: the next one is offered.
    let added = CameraConfig::new("Gate", "rtsp://192.168.50.11/a");
    let next = service
        .ip_fix_plan(&found.candidate_id, &[added])
        .await
        .expect("plan");
    assert_eq!(next.proposed_address, "192.168.50.12");

    // The confirmation must name this camera.
    let mut wrong_mac = request(found, RIGHT, IpFixMode::Static);
    wrong_mac.confirm_mac = "bc:ba:c0:00:00:41".into();
    let refused = service.ip_fix_start(wrong_mac, &[]).unwrap_err();
    assert!(refused.0.contains("does not name this camera"), "{refused}");
    assert_eq!(camera.count(is_update), 0, "nothing sent");

    let status = service
        .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
        .expect("started");
    assert_eq!(status.state, IpFixState::Running);
    assert_eq!(status.new_address.as_deref(), Some("192.168.50.11"));
    let done = ended(&service, status).await;
    assert_eq!(done.state, IpFixState::Succeeded, "{done:?}");
    assert!(
        done.message.contains("took the address 192.168.50.11"),
        "{done:?}"
    );
    let sent = camera.received(is_update);
    assert_eq!(sent.len(), 1, "answered at once: sent once");
    assert_eq!(field(&sent[0], "MAC").as_deref(), Some("bc-ba-c0-00-00-40"));
    assert_eq!(
        field(&sent[0], "IPv4Address").as_deref(),
        Some("192.168.50.11")
    );
    assert_eq!(
        field(&sent[0], "IPv4SubnetMask").as_deref(),
        Some("255.255.255.0")
    );
    assert_eq!(
        field(&sent[0], "IPv4Gateway").as_deref(),
        Some("192.168.50.1")
    );
    assert_eq!(field(&sent[0], "DHCP").as_deref(), Some("false"));
}

#[tokio::test]
async fn a_hikvision_camera_can_be_switched_to_dhcp() {
    let camera = fake_hikvision("169.254.7.26", true, true).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, "169.254.7.26");
    let mut dhcp = request(found, RIGHT, IpFixMode::Dhcp);
    dhcp.address = None;
    let status = service.ip_fix_start(dhcp, &[]).expect("started");
    assert_eq!(status.new_address, None);
    let done = ended(&service, status).await;
    assert_eq!(done.state, IpFixState::Succeeded, "{done:?}");
    assert!(done.message.contains("DHCP"), "{done:?}");
    let sent = camera.received(is_update);
    assert_eq!(field(&sent[0], "DHCP").as_deref(), Some("true"));
}

#[tokio::test]
async fn wrong_passwords_spend_the_cameras_shared_sign_in_budget() {
    let camera = fake_hikvision(FACTORY, true, true).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY);

    let first = service
        .ip_fix_start(request(found, "guess", IpFixMode::Static), &[])
        .expect("started");
    let first = ended(&service, first).await;
    assert_eq!(first.state, IpFixState::Refused, "{first:?}");
    assert!(first.message.contains("refused"), "{first:?}");
    assert!(
        first
            .message
            .contains("over its maker's discovery protocol"),
        "{first:?}"
    );
    assert!(!first.message.contains("stops there"), "{first:?}");

    let second = service
        .ip_fix_start(request(found, "guess", IpFixMode::Static), &[])
        .expect("started");
    let second = ended(&service, second).await;
    assert_eq!(second.state, IpFixState::Refused);
    assert!(second.message.contains("stops there"), "{second:?}");
    assert_eq!(camera.count(is_update), 2);

    // The budget is spent: the same password is not sent again…
    let third = service
        .ip_fix_start(request(found, "guess", IpFixMode::Static), &[])
        .expect("answered");
    assert_eq!(third.state, IpFixState::Refused);
    assert!(third.message.contains("stops there"), "{third:?}");
    assert_eq!(camera.count(is_update), 2, "held back");

    // …nor by a camera check of the same address: one budget.
    let check = service
        .detect_start(
            detect::DetectRequest {
                address: FACTORY.into(),
                port: None,
                credentials: Some(Credentials {
                    username: "admin".into(),
                    password: "guess".into(),
                    allow_password_text: false,
                }),
                from_portal: false,
            },
            &[],
        )
        .await
        .expect("check");
    assert_eq!(check.status, "done", "not started: {check:?}");
    assert!(check.message.contains("stops there"), "{check:?}");
}

#[tokio::test]
async fn refused_changes_are_capped_per_camera_whatever_the_password() {
    let camera = fake_hikvision(FACTORY, true, true).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY);
    for password in ["one", "two", "three"] {
        let status = service
            .ip_fix_start(request(found, password, IpFixMode::Static), &[])
            .expect("started");
        assert_eq!(ended(&service, status).await.state, IpFixState::Refused);
    }
    let capped = service
        .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
        .unwrap_err();
    assert!(
        capped.0.contains("did not accept the change 3 times"),
        "{capped}"
    );
    assert_eq!(camera.count(is_update), 3);
}

#[tokio::test]
async fn an_unactivated_camera_must_be_activated_first() {
    let camera = fake_hikvision(FACTORY, false, true).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY);
    let plan = service
        .ip_fix_plan(&found.candidate_id, &[])
        .await
        .unwrap_err();
    assert!(plan.0.contains("not activated yet"), "{plan}");
    let start = service
        .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
        .unwrap_err();
    assert!(start.0.contains("Activate it first"), "{start}");
    assert_eq!(camera.count(is_update), 0);
}

#[tokio::test]
async fn a_dahua_camera_is_found_off_the_network_but_never_changed() {
    let dahua = fake_dahua(vec![
        dahua_device("192.168.1.108", "3c-ef-8c-00-00-02", 2, closed_port()),
        dahua_device("169.254.1.108", "3c-ef-8c-00-00-03", 1, closed_port()),
    ])
    .await;
    let service = service_with(Ports {
        dahua: Some(dahua.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    for (address, initialised) in [("192.168.1.108", true), ("169.254.1.108", false)] {
        let found = by_address(&results, address);
        assert!(found.wrong_subnet);
        let plan = service
            .ip_fix_plan(&found.candidate_id, &[])
            .await
            .unwrap_err();
        assert!(plan.0.contains("cannot change their address yet"), "{plan}");
        assert_eq!(
            plan.0.contains("not initialised yet"),
            !initialised,
            "{plan}"
        );
        let start = service
            .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
            .unwrap_err();
        assert!(
            start.0.contains("cannot change their address yet"),
            "{start}"
        );
    }
    // Only searches were ever sent.
    assert_eq!(dahua.count(|d| !is_dahua_search(d)), 0);
}

#[tokio::test]
async fn a_camera_on_the_recorders_network_is_added_not_changed() {
    let camera = fake_hikvision("127.0.0.1", true, true).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, "127.0.0.1");
    let refused = service
        .ip_fix_plan(&found.candidate_id, &[])
        .await
        .unwrap_err();
    assert!(
        refused.0.contains("already on this recorder's network"),
        "{refused}"
    );
}

/// A Xiongmai camera: answers searches with its settings and address
/// changes naming its MAC with `Ret` 100 when the password hash is right,
/// 203 when not.
async fn fake_xiongmai(address: Ipv4Addr, mac: &'static str) -> FakeLink {
    let settings = xiongmai_settings(address, mac);
    fake_link(move |datagram| {
        if is_xiongmai(datagram, xiongmai::SEARCH) {
            return vec![xiongmai::reply_for_test(&settings)];
        }
        let Some((xiongmai::SET_NETWORK, body)) = xiongmai::body_for_test(datagram) else {
            return Vec::new();
        };
        if body["DvrMac"].as_str() != Some(mac) {
            return Vec::new();
        }
        let ret = if body["PassWord"] == xiongmai::sofia_hash(RIGHT) {
            100
        } else {
            203
        };
        let answer = serde_json::json!({"Ret": ret, "SessionID": "0x00000000"});
        vec![xiongmai::message(
            xiongmai::SET_NETWORK_REPLY,
            answer.to_string().as_bytes(),
        )]
    })
    .await
}

#[tokio::test]
async fn a_xiongmai_camera_gets_a_fixed_address_by_its_mac() {
    let mac = "00:12:31:00:00:02";
    let camera = fake_xiongmai(ip("192.168.1.10"), mac).await;
    let service = service_with(Ports {
        xiongmai: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, "192.168.1.10");
    let plan = service
        .ip_fix_plan(&found.candidate_id, &[])
        .await
        .expect("plan");
    assert_eq!(plan.family, "Xiongmai / XMeye / iCSee");
    assert_eq!(
        plan.modes,
        [IpFixMode::Static],
        "no DHCP switch in its protocol"
    );
    assert!(plan.how.contains("34569"));

    let mut dhcp = request(found, RIGHT, IpFixMode::Dhcp);
    dhcp.address = None;
    let refused = service.ip_fix_start(dhcp, &[]).unwrap_err();
    assert!(refused.0.contains("fixed address"), "{refused}");

    let wrong = service
        .ip_fix_start(request(found, "guess", IpFixMode::Static), &[])
        .expect("started");
    assert_eq!(ended(&service, wrong).await.state, IpFixState::Refused);

    let status = service
        .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
        .expect("started");
    let done = ended(&service, status).await;
    assert_eq!(done.state, IpFixState::Succeeded, "{done:?}");
    let changes = camera.received(|d| is_xiongmai(d, xiongmai::SET_NETWORK));
    let (_, body) = xiongmai::body_for_test(changes.last().expect("sent")).expect("message");
    assert_eq!(body["DvrMac"], mac);
    assert_eq!(body["UserName"], "admin");
    assert_eq!(
        body["NetWork.NetCommon"]["HostIP"],
        xiongmai::to_hex(ip("192.168.50.11"))
    );
    assert_eq!(
        body["NetWork.NetCommon"]["GateWay"],
        xiongmai::to_hex(ip("192.168.50.1"))
    );
    assert!(!String::from_utf8_lossy(changes.last().expect("sent")).contains(RIGHT));
}

#[tokio::test]
async fn a_camera_that_never_answers_is_asked_twice_at_most_then_reported() {
    let camera = fake_hikvision(FACTORY, true, false).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY);
    let status = service
        .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
        .expect("started");
    let done = ended(&service, status).await;
    assert_eq!(done.state, IpFixState::Failed, "{done:?}");
    assert!(done.message.contains("did not answer"), "{done:?}");
    assert!(done.message.contains("37020"), "{done:?}");
    // The first send, and one more after half the wait: the budget's two.
    assert_eq!(camera.count(is_update), 2);
}

#[tokio::test]
async fn a_change_can_be_cancelled_and_only_one_runs_at_a_time() {
    let camera = fake_hikvision(FACTORY, true, false).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY);
    let status = service
        .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
        .expect("started");
    let busy = service
        .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
        .unwrap_err();
    assert!(busy.0.contains("being changed"), "{busy}");
    service.ip_fix_cancel(&status.fix_id).expect("cancel");
    let done = ended(&service, status).await;
    assert_eq!(done.state, IpFixState::Cancelled, "{done:?}");
    assert!(done.message.contains("search again"), "{done:?}");
    assert!(service.ip_fix_status("nope").is_err());
    assert!(service.ip_fix_cancel("nope").is_err());
}

#[tokio::test]
async fn no_change_starts_while_a_search_runs() {
    let camera = fake_hikvision(FACTORY, true, true).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY).clone();
    let started = service
        .start(Scope::Cidr("127.0.0.0/24".into()), false)
        .expect("started");
    let refused = service
        .ip_fix_start(request(&found, RIGHT, IpFixMode::Static), &[])
        .unwrap_err();
    assert!(refused.0.contains("search is running"), "{refused}");
    service.cancel(&started.scan_id).expect("cancel");
    let stopped = finished(&service, &started.scan_id, &[]).await;
    assert_eq!(stopped.status, ScanStatus::Cancelled);
}

#[test]
fn a_change_request_never_shows_the_password_in_debug_output() {
    let request = IpFixRequest {
        candidate_id: "c".into(),
        confirm_mac: "bc:ba:c2:01:02:03".into(),
        mode: IpFixMode::Static,
        address: None,
        subnet_mask: None,
        gateway: None,
        credentials: Credentials {
            username: "admin".into(),
            password: "Zx9-never-printed".into(),
            allow_password_text: false,
        },
    };
    let text = format!("{request:?}");
    assert!(text.contains("<redacted>"), "{text}");
    assert!(!text.contains("never-printed"), "{text}");
}

#[tokio::test]
async fn unanswered_copies_count_toward_the_cap_whatever_the_password() {
    let camera = fake_hikvision(FACTORY, true, false).await;
    let service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY);
    for password in ["one", "two"] {
        let status = service
            .ip_fix_start(request(found, password, IpFixMode::Static), &[])
            .expect("started");
        assert_eq!(ended(&service, status).await.state, IpFixState::Failed);
    }
    let capped = service
        .ip_fix_start(request(found, "three", IpFixMode::Static), &[])
        .unwrap_err();
    assert!(capped.0.contains("did not accept"), "{capped}");
    assert_eq!(camera.count(is_update), 3, "two, then the one left");
}

#[tokio::test]
async fn an_address_any_device_uses_is_neither_proposed_nor_given() {
    let camera = fake_hikvision(FACTORY, true, true).await;
    let mut service = service_with(Ports {
        sadp: Some(camera.address),
        ..ports(closed_port())
    });
    // A computer and a printer: no search lists them. More than one batch.
    let used: HashSet<Ipv4Addr> = (11..=30).map(|n| Ipv4Addr::new(192, 168, 50, n)).collect();
    service.address_probe = AddressProbe::Fixed(used);
    let results = searched(&service).await;
    let found = by_address(&results, FACTORY);
    let plan = service
        .ip_fix_plan(&found.candidate_id, &[])
        .await
        .expect("plan");
    assert_eq!(plan.proposed_address, "192.168.50.31");

    // Typed by hand (or taken since): the camera is not asked.
    let status = service
        .ip_fix_start(request(found, RIGHT, IpFixMode::Static), &[])
        .expect("started");
    let done = ended(&service, status).await;
    assert_eq!(done.state, IpFixState::Failed, "{done:?}");
    assert!(
        done.message.contains("already uses 192.168.50.11"),
        "{done:?}"
    );
    assert_eq!(camera.count(is_update), 0, "no password sent");
}
