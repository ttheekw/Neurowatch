use std::sync::atomic::{AtomicUsize, Ordering};

use nw_core::event::EventNotice;

use super::*;
use crate::config::AppConfig;

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

#[test]
fn serials_compare_without_case_or_spaces_and_placeholders_identify_nothing() {
    assert_eq!(
        normalize_serial(" ds-2cd1221 i520190101 ").as_deref(),
        Some("DS-2CD1221I520190101")
    );
    for nothing in [
        "",
        "  ",
        "abc",
        "0000000000",
        "FFFFFFFF",
        "unknown",
        "N/A",
        "123456789",
        "--",
    ] {
        assert_eq!(normalize_serial(nothing), None, "{nothing:?}");
    }
}

fn device(ip: &str, serial: Option<&str>, mac: Option<&str>) -> Device {
    Device {
        ip: ip.parse().unwrap(),
        serial: serial.map(str::to_owned),
        mac: mac.map(str::to_owned),
        device_url: None,
    }
}

fn identity(serial: Option<&str>, mac: Option<&str>) -> Identity {
    Identity::of(&HardwareIdentity {
        serial: serial.map(str::to_owned),
        mac: mac.map(str::to_owned),
        ..HardwareIdentity::default()
    })
    .unwrap()
}

const MAC: &str = "bc:ba:c2:01:02:03";
const OTHER_MAC: &str = "bc:ba:c2:09:09:09";

#[test]
fn an_identity_needs_a_usable_serial_or_mac() {
    let both = identity(Some("sn 0001"), Some("BC-BA-C2-01-02-03"));
    assert_eq!(both.serial.as_deref(), Some("SN0001"));
    assert_eq!(both.mac.as_deref(), Some(MAC));
    for nothing in [
        HardwareIdentity::default(),
        HardwareIdentity {
            manufacturer: Some("ACME".into()),
            model: Some("C1".into()),
            ..HardwareIdentity::default()
        },
        HardwareIdentity {
            serial: Some("0000".into()),
            mac: Some("ff:ff:ff:ff:ff:ff".into()),
            ..HardwareIdentity::default()
        },
    ] {
        assert_eq!(Identity::of(&nothing), None, "{nothing:?}");
    }
}

#[test]
fn a_device_matches_by_serial_or_mac_and_never_against_a_conflict() {
    let both = identity(Some("SN0001"), Some(MAC));
    // Both agree.
    assert_eq!(
        matched_by(
            &both,
            &device("10.0.0.9", Some("sn0001"), Some("BC:BA:C2:01:02:03"))
        ),
        Some(MatchedBy::SerialAndMac)
    );
    // Only one is reported: that one decides.
    assert_eq!(
        matched_by(&both, &device("10.0.0.9", Some("SN0001"), None)),
        Some(MatchedBy::Serial)
    );
    assert_eq!(
        matched_by(&both, &device("10.0.0.9", None, Some(MAC))),
        Some(MatchedBy::Mac)
    );
    // Both known on both sides: one disagreeing rules the device out.
    assert_eq!(
        matched_by(&both, &device("10.0.0.9", Some("SN0001"), Some(OTHER_MAC))),
        None
    );
    assert_eq!(
        matched_by(&both, &device("10.0.0.9", Some("SN0002"), Some(MAC))),
        None
    );
    // A device that tells nothing usable is nobody.
    assert_eq!(matched_by(&both, &device("10.0.0.9", None, None)), None);
    assert_eq!(
        matched_by(
            &both,
            &device("10.0.0.9", Some("unknown"), Some("00:00:00:00:00:00"))
        ),
        None
    );
    // A camera known by MAC only is not matched by a serial (and vice versa).
    let mac_only = identity(None, Some(MAC));
    assert_eq!(
        matched_by(&mac_only, &device("10.0.0.9", Some("SN0001"), None)),
        None
    );
    let serial_only = identity(Some("SN0001"), None);
    assert_eq!(
        matched_by(&serial_only, &device("10.0.0.9", None, Some(MAC))),
        None
    );
}

#[test]
fn exactly_one_device_at_an_allowed_address_must_match() {
    let id = identity(Some("SN0001"), Some(MAC));
    let none: HashSet<Ipv4Addr> = HashSet::new();
    let lone = vec![
        device("10.0.0.5", Some("SN0002"), None),
        device("10.0.0.9", Some("SN0001"), None),
        device("10.0.0.10", None, None),
    ];
    assert_eq!(
        find_unique(&id, &lone, &none),
        Lookup::One(lone[1].clone(), MatchedBy::Serial)
    );
    assert_eq!(find_unique(&id, &[], &none), Lookup::NotFound);
    // Two addresses claim the camera: neither is believed.
    let twins = vec![
        device("10.0.0.9", Some("SN0001"), None),
        device("10.0.0.11", None, Some(MAC)),
    ];
    assert_eq!(find_unique(&id, &twins, &none), Lookup::Ambiguous(2));
    // An address in use by a healthy camera (or the camera's own) is skipped.
    let excluded: HashSet<Ipv4Addr> = ["10.0.0.11".parse().unwrap()].into();
    assert_eq!(
        find_unique(&id, &twins, &excluded),
        Lookup::One(twins[0].clone(), MatchedBy::Serial)
    );
    // The same address reported twice is one device.
    let echoed = vec![
        device("10.0.0.9", Some("SN0001"), None),
        device("10.0.0.9", None, Some(MAC)),
    ];
    assert!(matches!(find_unique(&id, &echoed, &none), Lookup::One(..)));
}

#[test]
fn what_each_method_learned_about_an_address_is_merged() {
    let merged = merge_by_address([
        Device {
            device_url: Some("http://10.0.0.9/onvif/device_service".into()),
            ..device("10.0.0.9", Some("SN0001"), None)
        },
        device("10.0.0.9", Some("SN-OTHER"), Some(MAC)),
        device("10.0.0.10", None, Some(OTHER_MAC)),
    ]);
    assert_eq!(merged.len(), 2);
    assert_eq!(
        merged[0].serial.as_deref(),
        Some("SN0001"),
        "first report kept"
    );
    assert_eq!(merged[0].mac.as_deref(), Some(MAC));
    assert!(merged[0].device_url.is_some());
    assert_eq!(merged[1].mac.as_deref(), Some(OTHER_MAC));
}

#[test]
fn a_hardware_identity_from_a_client_is_cleaned_or_dropped() {
    let cleaned = cleaned_hardware(HardwareIdentity {
        mac: Some("BC-BA-C2-01-02-03".into()),
        serial: Some("  SN0001\n".into()),
        manufacturer: Some(" ACME ".into()),
        model: Some(String::new()),
    })
    .unwrap();
    assert_eq!(cleaned.mac.as_deref(), Some(MAC));
    assert_eq!(cleaned.serial.as_deref(), Some("SN0001"));
    assert_eq!(cleaned.manufacturer.as_deref(), Some("ACME"));
    assert_eq!(cleaned.model, None);
    assert_eq!(
        cleaned_hardware(HardwareIdentity {
            mac: Some("nonsense".into()),
            serial: Some("0".into()),
            model: Some("C1".into()),
            ..HardwareIdentity::default()
        }),
        None
    );
}

#[test]
fn only_plain_rtsp_urls_are_checked_with_a_describe() {
    assert_eq!(
        plain_rtsp("rtsp://u:p@10.0.0.9:8554/Streaming/Channels/101?x=1"),
        Some((8554, "/Streaming/Channels/101?x=1".to_owned()))
    );
    assert_eq!(plain_rtsp("rtsp://10.0.0.9"), Some((554, "/".to_owned())));
    assert_eq!(
        plain_rtsp("RTSP://10.0.0.9?x"),
        Some((554, "/?x".to_owned()))
    );
    assert_eq!(plain_rtsp("rtsps://10.0.0.9/a"), None);
    assert_eq!(plain_rtsp("http://10.0.0.9/a"), None);
    assert_eq!(plain_rtsp("rtsp://10.0.0.9:port/a"), None);
}

#[test]
fn camera_states_split_into_online_unreachable_and_in_between() {
    for online in ["streaming", "recording_ready"] {
        assert!(is_online(online) && !is_unreachable(online));
    }
    for unreachable in [
        "offline",
        crate::pipeline::supervisor::UNAUTHORIZED,
        crate::pipeline::supervisor::CERTIFICATE_CHANGED,
    ] {
        assert!(is_unreachable(unreachable) && !is_online(unreachable));
    }
    for between in ["connecting", "reconnecting", ""] {
        assert!(!is_online(between) && !is_unreachable(between));
    }
}

#[test]
fn addresses_of_streaming_cameras_are_excluded() {
    let mut live = CameraConfig::new("Live", "rtsp://10.0.0.5/a");
    live.id = "live".into();
    live.sub_url = Some("rtsp://10.0.0.6/b".into());
    let mut down = CameraConfig::new("Down", "rtsp://10.0.0.7/a");
    down.id = "down".into();
    let states: HashMap<CameraId, String> = [
        ("live".to_owned(), "streaming".to_owned()),
        ("down".to_owned(), "offline".to_owned()),
    ]
    .into();
    let excluded = excluded_addresses(&[live, down], &states);
    let expected: HashSet<Ipv4Addr> =
        ["10.0.0.5".parse().unwrap(), "10.0.0.6".parse().unwrap()].into();
    assert_eq!(excluded, expected);
}

// ---------------------------------------------------------------------------
// The service, with a stand-in network
// ---------------------------------------------------------------------------

struct FakeLan {
    devices: Mutex<Vec<Device>>,
    verification: Mutex<Verification>,
    sweeps: AtomicUsize,
    checks: Mutex<Vec<Check>>,
}

impl FakeLan {
    fn new(devices: Vec<Device>) -> Arc<Self> {
        Arc::new(Self {
            devices: Mutex::new(devices),
            verification: Mutex::new(Verification::Accepted { serial: None }),
            sweeps: AtomicUsize::new(0),
            checks: Mutex::new(Vec::new()),
        })
    }

    fn answer(&self, verification: Verification) {
        *self.verification.lock().unwrap() = verification;
    }

    fn sweeps(&self) -> usize {
        self.sweeps.load(Ordering::SeqCst)
    }

    fn checks(&self) -> Vec<Check> {
        self.checks.lock().unwrap().clone()
    }
}

#[async_trait]
impl Lan for FakeLan {
    async fn sweep(&self) -> Vec<Device> {
        self.sweeps.fetch_add(1, Ordering::SeqCst);
        self.devices.lock().unwrap().clone()
    }

    async fn verify(&self, check: &Check) -> Verification {
        self.checks.lock().unwrap().push(check.clone());
        self.verification.lock().unwrap().clone()
    }
}

const OLD: &str = "192.0.2.10";
const NEW: &str = "192.0.2.77";

fn gate(auto_follow: bool) -> CameraConfig {
    let mut camera = CameraConfig::new(
        "Gate",
        format!("rtsp://admin:pw@{OLD}:554/Streaming/Channels/101"),
    );
    camera.id = "cam-gate".into();
    camera.sub_url = Some(format!("rtsp://admin:pw@{OLD}:554/Streaming/Channels/102"));
    camera.onvif = Some(nw_core::camera::OnvifEndpoint {
        device_url: format!("http://{OLD}/onvif/device_service"),
        events_url: None,
        ptz_url: None,
        allow_password_text: false,
    });
    camera.hardware = Some(HardwareIdentity {
        serial: Some("SN0001".into()),
        mac: Some(MAC.into()),
        ..HardwareIdentity::default()
    });
    camera.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.2, 0.2)];
    camera.auto_follow_ip = auto_follow;
    camera
}

struct Rig {
    state: Arc<RwLock<AppState>>,
    lan: Arc<FakeLan>,
    path: std::path::PathBuf,
    events: tokio::sync::broadcast::Receiver<EventNotice>,
}

impl Rig {
    async fn new(cameras: Vec<(CameraConfig, &str)>, devices: Vec<Device>) -> Self {
        let _ = gstreamer::init();
        let mut config = AppConfig::default();
        config.cameras = cameras.iter().map(|(camera, _)| camera.clone()).collect();
        let path =
            std::env::temp_dir().join(format!("nw-recovery-{}/config.json", uuid::Uuid::new_v4()));
        let lan = FakeLan::new(devices);
        let mut st = AppState::with_database(
            config,
            path.clone(),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        );
        st.relocation = Arc::new(CameraRecovery::with_lan(lan.clone()));
        for (camera, state) in &cameras {
            st.pretend_camera_state(&camera.id, state);
        }
        let events = st.events.subscribe();
        Self {
            state: Arc::new(RwLock::new(st)),
            lan,
            path,
            events,
        }
    }

    async fn recovery(&self) -> Arc<CameraRecovery> {
        Arc::clone(&self.state.read().await.relocation)
    }

    async fn camera(&self, id: &str) -> CameraConfig {
        self.state
            .read()
            .await
            .config
            .cameras
            .iter()
            .find(|c| c.id == id)
            .cloned()
            .unwrap()
    }

    async fn set_state(&self, id: &str, state: &str) {
        self.state.write().await.pretend_camera_state(id, state);
    }

    /// The camera-moved events so far: their details.
    fn moved_events(&mut self) -> Vec<String> {
        let mut details = Vec::new();
        while let Ok(notice) = self.events.try_recv() {
            if notice.event.kind == EventKind::CameraMoved
                && notice.phase == nw_core::event::EventPhase::Start
            {
                details.push(notice.event.detail.unwrap_or_default());
            }
        }
        details
    }

    async fn finish(self) {
        self.state.write().await.stop_all();
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn found_device() -> Device {
    Device {
        device_url: Some(format!("http://{NEW}:8080/onvif/device_service")),
        ..device(NEW, Some("SN0001"), Some(MAC))
    }
}

#[tokio::test]
async fn a_found_camera_is_suggested_and_moved_when_an_administrator_confirms() {
    let mut rig = Rig::new(vec![(gate(false), "offline")], vec![found_device()]).await;
    let recovery = rig.recovery().await;
    let before = rig.camera("cam-gate").await;

    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::Found);
    assert_eq!(result.new_ip.as_deref(), Some(NEW));
    assert_eq!(result.matched_by, Some(MatchedBy::SerialAndMac));
    assert_eq!(
        result.message,
        format!("Camera 'Gate' moved to {NEW}. Update address?")
    );
    // Checked once, at the new address, with the camera's login.
    let checks = rig.lan.checks();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].ip.to_string(), NEW);
    assert_eq!(
        checks[0].stream_url,
        format!("rtsp://admin:pw@{NEW}:554/Streaming/Channels/101")
    );
    assert_eq!(
        checks[0].device_url.as_deref(),
        Some(format!("http://{NEW}:8080/onvif/device_service").as_str())
    );
    assert_eq!(checks[0].credentials.as_ref().unwrap().username, "admin");
    // Suggested only: nothing changed yet.
    assert_eq!(rig.camera("cam-gate").await, before);
    let list = recovery.list();
    assert_eq!(list.pending.len(), 1);
    let pending = &list.pending[0];
    assert_eq!(
        (pending.camera_id.as_str(), pending.camera_name.as_str()),
        ("cam-gate", "Gate")
    );
    assert_eq!(
        (pending.old_ip.as_str(), pending.new_ip.as_str()),
        (OLD, NEW)
    );
    assert_eq!(pending.matched_by, MatchedBy::SerialAndMac);
    assert!(pending.detected_at > 0);
    assert_eq!(list.revision, 0);
    let suggested = rig.moved_events();
    assert_eq!(suggested.len(), 1);
    assert!(
        suggested[0].contains("waiting for confirmation"),
        "{suggested:?}"
    );

    let applied = recovery
        .apply(&rig.state, None, "cam-gate", NEW.parse().unwrap())
        .await
        .unwrap();
    assert!(!applied.automatic);
    let after = rig.camera("cam-gate").await;
    assert_eq!(after.id, before.id, "the same camera id keeps its history");
    assert_eq!(
        after.url,
        format!("rtsp://admin:pw@{NEW}:554/Streaming/Channels/101")
    );
    assert_eq!(
        after.sub_url.as_deref(),
        Some(format!("rtsp://admin:pw@{NEW}:554/Streaming/Channels/102").as_str())
    );
    assert_eq!(
        after.onvif.as_ref().unwrap().device_url,
        format!("http://{NEW}/onvif/device_service")
    );
    assert_eq!(after.privacy_masks, before.privacy_masks);
    assert_eq!(after.hardware, before.hardware);
    // Saved to disk.
    let saved: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&rig.path).unwrap()).unwrap();
    assert_eq!(saved.cameras[0].url, after.url);
    let list = recovery.list();
    assert!(list.pending.is_empty());
    assert_eq!(list.revision, 1);
    assert_eq!(list.moved.len(), 1);
    assert_eq!(
        rig.moved_events(),
        vec![format!("Camera 'Gate' moved from {OLD} to {NEW}")]
    );
    // Only once: the suggestion is gone.
    assert!(recovery
        .apply(&rig.state, None, "cam-gate", NEW.parse().unwrap())
        .await
        .is_err());
    rig.finish().await;
}

#[tokio::test]
async fn a_camera_that_follows_its_address_moves_by_itself_after_the_grace_period() {
    let mut rig = Rig::new(vec![(gate(true), "offline")], vec![found_device()]).await;
    let recovery = rig.recovery().await;
    let start = Instant::now();
    // Just gone: its own reconnects get their chance first.
    recovery.tick(&rig.state, None, start).await;
    recovery
        .tick(&rig.state, None, start + Duration::from_secs(30))
        .await;
    assert_eq!(rig.lan.sweeps(), 0);
    recovery.tick(&rig.state, None, start + OFFLINE_GRACE).await;
    assert_eq!(rig.lan.sweeps(), 1);
    let camera = rig.camera("cam-gate").await;
    assert_eq!(
        camera.url,
        format!("rtsp://admin:pw@{NEW}:554/Streaming/Channels/101")
    );
    let list = recovery.list();
    assert!(list.pending.is_empty());
    assert_eq!(list.revision, 1);
    assert!(list.moved[0].automatic);
    assert_eq!(
        rig.moved_events(),
        vec![format!(
            "Camera 'Gate' moved to {NEW} (updated automatically)"
        )]
    );
    rig.finish().await;
}

#[tokio::test]
async fn searches_are_coalesced_rate_limited_and_never_for_healthy_cameras() {
    let mut second = gate(false);
    second.id = "cam-yard".into();
    second.name = "Yard".into();
    second.url = "rtsp://192.0.2.11/live".into();
    second.sub_url = None;
    second.onvif = None;
    second.hardware = Some(HardwareIdentity {
        mac: Some(OTHER_MAC.into()),
        ..HardwareIdentity::default()
    });
    let mut healthy = gate(false);
    healthy.id = "cam-door".into();
    healthy.url = "rtsp://192.0.2.12/live".into();
    healthy.sub_url = None;
    let rig = Rig::new(
        vec![
            (gate(false), "offline"),
            (second, "unauthorized"),
            (healthy, "streaming"),
        ],
        vec![],
    )
    .await;
    let recovery = rig.recovery().await;
    let start = Instant::now();
    recovery.tick(&rig.state, None, start).await;
    recovery.tick(&rig.state, None, start + OFFLINE_GRACE).await;
    // Both offline cameras, one search.
    assert_eq!(rig.lan.sweeps(), 1);
    // Not again within the cooldowns.
    recovery
        .tick(
            &rig.state,
            None,
            start + OFFLINE_GRACE + Duration::from_secs(60),
        )
        .await;
    assert_eq!(rig.lan.sweeps(), 1);
    recovery
        .tick(&rig.state, None, start + OFFLINE_GRACE + CAMERA_COOLDOWN)
        .await;
    assert_eq!(rig.lan.sweeps(), 2);
    // The healthy camera was never searched for, nor its connection touched.
    assert!(!recovery.lock().searched_at.contains_key("cam-door"));
    assert!(rig.lan.checks().is_empty());
    // A camera back online is no longer looked for.
    rig.set_state("cam-gate", "streaming").await;
    rig.set_state("cam-yard", "streaming").await;
    recovery
        .tick(
            &rig.state,
            None,
            start + OFFLINE_GRACE + CAMERA_COOLDOWN * 3,
        )
        .await;
    assert_eq!(rig.lan.sweeps(), 2);
    assert!(recovery.lock().offline_since.is_empty());
    rig.finish().await;
}

#[tokio::test]
async fn without_an_identity_nothing_is_searched() {
    let mut anonymous = gate(false);
    anonymous.hardware = Some(HardwareIdentity {
        model: Some("C1".into()),
        manufacturer: Some("ACME".into()),
        ..HardwareIdentity::default()
    });
    let rig = Rig::new(vec![(anonymous, "offline")], vec![found_device()]).await;
    let recovery = rig.recovery().await;
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::NoIdentity);
    assert_eq!(rig.lan.sweeps(), 0, "no traffic");
    let start = Instant::now();
    recovery.tick(&rig.state, None, start).await;
    recovery
        .tick(&rig.state, None, start + OFFLINE_GRACE * 10)
        .await;
    assert_eq!(rig.lan.sweeps(), 0);
    rig.finish().await;
}

#[tokio::test]
async fn none_or_several_matches_fail_closed() {
    let rig = Rig::new(vec![(gate(true), "offline")], vec![]).await;
    let recovery = rig.recovery().await;
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::NotFound);
    *rig.lan.devices.lock().unwrap() = vec![
        device(NEW, Some("SN0001"), None),
        device("192.0.2.78", None, Some(MAC)),
    ];
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::Ambiguous);
    assert!(result.new_ip.is_none());
    // A device matching by model only is not the camera.
    *rig.lan.devices.lock().unwrap() = vec![device(NEW, None, None)];
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::NotFound);
    assert!(rig.lan.checks().is_empty(), "nothing was signed in to");
    assert!(recovery.list().pending.is_empty());
    assert!(rig.camera("cam-gate").await.url.contains(OLD));
    rig.finish().await;
}

#[tokio::test]
async fn an_address_a_healthy_camera_uses_is_never_suggested() {
    let mut door = gate(false);
    door.id = "cam-door".into();
    door.url = format!("rtsp://{NEW}/live");
    door.sub_url = None;
    door.hardware = None;
    let rig = Rig::new(
        vec![(gate(false), "offline"), (door, "streaming")],
        vec![found_device()],
    )
    .await;
    let result = rig
        .recovery()
        .await
        .find(&rig.state, None, "cam-gate")
        .await
        .unwrap();
    assert_eq!(result.status, FindStatus::NotFound);
    rig.finish().await;
}

#[tokio::test]
async fn a_refused_login_is_sent_once_and_never_retried() {
    let rig = Rig::new(vec![(gate(true), "offline")], vec![found_device()]).await;
    rig.lan.answer(Verification::Refused);
    let recovery = rig.recovery().await;
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::AuthRefused);
    assert_eq!(rig.lan.checks().len(), 1);
    // Asked again by hand: the refusal is remembered, nothing is sent.
    let again = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(again.status, FindStatus::AuthRefused);
    assert_eq!(rig.lan.checks().len(), 1);
    // Nor by the automatic search.
    let start = Instant::now();
    recovery.tick(&rig.state, None, start).await;
    recovery
        .tick(&rig.state, None, start + OFFLINE_GRACE + CAMERA_COOLDOWN)
        .await;
    assert_eq!(rig.lan.checks().len(), 1);
    assert!(rig.camera("cam-gate").await.url.contains(OLD), "not moved");
    // A new login is a new question (once).
    rig.state.write().await.config.cameras[0].username = Some("operator".into());
    recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(rig.lan.checks().len(), 2);
    rig.finish().await;
}

#[tokio::test]
async fn an_unconfirmed_or_contradicting_match_changes_nothing() {
    let rig = Rig::new(vec![(gate(true), "offline")], vec![found_device()]).await;
    let recovery = rig.recovery().await;
    rig.lan.answer(Verification::Inconclusive);
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::Unverified);
    assert_eq!(result.new_ip.as_deref(), Some(NEW));
    // Signed in, but says it is another camera.
    rig.lan.answer(Verification::Accepted {
        serial: Some("SN9999".into()),
    });
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::Unverified);
    assert!(recovery.list().pending.is_empty());
    assert!(rig.camera("cam-gate").await.url.contains(OLD));
    // The same serial is fine.
    rig.lan.answer(Verification::Accepted {
        serial: Some("sn 0001".into()),
    });
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::Updated);
    assert!(rig.camera("cam-gate").await.url.contains(NEW));
    rig.finish().await;
}

#[tokio::test]
async fn a_dismissed_address_is_not_suggested_again_automatically() {
    let rig = Rig::new(vec![(gate(false), "offline")], vec![found_device()]).await;
    let recovery = rig.recovery().await;
    recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(recovery.list().pending.len(), 1);
    // A suggestion waiting is not checked again.
    recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(rig.lan.checks().len(), 1);
    recovery.dismiss("cam-gate", NEW.parse().unwrap());
    assert!(recovery.list().pending.is_empty());
    let start = Instant::now();
    recovery.tick(&rig.state, None, start).await;
    recovery
        .tick(&rig.state, None, start + OFFLINE_GRACE + CAMERA_COOLDOWN)
        .await;
    assert_eq!(rig.lan.sweeps(), 3, "searched, but…");
    assert!(recovery.list().pending.is_empty(), "…not suggested again");
    // An administrator searching by hand sees it again.
    let result = recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(result.status, FindStatus::Found);
    assert_eq!(recovery.list().pending.len(), 1);
    rig.finish().await;
}

#[tokio::test]
async fn a_suggestion_goes_away_when_the_camera_is_back_or_changed() {
    let rig = Rig::new(vec![(gate(false), "offline")], vec![found_device()]).await;
    let recovery = rig.recovery().await;
    recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    rig.set_state("cam-gate", "streaming").await;
    recovery.tick(&rig.state, None, Instant::now()).await;
    assert!(
        recovery.list().pending.is_empty(),
        "back at its saved address"
    );

    rig.set_state("cam-gate", "offline").await;
    recovery.find(&rig.state, None, "cam-gate").await.unwrap();
    assert_eq!(recovery.list().pending.len(), 1);
    // Edited to another address meanwhile: the suggestion no longer applies.
    rig.state.write().await.config.cameras[0].url = "rtsp://192.0.2.50/live".into();
    let refused = recovery
        .apply(&rig.state, None, "cam-gate", NEW.parse().unwrap())
        .await;
    assert!(refused.unwrap_err().contains("no longer uses"));
    assert!(recovery.list().pending.is_empty());
    assert_eq!(rig.camera("cam-gate").await.url, "rtsp://192.0.2.50/live");
    rig.finish().await;
}

#[tokio::test]
async fn only_offline_network_cameras_can_be_searched_for_by_hand() {
    let mut usb = gate(false);
    usb.id = "cam-usb".into();
    usb.url = "/dev/video0".into();
    let rig = Rig::new(
        vec![(gate(false), "streaming"), (usb, "offline")],
        vec![found_device()],
    )
    .await;
    let recovery = rig.recovery().await;
    let online = recovery
        .find(&rig.state, None, "cam-gate")
        .await
        .unwrap_err();
    assert!(online.contains("online"), "{online}");
    let usb = recovery
        .find(&rig.state, None, "cam-usb")
        .await
        .unwrap_err();
    assert!(usb.contains("network cameras"), "{usb}");
    assert!(recovery.find(&rig.state, None, "nope").await.is_err());
    assert_eq!(rig.lan.sweeps(), 0);
    rig.finish().await;
}

#[tokio::test]
async fn the_background_search_stops_at_shutdown() {
    let rig = Rig::new(vec![(gate(false), "offline")], vec![]).await;
    let (shutdown, receiver) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(run(Arc::clone(&rig.state), None, receiver));
    tokio::time::sleep(Duration::from_millis(50)).await;
    shutdown.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("stops promptly")
        .unwrap();
    rig.finish().await;
}

// ---------------------------------------------------------------------------
// The real check, against loopback stand-ins
// ---------------------------------------------------------------------------

/// A loopback server answering each request with `reply(request)`; counts
/// requests carrying credentials as `signed`.
async fn responder(
    reply: impl Fn(&str) -> String + Send + Sync + 'static,
    signed: Arc<AtomicUsize>,
    marker: &'static str,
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
            let signed = Arc::clone(&signed);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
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
                    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
                    let length = head
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:").map(str::to_owned))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buffer.len() < end + 4 + length {
                        continue;
                    }
                    let request = String::from_utf8_lossy(&buffer[..end + 4 + length]).to_string();
                    buffer.drain(..end + 4 + length);
                    if request.contains(marker) {
                        signed.fetch_add(1, Ordering::SeqCst);
                    }
                    if stream.write_all(reply(&request).as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, task)
}

fn cseq(request: &str) -> String {
    request
        .lines()
        .find_map(|l| l.strip_prefix("CSeq:"))
        .unwrap_or(" 1")
        .trim()
        .to_owned()
}

fn credentials() -> Credentials {
    Credentials {
        username: "admin".into(),
        password: "wrong".into(),
        allow_password_text: false,
    }
}

#[tokio::test]
async fn a_camera_refusing_the_login_over_rtsp_is_sent_the_password_once() {
    let signed = Arc::new(AtomicUsize::new(0));
    let (port, server) = responder(
        |request| {
            format!(
                "RTSP/1.0 401 Unauthorized\r\nCSeq: {}\r\nWWW-Authenticate: Digest realm=\"cam\", nonce=\"n{}\"\r\nContent-Length: 0\r\n\r\n",
                cseq(request),
                cseq(request)
            )
        },
        Arc::clone(&signed),
        "Authorization:",
    )
    .await;
    let check = Check {
        ip: Ipv4Addr::LOCALHOST,
        stream_url: format!("rtsp://admin:wrong@127.0.0.1:{port}/live"),
        device_url: None,
        credentials: Some(credentials()),
    };
    assert_eq!(RealLan.verify(&check).await, Verification::Refused);
    assert_eq!(
        signed.load(Ordering::SeqCst),
        1,
        "one sign-in, never retried"
    );
    server.abort();
}

#[tokio::test]
async fn a_camera_accepting_the_login_over_rtsp_is_confirmed() {
    let signed = Arc::new(AtomicUsize::new(0));
    let (port, server) = responder(
        |request| {
            if request.contains("Authorization:") {
                let sdp = "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n";
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                    cseq(request),
                    sdp.len()
                )
            } else {
                format!(
                    "RTSP/1.0 401 Unauthorized\r\nCSeq: {}\r\nWWW-Authenticate: Digest realm=\"cam\", nonce=\"abc\"\r\nContent-Length: 0\r\n\r\n",
                    cseq(request)
                )
            }
        },
        Arc::clone(&signed),
        "Authorization:",
    )
    .await;
    let check = Check {
        ip: Ipv4Addr::LOCALHOST,
        stream_url: format!("rtsp://127.0.0.1:{port}/live"),
        device_url: None,
        credentials: Some(credentials()),
    };
    assert_eq!(
        RealLan.verify(&check).await,
        Verification::Accepted { serial: None }
    );
    assert_eq!(signed.load(Ordering::SeqCst), 1);
    server.abort();
}

fn http(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn a_camera_refusing_the_login_over_onvif_is_sent_the_password_once() {
    let signed = Arc::new(AtomicUsize::new(0));
    let (port, server) = responder(
        |_| http("401 Unauthorized", ""),
        Arc::clone(&signed),
        "UsernameToken",
    )
    .await;
    let check = Check {
        ip: Ipv4Addr::LOCALHOST,
        // Not plain RTSP: only ONVIF can check it.
        stream_url: "rtsps://127.0.0.1:1/live".into(),
        device_url: Some(format!("http://127.0.0.1:{port}/onvif/device_service")),
        credentials: Some(credentials()),
    };
    assert_eq!(RealLan.verify(&check).await, Verification::Refused);
    assert_eq!(
        signed.load(Ordering::SeqCst),
        1,
        "one sign-in, never retried"
    );
    server.abort();
}

#[tokio::test]
async fn a_camera_accepting_the_login_over_onvif_gives_its_serial() {
    let signed = Arc::new(AtomicUsize::new(0));
    let (port, server) = responder(
        |request| {
            if request.contains("UsernameToken") {
                http(
                    "200 OK",
                    "<Envelope><Body><GetDeviceInformationResponse><SerialNumber>SN0001</SerialNumber></GetDeviceInformationResponse></Body></Envelope>",
                )
            } else {
                http("401 Unauthorized", "")
            }
        },
        Arc::clone(&signed),
        "UsernameToken",
    )
    .await;
    let check = Check {
        ip: Ipv4Addr::LOCALHOST,
        stream_url: "rtsps://127.0.0.1:1/live".into(),
        device_url: Some(format!("http://127.0.0.1:{port}/onvif/device_service")),
        credentials: Some(credentials()),
    };
    assert_eq!(
        RealLan.verify(&check).await,
        Verification::Accepted {
            serial: Some("SN0001".into())
        }
    );
    assert_eq!(signed.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn without_a_login_an_answering_port_confirms_and_silence_does_not() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let mut check = Check {
        ip: Ipv4Addr::LOCALHOST,
        stream_url: format!("rtsp://127.0.0.1:{port}/live"),
        device_url: None,
        credentials: None,
    };
    assert_eq!(
        RealLan.verify(&check).await,
        Verification::Accepted { serial: None }
    );
    server.abort();
    // Nothing listens there any more.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    check.stream_url = format!(
        "rtsp://127.0.0.1:{}/live",
        closed.local_addr().unwrap().port()
    );
    drop(closed);
    assert_eq!(RealLan.verify(&check).await, Verification::Inconclusive);
}

/// Two cameras whose router gave each the other's address both keep
/// streaming, so nothing looks wrong but the names. Saving what was learned
/// would tie each name to the other's camera for good.
#[tokio::test]
async fn cameras_that_exchanged_addresses_keep_their_identities_and_are_told_once() {
    const YARD: &str = "192.0.2.11";
    let hardware = |mac: &str| crate::camera_identity::CameraHardware {
        mac: Some(mac.into()),
        ..Default::default()
    };
    let saved = |mac: &str| {
        Some(HardwareIdentity {
            mac: Some(mac.into()),
            ..HardwareIdentity::default()
        })
    };
    let mut door = gate(false);
    door.hardware = saved(MAC);
    let mut yard = gate(false);
    yard.id = "cam-yard".into();
    yard.name = "Yard".into();
    yard.url = format!("rtsp://{YARD}/live");
    yard.sub_url = None;
    yard.onvif = None;
    yard.hardware = saved(OTHER_MAC);
    let mut rig = Rig::new(vec![(door, "streaming"), (yard, "streaming")], vec![]).await;
    let identities = Arc::clone(&rig.state.read().await.identities);
    identities.set_at("cam-gate", OLD, hardware(OTHER_MAC));
    identities.set_at("cam-yard", YARD, hardware(MAC));

    for _ in 0..3 {
        crate::camera_identity::save_learned(&rig.state, &identities).await;
    }
    assert_eq!(rig.camera("cam-gate").await.hardware, saved(MAC));
    assert_eq!(rig.camera("cam-yard").await.hardware, saved(OTHER_MAC));
    assert!(identities.is_exchanged("cam-gate") && identities.is_exchanged("cam-yard"));
    let told = rig.moved_events();
    assert_eq!(told.len(), 2, "once for each: {told:?}");
    assert!(told[0].contains("'Gate' now shows the camera saved as 'Yard'"));

    // Accepted as they are (a rename clears one): both are learned anew.
    rig.state.write().await.config.cameras[0].hardware = None;
    crate::camera_identity::save_learned(&rig.state, &identities).await;
    crate::camera_identity::save_learned(&rig.state, &identities).await;
    assert_eq!(rig.camera("cam-gate").await.hardware, saved(OTHER_MAC));
    assert_eq!(rig.camera("cam-yard").await.hardware, saved(MAC));
    assert!(!identities.is_exchanged("cam-gate") && !identities.is_exchanged("cam-yard"));
    assert!(rig.moved_events().is_empty());
    rig.finish().await;
}
