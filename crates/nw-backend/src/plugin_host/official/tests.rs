//! Enable and the list against fake signed plugins on Unix sockets. Where
//! the program came from and the service manager are stood in for (a test
//! cannot be a root-owned package), except in the stand-in program test,
//! which reads this very test program.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)] // test code
use super::adopt::{self, Found};
use super::catalogue::{Os, Platform};
use super::jobs::{JobView, Jobs, Outcome, Step};
use super::start::{Services, UnitKind};
use super::*;
use crate::config::AppConfig;
use crate::pipeline::hwaccel::HwAccelKind;
use crate::plugin_host::provenance::{InstallSource, LinuxPlaces, WindowsPlaces};
use crate::plugin_host::{legacy_motion, PluginServer, ServerStatus};
use nw_analytics_protocol::{
    frame::{read_frame, write_frame, Frame},
    messages::Manifest,
    rpc::Message,
};
use nw_analytics_sdk::identity::{sign_manifest, SigningKey};
use serde_json::{json, Value};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// One at a time: each adds a plugin through `plugins.add`'s checks, whose
/// shared inspection slots are few.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const KEY: u8 = 5;
const OTHER_KEY: u8 = 9;
const MOTION_PERMISSIONS: [&str; 5] = ["video", "events", "overlays", "decoded_frames", "web_ui"];

fn key_of(seed: u8) -> String {
    nw_analytics_sdk::identity::public_key(&SigningKey::from_bytes(&[seed; 32]))
}

fn manifest(id: &str, version: &str, permissions: &[&str]) -> Value {
    json!({
        "id": id, "name": "Plugin", "vendor": "NeuroWatch", "version": version,
        "protocol": 1, "permissions": permissions,
        "media": {"video": {"stream": "sub", "codecs": ["h264"]}},
        "event_kinds": [{"id": "motion", "label": "Motion"}]
    })
}

fn motion() -> Value {
    manifest("nw.motion", "0.3.2", &MOTION_PERMISSIONS)
}

fn detect() -> Value {
    manifest(
        "nw.detect",
        "0.2.2",
        &["video", "events", "overlays", "decoded_frames"],
    )
}

fn signed(manifest: &Value, seed: u8, challenge: &str) -> Manifest {
    let mut signed: Manifest = serde_json::from_value(manifest.clone()).unwrap();
    sign_manifest(
        &mut signed,
        &SigningKey::from_bytes(&[seed; 32]),
        challenge,
        "",
    )
    .unwrap();
    signed
}

/// A plugin answering every hello on its socket with its manifest, signed
/// by its key, until dropped.
struct FakePlugin {
    stop: Arc<AtomicBool>,
    hellos: Arc<AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
    path: PathBuf,
}

impl FakePlugin {
    fn serve(address: &str, manifest: Value, seed: u8) -> Self {
        let path = PathBuf::from(address.strip_prefix("unix:").unwrap());
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let hellos = Arc::new(AtomicUsize::new(0));
        let thread = {
            let stop = Arc::clone(&stop);
            let hellos = Arc::clone(&hellos);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            let manifest = manifest.clone();
                            let hellos = Arc::clone(&hellos);
                            std::thread::spawn(move || answer(conn, &manifest, seed, &hellos));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            stop,
            hellos,
            thread: Some(thread),
            path,
        }
    }

    fn hellos(&self) -> usize {
        self.hellos.load(Ordering::Acquire)
    }
}

impl Drop for FakePlugin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn answer(mut conn: UnixStream, manifest: &Value, seed: u8, hellos: &AtomicUsize) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(Frame::Message(value)) = read_frame(&mut conn) else {
        return;
    };
    let Ok(Message::Request { id, method, params }) = Message::from_value(value) else {
        return;
    };
    assert_eq!(method, "hello");
    assert!(
        params.get("locality").is_none_or(Value::is_null),
        "a check offers no locality"
    );
    let reply = signed(manifest, seed, params["challenge"].as_str().unwrap());
    hellos.fetch_add(1, Ordering::AcqRel);
    let _ = write_frame(
        &mut conn,
        &Frame::Message(
            Message::reply(id, Ok::<_, nw_analytics_protocol::rpc::RpcError>(reply)).to_value(),
        ),
    );
    // Nothing more may come: a check never attaches or authorizes.
    assert!(read_frame(&mut conn).is_err(), "only a hello is sent");
}

/// Says where every program came from.
struct Says(Provenance);

impl Witness for Says {
    fn provenance(&self, _: &Result<PeerProcess, String>, _: &str) -> Provenance {
        self.0.clone()
    }
}

fn package(plugin: OfficialPlugin) -> Arc<dyn Witness> {
    Arc::new(Says(Provenance::Official {
        plugin,
        source: InstallSource::LinuxPackage,
    }))
}

/// A service manager that starts a fake plugin.
struct FakeServices {
    user: bool,
    unit: UnitKind,
    started: Mutex<Vec<String>>,
    launched: Mutex<Vec<PathBuf>>,
    on_start: Mutex<Option<Box<dyn FnOnce() -> FakePlugin + Send>>>,
    running: Mutex<Vec<FakePlugin>>,
}

impl FakeServices {
    fn new(user: bool, unit: UnitKind) -> Self {
        Self {
            user,
            unit,
            started: Mutex::default(),
            launched: Mutex::default(),
            on_start: Mutex::default(),
            running: Mutex::default(),
        }
    }

    fn starting(self, plugin: impl FnOnce() -> FakePlugin + Send + 'static) -> Self {
        *self.on_start.lock().unwrap() = Some(Box::new(plugin));
        self
    }

    fn bring_up(&self) {
        if let Some(start) = self.on_start.lock().unwrap().take() {
            self.running.lock().unwrap().push(start());
        }
    }
}

impl Services for FakeServices {
    fn user_services(&self) -> bool {
        self.user
    }
    fn unit(&self, _: &str) -> UnitKind {
        self.unit
    }
    fn start_user_unit(&self, unit: &str) -> Result<(), String> {
        self.started.lock().unwrap().push(unit.to_owned());
        self.bring_up();
        Ok(())
    }
    fn launch(&self, program: &Path) -> Result<(), String> {
        self.launched.lock().unwrap().push(program.to_owned());
        self.bring_up();
        Ok(())
    }
}

/// A temporary folder: sockets, the package root and the configuration.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("nw-off-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn config(&self) -> PathBuf {
        self.0.join("config.json")
    }

    /// The Linux package's program, as `start::installed` looks for it.
    fn install_package(&self, plugin: OfficialPlugin) {
        let bin = self.0.join("root/opt").join(plugin.binary()).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join(plugin.binary()), b"").unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn host(dir: &Dir, witness: Arc<dyn Witness>, services: Arc<dyn Services>) -> Host {
    Host {
        platform: Platform {
            os: Os::Linux,
            arch: "x86_64".into(),
        },
        places: InstallPlaces::Linux(LinuxPlaces {
            managed_root: None,
            package_root: dir.0.join("root"),
            trusted_owner: 0,
        }),
        addresses: Addresses {
            motion: format!("unix:{}", dir.0.join("m.sock").display()),
            detect: format!("unix:{}", dir.0.join("d.sock").display()),
        },
        witness,
        services,
        timing: Timing {
            probe: Duration::from_secs(2),
            // Hashes the whole test binary: hundreds of MB with debug info.
            inspect: Duration::from_secs(60),
            start: Duration::from_secs(3),
            live_key: Duration::from_millis(400),
            poll: Duration::from_millis(20),
        },
    }
}

fn no_services() -> Arc<dyn Services> {
    Arc::new(FakeServices::new(true, UnitKind::User))
}

fn state_with(dir: &Dir, config: AppConfig) -> Arc<RwLock<AppState>> {
    Arc::new(RwLock::new(AppState::with_database(
        config,
        dir.config(),
        HwAccelKind::Software,
        crate::db::connection::open_in_memory().unwrap(),
    )))
}

fn server(id: &str, address: &str) -> PluginServer {
    PluginServer {
        id: id.into(),
        address: address.into(),
        enabled: true,
        approval: None,
        credential_revision: 0,
        plugin_id: None,
        managed: None,
    }
}

fn approval(seed: u8, permissions: &[&str]) -> nw_analytics_protocol::auth::Approval {
    nw_analytics_protocol::auth::Approval {
        public_key: key_of(seed),
        permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
    }
}

/// The recorder's own connection to server `id` shows `manifest` signed by `seed`.
async fn live(
    state: &RwLock<AppState>,
    id: &str,
    manifest: &Value,
    seed: u8,
    connection: &'static str,
) {
    state.read().await.plugins.set_status_for_test(
        id,
        ServerStatus {
            id: id.into(),
            state: connection,
            manifest: Some(signed(manifest, seed, &"00".repeat(32))),
            ..Default::default()
        },
    );
}

/// The administrator who chooses Enable in these tests.
fn admin() -> Caller {
    Caller {
        actor: "ann".into(),
        source: String::new(),
        label: None,
    }
}

/// Every audit entry stored, oldest first.
async fn audit_entries(state: &RwLock<AppState>) -> Vec<crate::audit::AuditRecord> {
    let (audit, db) = {
        let st = state.read().await;
        (Arc::clone(&st.audit), Arc::clone(&st.db))
    };
    audit.flush().await;
    let conn = db.lock().unwrap();
    let mut entries = crate::audit::store::list(
        &conn,
        &crate::audit::store::Filter {
            limit: 1000,
            ..Default::default()
        },
    )
    .unwrap();
    entries.sort_by_key(|entry| entry.id);
    entries
}

async fn enable_now(
    host: &Host,
    state: &RwLock<AppState>,
    plugin: OfficialPlugin,
) -> (Result<Outcome, Failure>, JobView) {
    let jobs = Arc::new(Jobs::default());
    let job = jobs.begin(plugin, ENABLE).unwrap();
    let result = adopt::enable(host, state, plugin, &job, &admin()).await;
    job.finish(result.clone());
    let view = jobs.get(job.id()).unwrap();
    (result, view)
}

async fn servers(state: &RwLock<AppState>) -> Vec<PluginServer> {
    state.read().await.config.plugins.servers.clone()
}

fn key_text(address: &str) -> String {
    crate::plugin_host::discovery::address_key(address).unwrap()
}

#[tokio::test]
async fn a_package_running_but_never_added_is_added_and_approved() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    dir.install_package(OfficialPlugin::Motion);
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    let state = state_with(&dir, AppConfig::default());
    live(&state, "nw.motion", &motion(), KEY, "pending_approval").await;

    let (result, view) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert_eq!(
        result.unwrap(),
        Outcome {
            server_id: "nw.motion".into(),
            approved: true,
            reason: None
        }
    );
    assert_eq!(view.step, Step::Done);
    assert_eq!(view.approved, Some(true));
    let [added] = servers(&state).await.try_into().unwrap();
    assert_eq!(added.id, "nw.motion");
    assert_eq!(added.address, key_text(&host.addresses.motion));
    assert_eq!(added.plugin_id.as_deref(), Some("nw.motion"));
    assert_eq!(added.approval, Some(approval(KEY, &MOTION_PERMISSIONS)));
    // Saved as `plugins.approve` saves it.
    let saved: Value = serde_json::from_slice(&std::fs::read(dir.config()).unwrap()).unwrap();
    assert_eq!(
        saved["plugins"]["servers"][0]["approval"],
        json!({"public_key": key_of(KEY), "permissions": MOTION_PERMISSIONS})
    );
    // The probe, the add and the check: hellos only.
    assert_eq!(plugin.hellos(), 3);
}

/// `entries` as stored, compared with what the audit hook writes for a
/// `plugins.add` then a `plugins.approve` request by the same user on the
/// same configurations, plus each entry's `by`.
fn assert_audited_as_the_hook_would(
    entries: &[crate::audit::AuditRecord],
    expected: &[(&str, Vec<crate::audit::NewEntry>)],
) {
    let expected: Vec<(String, String, String, String, &str, Value)> = expected
        .iter()
        .flat_map(|(by, entries)| {
            entries.iter().map(move |entry| {
                let mut details = json!({ "by": by });
                details
                    .as_object_mut()
                    .unwrap()
                    .extend(entry.details.as_object().unwrap().clone());
                (
                    entry.actor.clone(),
                    entry.source.clone(),
                    entry.action.code().to_owned(),
                    entry.target.clone(),
                    if entry.ok { "ok" } else { "failed" },
                    details,
                )
            })
        })
        .collect();
    let stored: Vec<_> = entries
        .iter()
        .map(|entry| {
            (
                entry.actor.clone(),
                entry.source.clone(),
                entry.action.clone(),
                entry.target.clone(),
                entry.result,
                serde_json::from_str::<Value>(&entry.details).unwrap(),
            )
        })
        .collect();
    assert_eq!(stored, expected);
}

#[tokio::test]
async fn an_automatic_approval_is_audited_as_the_user_who_chose_enable() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    dir.install_package(OfficialPlugin::Motion);
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    let state = state_with(&dir, AppConfig::default());
    live(&state, "nw.motion", &motion(), KEY, "pending_approval").await;

    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert!(result.unwrap().approved);

    // The configurations the add and the approval went between.
    let approved = state.read().await.config.clone();
    let mut added = approved.clone();
    added.plugins.servers[0].approval = None;
    let mut before = added.clone();
    before.plugins.servers.clear();
    let [before, added, approved] =
        [before, added, approved].map(|config| serde_json::to_value(config).unwrap());
    let add = crate::audit::diff::entries(&admin(), &before, &added);
    let approve = crate::audit::diff::entries(&admin(), &added, &approved);
    assert!(!add.is_empty() && !approve.is_empty());
    let entries = audit_entries(&state).await;
    assert_audited_as_the_hook_would(
        &entries,
        &[(adopt::BY_ENABLE, add), (adopt::BY_CHECK, approve)],
    );
    // The approval entry: the server's new approval, its key redacted.
    let last: Value = serde_json::from_str(&entries.last().unwrap().details).unwrap();
    assert_eq!(entries.last().unwrap().target, "plugins.servers");
    assert_eq!(last["by"], adopt::BY_CHECK);
    assert_eq!(last["old"][0]["approval"], Value::Null);
    assert_eq!(
        last["new"][0]["approval"],
        json!({"public_key": "[redacted]", "permissions": MOTION_PERMISSIONS})
    );
}

#[tokio::test]
async fn a_failed_check_leaves_no_approval_in_the_audit_log() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let witness: Arc<dyn Witness> = Arc::new(Says(Provenance::Manual {
        reason: provenance::NOT_INSTALLED.into(),
    }));
    let host = host(&dir, witness, no_services());
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    let state = state_with(&dir, AppConfig::default());
    live(&state, "nw.motion", &motion(), KEY, "pending_approval").await;

    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert!(!result.unwrap().approved);
    let added = serde_json::to_value(&state.read().await.config).unwrap();
    assert!(added["plugins"]["servers"][0]["approval"].is_null());
    let mut before = added.clone();
    before["plugins"]["servers"] = json!([]);
    // Only the add, as `plugins.add` would have been audited.
    assert_audited_as_the_hook_would(
        &audit_entries(&state).await,
        &[(
            adopt::BY_ENABLE,
            crate::audit::diff::entries(&admin(), &before, &added),
        )],
    );

    // Already added: a failed check writes nothing at all.
    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert!(!result.unwrap().approved);
    let entries = audit_entries(&state).await;
    assert!(
        entries
            .iter()
            .all(|entry| entry.details.contains(adopt::BY_ENABLE)),
        "{entries:?}"
    );
    let approvals = entries
        .iter()
        .filter(|entry| {
            entry.details.contains(adopt::BY_CHECK) || entry.target == "plugins.approve"
        })
        .count();
    assert_eq!(approvals, 0, "{entries:?}");
}

#[tokio::test]
async fn an_approved_and_connected_server_is_left_as_it_is() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let mut config = AppConfig::default();
    let mut motion_server = server("motion", &host.addresses.motion);
    motion_server.approval = Some(approval(KEY, &["video", "events"]));
    config.plugins.servers.push(motion_server);
    let state = state_with(&dir, config);
    state.read().await.save_config().unwrap();
    let before = std::fs::read(dir.config()).unwrap();
    live(&state, "motion", &motion(), KEY, "connected").await;

    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert_eq!(
        result.unwrap(),
        Outcome {
            server_id: "motion".into(),
            approved: true,
            reason: None
        }
    );
    assert_eq!(std::fs::read(dir.config()).unwrap(), before);
}

#[tokio::test]
async fn an_administrators_approval_of_the_same_key_is_kept_whatever_the_checks_say() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    // A copy run by hand, approved by an administrator before.
    let witness: Arc<dyn Witness> = Arc::new(Says(Provenance::Manual {
        reason: provenance::NOT_INSTALLED.into(),
    }));
    let host = host(&dir, witness, no_services());
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    let mut config = AppConfig::default();
    let mut motion_server = server("nw.motion", &host.addresses.motion);
    motion_server.approval = Some(approval(KEY, &MOTION_PERMISSIONS));
    config.plugins.servers.push(motion_server);
    let state = state_with(&dir, config);
    state.read().await.save_config().unwrap();
    let before = std::fs::read(dir.config()).unwrap();

    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert!(result.unwrap().approved);
    assert_eq!(std::fs::read(dir.config()).unwrap(), before);
}

/// A configuration from when Motion was bundled (the older detector's
/// settings, migrated as the recorder migrates them on loading).
fn bundled_era_config() -> AppConfig {
    let mut config = AppConfig::default();
    let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://camera.invalid");
    camera.id = "gate".into();
    camera.motion.sensitivity = 9;
    config.cameras.push(camera);
    let mut document = serde_json::to_value(config).unwrap();
    document["cameras"][0]["motion"]["source"] = json!("builtin");
    assert!(legacy_motion::migrate_document(&mut document).unwrap());
    let mut config: AppConfig = serde_json::from_value(document).unwrap();
    assert!(legacy_motion::migrate(
        &mut config,
        Path::new("/tmp/nw-migration/config.json")
    ));
    config
}

#[tokio::test]
async fn a_bundled_era_motion_is_approved_under_its_own_id_with_its_bindings() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let mut config = bundled_era_config();
    let [bundled] = config.plugins.servers.as_mut_slice() else {
        panic!("one Motion server");
    };
    assert_eq!(bundled.id, legacy_motion::ID);
    // Migrated to Motion's default address on this computer
    // (`catalogue::motions_default_address_is_where_the_bundled_era_server_was_moved`),
    // which this test's socket stands in for.
    assert_eq!(bundled.address, legacy_motion::standalone_address());
    assert!(bundled.approval.is_none());
    bundled.address.clone_from(&host.addresses.motion);
    let bindings = config.plugins.bindings.clone();
    assert_eq!(bindings[0].config["sensitivity"], 9);
    let state = state_with(&dir, config);
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    live(
        &state,
        legacy_motion::ID,
        &motion(),
        KEY,
        "pending_approval",
    )
    .await;

    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert_eq!(result.unwrap().server_id, legacy_motion::ID);
    let [kept] = servers(&state).await.try_into().unwrap();
    assert_eq!(kept.id, legacy_motion::ID);
    assert_eq!(kept.approval, Some(approval(KEY, &MOTION_PERMISSIONS)));
    assert_eq!(state.read().await.config.plugins.bindings, bindings);
}

#[tokio::test]
async fn a_server_with_its_own_name_at_the_default_address_is_reused() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Detect), no_services());
    let mut config = AppConfig::default();
    config
        .plugins
        .servers
        .push(server("garage-detector", &host.addresses.detect));
    let state = state_with(&dir, config);
    let _plugin = FakePlugin::serve(&host.addresses.detect, detect(), KEY);
    live(
        &state,
        "garage-detector",
        &detect(),
        KEY,
        "pending_approval",
    )
    .await;

    let (result, _) = enable_now(&host, &state, OfficialPlugin::Detect).await;
    assert_eq!(result.unwrap().server_id, "garage-detector");
    let [kept] = servers(&state).await.try_into().unwrap();
    assert_eq!(kept.id, "garage-detector");
    assert_eq!(kept.approval.unwrap().public_key, key_of(KEY));
}

#[tokio::test]
async fn detect_added_from_another_computer_is_left_alone() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Detect), no_services());
    let mut config = AppConfig::default();
    let mut remote = server("nw.detect", "quic:detect.example.test:7690");
    remote.plugin_id = Some("nw.detect".into());
    config.plugins.servers.push(remote.clone());
    let state = state_with(&dir, config);
    state.read().await.save_config().unwrap();
    let before = std::fs::read(dir.config()).unwrap();
    let plugin = FakePlugin::serve(&host.addresses.detect, detect(), KEY);

    let (result, view) = enable_now(&host, &state, OfficialPlugin::Detect).await;
    let failure = result.unwrap_err();
    assert_eq!(failure.code, ADDED_ELSEWHERE);
    assert!(
        failure.message.contains("from another computer"),
        "{}",
        failure.message
    );
    assert_eq!(view.step, Step::Failed);
    assert_eq!(std::fs::read(dir.config()).unwrap(), before);
    assert_eq!(servers(&state).await, vec![remote]);
    assert_eq!(plugin.hellos(), 0, "the copy here was not even asked");
}

#[tokio::test]
async fn another_key_on_the_recorders_own_connection_is_not_approved() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let state = state_with(&dir, AppConfig::default());
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    live(
        &state,
        "nw.motion",
        &motion(),
        OTHER_KEY,
        "pending_approval",
    )
    .await;

    let (result, view) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    let outcome = result.unwrap();
    assert!(!outcome.approved);
    assert_eq!(
        outcome.reason.as_deref(),
        Some(crate::ipc::plugins_handler::KEY_CHANGED)
    );
    assert_eq!(view.approved, Some(false));
    let [added] = servers(&state).await.try_into().unwrap();
    assert!(
        added.approval.is_none(),
        "added, waiting for an administrator"
    );
}

#[tokio::test]
async fn without_the_recorders_own_connection_nothing_is_approved() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let state = state_with(&dir, AppConfig::default());
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);

    let started = Instant::now();
    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    let outcome = result.unwrap();
    assert!(!outcome.approved);
    assert!(
        outcome.reason.unwrap().contains("could not confirm"),
        "no key shown within the wait"
    );
    assert!(started.elapsed() >= host.timing.live_key);
    assert!(servers(&state).await[0].approval.is_none());
}

#[tokio::test]
async fn a_switched_off_server_is_not_approved() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let mut config = AppConfig::default();
    let mut off = server("nw.motion", &host.addresses.motion);
    off.enabled = false;
    config.plugins.servers.push(off);
    let state = state_with(&dir, config);
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);

    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    let outcome = result.unwrap();
    assert!(!outcome.approved);
    assert!(outcome.reason.unwrap().contains("switched off"));
}

#[tokio::test]
async fn a_stand_in_program_is_added_and_left_for_an_administrator() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    dir.install_package(OfficialPlugin::Motion);
    let mut host = host(&dir, package(OfficialPlugin::Motion), no_services());
    // The real check: the program behind the socket is this test program,
    // not the package's.
    host.witness = Arc::new(InstalledCopies {
        places: host.places.clone(),
        receipts: Box::new(provenance::NoReceipts),
        files: Box::new(provenance::SystemFiles),
    });
    let state = state_with(&dir, AppConfig::default());
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    live(&state, "nw.motion", &motion(), KEY, "pending_approval").await;

    let (result, view) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    let outcome = result.unwrap();
    assert!(!outcome.approved);
    #[cfg(target_os = "linux")]
    assert_eq!(outcome.reason.as_deref(), Some(provenance::NOT_INSTALLED));
    assert_eq!(view.step, Step::Done);
    assert_eq!(view.reason, outcome.reason);
    let [added] = servers(&state).await.try_into().unwrap();
    assert_eq!(added.id, "nw.motion");
    assert!(added.approval.is_none());
}

#[tokio::test]
async fn a_failed_save_takes_the_approval_back() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let mut config = AppConfig::default();
    config
        .plugins
        .servers
        .push(server("nw.motion", &host.addresses.motion));
    let state = state_with(&dir, config);
    // The configuration cannot be written: its temporary file is a folder.
    std::fs::create_dir_all(format!("{}.tmp", dir.config().display())).unwrap();
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    live(&state, "nw.motion", &motion(), KEY, "pending_approval").await;

    let (result, view) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert_eq!(result.unwrap_err().code, SAVE_FAILED);
    assert_eq!(view.step, Step::Failed);
    assert!(servers(&state).await[0].approval.is_none());
    assert!(!dir.config().exists());
}

#[tokio::test]
async fn a_stopped_package_is_started_by_the_users_service_manager() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    dir.install_package(OfficialPlugin::Motion);
    let address = format!("unix:{}", dir.0.join("m.sock").display());
    let services = Arc::new(
        FakeServices::new(true, UnitKind::User)
            .starting(move || FakePlugin::serve(&address, motion(), KEY)),
    );
    let host = host(&dir, package(OfficialPlugin::Motion), services.clone());
    let state = state_with(&dir, AppConfig::default());
    live(&state, "nw.motion", &motion(), KEY, "pending_approval").await;

    let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
    assert!(result.unwrap().approved);
    assert_eq!(*services.started.lock().unwrap(), vec!["nw-motion.service"]);
}

#[tokio::test]
async fn a_stopped_plugin_that_cannot_be_started_changes_nothing() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    dir.install_package(OfficialPlugin::Motion);
    let cases: Vec<(FakeServices, &str, &str)> = vec![
        (
            FakeServices::new(true, UnitKind::System),
            DID_NOT_START,
            "sudo systemctl start nw-motion.service",
        ),
        (
            FakeServices::new(true, UnitKind::Missing),
            DID_NOT_START,
            "no service to start it",
        ),
        (
            FakeServices::new(false, UnitKind::User),
            NO_USER_SERVICES,
            "no user service manager",
        ),
        // Started, but it never answers.
        (
            FakeServices::new(true, UnitKind::User),
            DID_NOT_START,
            "does not answer yet; wait a moment and try again; see: systemctl --user status nw-motion.service",
        ),
    ];
    for (services, code, message) in cases {
        let services = Arc::new(services);
        let host = host(&dir, package(OfficialPlugin::Motion), services.clone());
        let state = state_with(&dir, AppConfig::default());
        let (result, _) = enable_now(&host, &state, OfficialPlugin::Motion).await;
        let failure = result.unwrap_err();
        assert_eq!(failure.code, code, "{message}");
        assert!(failure.message.contains(message), "{}", failure.message);
        assert!(servers(&state).await.is_empty());
        assert!(!dir.config().exists());
    }
    // Not installed: nothing to start.
    let empty = Dir::new();
    let host = host(&empty, package(OfficialPlugin::Detect), no_services());
    let state = state_with(&empty, AppConfig::default());
    let (result, _) = enable_now(&host, &state, OfficialPlugin::Detect).await;
    assert_eq!(result.unwrap_err().code, NOT_INSTALLED);
}

#[tokio::test]
async fn the_windows_installers_copy_is_started_through_its_launcher() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let programs = dir.0.join("Programs");
    let bin = programs.join("NeuroWatch Detect").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("nw-detect.exe"), b"").unwrap();
    let windows = |host: &mut Host| {
        host.platform = Platform {
            os: Os::Windows,
            arch: "x86_64".into(),
        };
        host.places = InstallPlaces::Windows(WindowsPlaces {
            programs: Some(programs.to_string_lossy().into_owned()),
        });
    };
    // Without its launcher it is not started.
    let mut host = host(&dir, package(OfficialPlugin::Detect), no_services());
    windows(&mut host);
    let state = state_with(&dir, AppConfig::default());
    let (result, _) = enable_now(&host, &state, OfficialPlugin::Detect).await;
    let failure = result.unwrap_err();
    assert_eq!(failure.code, DID_NOT_START);
    assert!(failure.message.contains("launcher"), "{}", failure.message);

    std::fs::write(bin.join("nw-detect-launcher.exe"), b"").unwrap();
    let address = format!("unix:{}", dir.0.join("d.sock").display());
    let services = Arc::new(
        FakeServices::new(false, UnitKind::Missing)
            .starting(move || FakePlugin::serve(&address, detect(), KEY)),
    );
    // A copy its own installer put in that folder has no receipt from
    // NeuroWatch: it is started and added, and waits for an administrator.
    let mut host = self::host(
        &dir,
        Arc::new(Says(Provenance::Manual {
            reason: provenance::NO_RECEIPT.into(),
        })),
        services.clone(),
    );
    windows(&mut host);
    live(&state, "nw.detect", &detect(), KEY, "pending_approval").await;
    let (result, _) = enable_now(&host, &state, OfficialPlugin::Detect).await;
    let outcome = result.unwrap();
    assert!(!outcome.approved);
    assert_eq!(outcome.reason.as_deref(), Some(provenance::NO_RECEIPT));
    assert_eq!(
        *services.launched.lock().unwrap(),
        vec![bin.join("nw-detect-launcher.exe")]
    );
    let added = serde_json::to_value(&state.read().await.config).unwrap();
    assert!(added["plugins"]["servers"][0]["approval"].is_null());

    // NeuroWatch's own copy there, matching its receipt, is approved.
    let mut host = self::host(
        &dir,
        Arc::new(Says(Provenance::Official {
            plugin: OfficialPlugin::Detect,
            source: InstallSource::RecorderManaged {
                version: "0.1.1".into(),
            },
        })),
        services,
    );
    windows(&mut host);
    let (result, _) = enable_now(&host, &state, OfficialPlugin::Detect).await;
    assert!(result.unwrap().approved);
}

#[tokio::test]
async fn a_cancelled_job_stops_before_its_next_step() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let state = state_with(&dir, AppConfig::default());
    let plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    let jobs = Arc::new(Jobs::default());
    let job = jobs.begin(OfficialPlugin::Motion, ENABLE).unwrap();
    assert!(jobs.cancel(job.id()));
    let result = adopt::enable(&host, &state, OfficialPlugin::Motion, &job, &admin()).await;
    job.finish(result.clone());
    assert_eq!(result.unwrap_err().code, CANCELLED);
    assert_eq!(jobs.get(job.id()).unwrap().step, Step::Cancelled);
    assert!(servers(&state).await.is_empty());
    assert_eq!(plugin.hellos(), 0);
}

#[test]
fn servers_are_found_by_address_then_by_plugin() {
    let default = "unix:/tmp/nw-off-find/nw-motion.sock";
    let at_default = server("anything", default);
    let mut named = server("elsewhere", "unix:/tmp/nw-off-find/other.sock");
    named.plugin_id = Some("nw.motion".into());
    let bundled = server(legacy_motion::ID, "quic:motion.example.test:7690");
    let reported = server("unnamed", "tls:detect.example.test:7690");
    let statuses = vec![ServerStatus {
        id: "unnamed".into(),
        manifest: Some(signed(&detect(), KEY, &"00".repeat(32))),
        ..Default::default()
    }];
    let find = |servers: &[PluginServer], plugin| adopt::find(plugin, default, servers, &statuses);
    assert_eq!(
        find(&[named.clone(), at_default.clone()], OfficialPlugin::Motion),
        Found::AtDefault(at_default.clone())
    );
    assert_eq!(
        find(&[named.clone()], OfficialPlugin::Motion),
        Found::Elsewhere(named)
    );
    assert_eq!(
        find(std::slice::from_ref(&bundled), OfficialPlugin::Motion),
        Found::Elsewhere(bundled.clone())
    );
    assert_eq!(find(&[bundled], OfficialPlugin::Detect), Found::None);
    assert_eq!(
        find(std::slice::from_ref(&reported), OfficialPlugin::Detect),
        Found::Elsewhere(reported)
    );
    assert_eq!(find(&[], OfficialPlugin::Motion), Found::None);
}

#[tokio::test]
async fn the_list_says_where_each_plugin_stands() {
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    dir.install_package(OfficialPlugin::Motion);
    let host = host(&dir, package(OfficialPlugin::Motion), no_services());
    let jobs = Jobs::default();
    let names = |views: &[PluginView]| {
        views
            .iter()
            .map(|view| (view.id, view.state))
            .collect::<Vec<_>>()
    };

    // Motion installed, stopped; Detect nowhere.
    let state = state_with(&dir, AppConfig::default());
    let views = list(&host, &state, &jobs).await;
    assert_eq!(
        names(&views),
        vec![("nw.motion", "installed"), ("nw.detect", "not_installed")]
    );
    let motion_view = &views[0];
    assert!(motion_view.supported && !motion_view.running);
    let installed = motion_view.installed.as_ref().unwrap();
    assert_eq!(installed.source, "linux_package");
    assert!(installed.path.ends_with("opt/nw-motion/bin/nw-motion"));
    assert_eq!(installed.version, None);
    assert_eq!(motion_view.repository, "ttheekw/Neurowatch-Motion");

    // Running and added, waiting; Detect added from another computer.
    let _plugin = FakePlugin::serve(&host.addresses.motion, motion(), KEY);
    let mut config = AppConfig::default();
    config
        .plugins
        .servers
        .push(server("motion", &host.addresses.motion));
    let mut remote = server("detector", "quic:detect.example.test:7690");
    remote.plugin_id = Some("nw.detect".into());
    config.plugins.servers.push(remote);
    let state = state_with(&dir, config);
    let views = list(&host, &state, &jobs).await;
    assert_eq!(
        names(&views),
        vec![
            ("nw.motion", "added_pending"),
            ("nw.detect", "other_computer")
        ]
    );
    assert!(views[0].running);
    assert_eq!(views[0].server_id.as_deref(), Some("motion"));
    assert_eq!(
        views[0].installed.as_ref().unwrap().version.as_deref(),
        Some("0.3.2")
    );
    assert_eq!(views[1].server_id.as_deref(), Some("detector"));

    // Approved and connected; a key that changed since waits again.
    state.write().await.config.plugins.servers[0].approval = Some(approval(KEY, &["video"]));
    live(&state, "motion", &motion(), KEY, "connected").await;
    assert_eq!(list(&host, &state, &jobs).await[0].state, "approved");
    live(&state, "motion", &motion(), OTHER_KEY, "pending_approval").await;
    assert_eq!(list(&host, &state, &jobs).await[0].state, "added_pending");

    // A job shows on its plugin.
    let jobs = Arc::new(jobs);
    let job = jobs.begin(OfficialPlugin::Detect, ENABLE).unwrap();
    let views = list(&host, &state, &jobs).await;
    assert!(views[0].job.is_none());
    assert_eq!(views[1].job.as_ref().unwrap().job, job.id());

    // Without a user service manager, only a running copy can be enabled.
    let host = self::host(
        &dir,
        package(OfficialPlugin::Motion),
        Arc::new(FakeServices::new(false, UnitKind::User)),
    );
    let views = list(&host, &state, &jobs).await;
    assert!(views[0].supported, "Motion runs");
    assert!(!views[1].supported);
    assert!(views[1]
        .unsupported_reason
        .as_deref()
        .unwrap()
        .contains("no user service manager"));
    // Not published for this computer.
    let mut host = host;
    host.platform = Platform {
        os: Os::Linux,
        arch: "riscv64".into(),
    };
    let views = list(&host, &state, &jobs).await;
    assert!(views.iter().all(|view| !view.supported));
}

/// Through the IPC handler, as a client calls it.
#[tokio::test]
async fn the_ipc_methods_run_one_job_at_a_time_and_report_it() {
    use crate::ipc::plugins_handler::PluginsHandler;
    let _serial = SERIAL.lock().await;
    let dir = Dir::new();
    dir.install_package(OfficialPlugin::Motion);
    let address = format!("unix:{}", dir.0.join("m.sock").display());
    // The first run's plugin never starts: it waits, so a second run is busy.
    let mut host = host(&dir, package(OfficialPlugin::Motion), no_services());
    host.timing.start = Duration::from_secs(20);
    let state = state_with(&dir, AppConfig::default());
    let handler = PluginsHandler::with_official_host(Arc::clone(&state), host);
    let code = |error: nw_core::ipc::RpcError| error.data.unwrap()["code"].clone();

    let listed = handler
        .dispatch("plugins.official.list", &json!({}))
        .await
        .unwrap();
    assert_eq!(listed["plugins"][0]["id"], "nw.motion");
    assert_eq!(listed["plugins"][0]["state"], "installed");
    assert_eq!(listed["plugins"][1]["name"], "NeuroWatch Detect");

    for (params, expected) in [
        (
            json!({"plugin": "nw.counter", "action": "enable"}),
            "not_found",
        ),
        (
            json!({"plugin": "nw.motion", "action": "install"}),
            "not_available",
        ),
        (
            json!({"plugin": "nw.motion", "action": "update"}),
            "not_available",
        ),
        (
            json!({"plugin": "nw.motion", "action": "uninstall"}),
            "not_available",
        ),
        (
            json!({"plugin": "nw.motion", "action": "frobnicate"}),
            "invalid_action",
        ),
        (json!({"plugin": "nw.motion"}), "invalid_action"),
    ] {
        let error = handler
            .dispatch("plugins.official.run", &params)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32602);
        assert_eq!(code(error), expected, "{params}");
    }
    for method in ["plugins.official.job", "plugins.official.cancel"] {
        let error = handler
            .dispatch(method, &json!({"job": "nope"}))
            .await
            .unwrap_err();
        assert_eq!(code(error), "not_found");
        assert!(handler.dispatch(method, &json!({})).await.is_err());
    }
    assert_eq!(
        handler
            .dispatch("plugins.official.nope", &json!({}))
            .await
            .unwrap_err()
            .code,
        -32601
    );

    let enable = json!({"plugin": "nw.motion", "action": "enable"});
    let first = handler
        .dispatch("plugins.official.run", &enable)
        .await
        .unwrap();
    let first = first["job"].as_str().unwrap().to_owned();
    let busy = handler
        .dispatch(
            "plugins.official.run",
            &json!({"plugin": "nw.detect", "action": "enable"}),
        )
        .await
        .unwrap_err();
    assert_eq!(code(busy), "busy");
    let wait_for_end = |job: String| {
        let handler = &handler;
        async move {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let view = handler
                    .dispatch("plugins.official.job", &json!({"job": job.as_str()}))
                    .await
                    .unwrap();
                if ["done", "failed", "cancelled"].contains(&view["step"].as_str().unwrap()) {
                    return view;
                }
                assert!(Instant::now() < deadline, "{view}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    assert_eq!(
        handler
            .dispatch("plugins.official.cancel", &json!({"job": first}))
            .await
            .unwrap(),
        json!({"ok": true})
    );
    let ended = wait_for_end(first).await;
    assert_eq!(ended["step"], "cancelled");
    assert_eq!(ended["plugin"], "nw.motion");
    assert_eq!(ended["action"], "enable");
    assert_eq!(ended["error"]["code"], "cancelled");

    // Now with the plugin running and the recorder's connection up.
    let _plugin = FakePlugin::serve(&address, motion(), KEY);
    live(&state, "nw.motion", &motion(), KEY, "pending_approval").await;
    let second = handler
        .dispatch_as("plugins.official.run", &enable, &admin())
        .await
        .unwrap();
    let ended = wait_for_end(second["job"].as_str().unwrap().to_owned()).await;
    assert_eq!(ended["step"], "done", "{ended}");
    assert_eq!(ended["approved"], true);
    assert_eq!(ended["server_id"], "nw.motion");
    // Audited as the user who started the job, after it was answered.
    let entries = audit_entries(&state).await;
    assert!(
        entries
            .iter()
            .any(|entry| entry.details.contains(adopt::BY_CHECK)),
        "{entries:?}"
    );
    assert!(
        entries.iter().all(|entry| entry.actor == "ann"),
        "{entries:?}"
    );
    // Its connection, restarted with the approval, authenticates.
    live(&state, "nw.motion", &motion(), KEY, "connected").await;
    let listed = handler
        .dispatch("plugins.official.list", &json!({}))
        .await
        .unwrap();
    assert_eq!(listed["plugins"][0]["state"], "approved");
    assert_eq!(listed["plugins"][0]["job"]["step"], "done");
}
