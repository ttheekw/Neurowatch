//! Install, Update, Uninstall and the update check, end to end on this
//! computer: releases from a server on 127.0.0.1 (`test_server`), whose
//! checksums a stand-in accepts in place of Sigstore (a made-up release
//! cannot be signed; `release_tests` checks the real signatures); the
//! archive unpacked and its program's `--check` run for real; a service
//! manager that starts a fake signed plugin answering as the version
//! `current` names; and the receipt read by the real provenance checks.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)] // test code
use super::*;
use crate::config::AppConfig;
use crate::pipeline::hwaccel::HwAccelKind;
use crate::plugin_host::credentials;
use crate::plugin_host::official::catalogue::Platform;
use crate::plugin_host::official::install_linux::UNIT_MARKER;
use crate::plugin_host::official::jobs::{JobView, Progress};
use crate::plugin_host::official::start::{Services, UnitKind};
use crate::plugin_host::official::test_server::{Answer, Body, TestServer};
use crate::plugin_host::official::untar::tests::plugin_archive;
use crate::plugin_host::official::{list_with, Addresses, Timing, Witness};
use crate::plugin_host::provenance::{LinuxPlaces, PeerProcess, Provenance};
use crate::plugin_host::ServerStatus;
use nw_analytics_protocol::{
    frame::{read_frame, write_frame, Frame},
    messages::Manifest,
    rpc::Message,
};
use nw_analytics_sdk::identity::{sign_manifest, SigningKey};
use nw_release_verify::{ReleaseIdentity, VerifyError, DEFAULT_WORKFLOW};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};

/// One at a time: each adds a plugin through `plugins.add`'s checks, whose
/// shared inspection slots are few.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const KEY: u8 = 5;
const MOTION_PERMISSIONS: [&str; 5] = ["video", "events", "overlays", "decoded_frames", "web_ui"];
const REPO: &str = "ttheekw/Neurowatch-Motion";
const ASSET: &str = "nw-motion-linux-x86_64.tar.gz";
const UNIT: &str = "nw-motion.service";
const RUNS: &str = "exit 0";

fn manifest(version: &str) -> Value {
    json!({
        "id": "nw.motion", "name": "Plugin", "vendor": "NeuroWatch", "version": version,
        "protocol": 1, "permissions": MOTION_PERMISSIONS,
        "media": {"video": {"stream": "sub", "codecs": ["h264"]}},
        "event_kinds": [{"id": "motion", "label": "Motion"}]
    })
}

fn signed(manifest: &Value, challenge: &str) -> Manifest {
    let mut signed: Manifest = serde_json::from_value(manifest.clone()).unwrap();
    sign_manifest(
        &mut signed,
        &SigningKey::from_bytes(&[KEY; 32]),
        challenge,
        "",
    )
    .unwrap();
    signed
}

fn key() -> String {
    nw_analytics_sdk::identity::public_key(&SigningKey::from_bytes(&[KEY; 32]))
}

/// The plugin's program: a script whose `--check` runs `check`.
fn program(version: &str, check: &str) -> Vec<u8> {
    format!("#!/bin/sh\n# nw-motion {version}\n{check}\n").into_bytes()
}

fn archive(program: &[u8]) -> Vec<u8> {
    plugin_archive(program).gzip()
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Accepts a release's checksums as signed when its bundle says
/// `signed <repository> <tag>` for the identity asked for (and the release
/// workflow): what the signature check decides, for releases made up here.
struct AcceptSums;

impl SumsCheck for AcceptSums {
    fn verify(
        &self,
        sums: &[u8],
        bundle: &[u8],
        identity: &ReleaseIdentity,
    ) -> Result<Vec<(String, [u8; 32])>, VerifyError> {
        assert_eq!(identity.workflow(), DEFAULT_WORKFLOW);
        let expected = format!("signed {} {}", identity.repository(), identity.tag());
        if bundle != expected.as_bytes() {
            return Err(VerifyError::IdentityMismatch(
                String::from_utf8_lossy(bundle).into_owned(),
            ));
        }
        let text = std::str::from_utf8(sums).map_err(|_| VerifyError::Signature)?;
        text.lines()
            .map(|line| {
                let (digest, name) = line.split_once("  ").ok_or(VerifyError::Signature)?;
                let digest =
                    super::super::receipt::unhex32(digest).ok_or(VerifyError::Signature)?;
                Ok((name.to_owned(), digest))
            })
            .collect()
    }
}

/// A plugin answering every hello on its socket with its manifest at
/// `version`, signed by [`KEY`], until dropped.
struct FakePlugin {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    path: PathBuf,
}

impl FakePlugin {
    fn serve(address: &str, version: &str) -> Self {
        let path = PathBuf::from(address.strip_prefix("unix:").unwrap());
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let manifest = manifest(version);
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            let manifest = manifest.clone();
                            std::thread::spawn(move || answer(conn, &manifest));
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
            thread: Some(thread),
            path,
        }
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

fn answer(mut conn: UnixStream, manifest: &Value) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(Frame::Message(value)) = read_frame(&mut conn) else {
        return;
    };
    let Ok(Message::Request { id, method, params }) = Message::from_value(value) else {
        return;
    };
    if method != "hello" {
        return;
    }
    let reply = signed(manifest, params["challenge"].as_str().unwrap_or_default());
    let _ = write_frame(
        &mut conn,
        &Frame::Message(
            Message::reply(id, Ok::<_, nw_analytics_protocol::rpc::RpcError>(reply)).to_value(),
        ),
    );
    let _ = read_frame(&mut conn);
}

/// The user's service manager: (re)starting the unit runs the fake plugin
/// as the version `current` names, unless that version is `broken` (it
/// never answers). Every call is logged.
struct FakeServices {
    root: PathBuf,
    address: String,
    calls: Mutex<Vec<String>>,
    running: Mutex<Option<FakePlugin>>,
    broken: Mutex<Vec<String>>,
    /// Stopping the unit fails (so removing the copy does).
    refuse_stop: AtomicBool,
}

impl FakeServices {
    fn log(&self, call: impl Into<String>) {
        self.calls.lock().unwrap().push(call.into());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn bring_up(&self) {
        let mut running = self.running.lock().unwrap();
        *running = None;
        let current = std::fs::read_link(self.root.join("nw-motion").join("current"));
        if let Ok(version) = current {
            let version = version.to_string_lossy().into_owned();
            if !self.broken.lock().unwrap().contains(&version) {
                *running = Some(FakePlugin::serve(&self.address, &version));
            }
        }
    }
}

impl Services for FakeServices {
    fn user_services(&self) -> bool {
        true
    }
    fn unit(&self, _: &str) -> UnitKind {
        UnitKind::User
    }
    fn start_user_unit(&self, unit: &str) -> Result<(), String> {
        self.log(format!("start {unit}"));
        self.bring_up();
        Ok(())
    }
    fn launch(&self, _: &Path) -> Result<(), String> {
        Err("no launcher here".into())
    }
    fn reload_user_units(&self) -> Result<(), String> {
        self.log("daemon-reload");
        Ok(())
    }
    fn enable_user_unit(&self, unit: &str) -> Result<(), String> {
        self.log(format!("enable {unit}"));
        Ok(())
    }
    fn restart_user_unit(&self, unit: &str) -> Result<(), String> {
        self.log(format!("restart {unit}"));
        self.bring_up();
        Ok(())
    }
    fn remove_user_unit(&self, unit: &str) -> Result<(), String> {
        self.log(format!("disable --now {unit}"));
        if self.refuse_stop.load(Ordering::Acquire) {
            return Err("Access denied".into());
        }
        *self.running.lock().unwrap() = None;
        Ok(())
    }
    fn check_program(&self, program: &Path) -> Result<(), String> {
        self.log("check");
        start::run_check(program)
    }
}

/// Where the program behind the connection came from, by the real checks:
/// the program NeuroWatch's copy runs (through `current`), its SHA-256, and
/// the receipts in the managed folder.
struct ManagedWitness {
    places: InstallPlaces,
    root: PathBuf,
}

impl Witness for ManagedWitness {
    fn provenance(&self, _: &Result<PeerProcess, String>, manifest_id: &str) -> Provenance {
        let image =
            std::fs::canonicalize(start::managed_program(&self.root, OfficialPlugin::Motion)).ok();
        let peer = PeerProcess {
            pid: 1,
            same_user: true,
            image_sha256: image
                .as_deref()
                .and_then(super::super::install_linux::hash_file),
            image,
            deleted: false,
            image_file: None,
        };
        provenance::classify(
            &peer,
            manifest_id,
            &self.places,
            &ReceiptStore::Linux {
                root: self.root.clone(),
            },
            &provenance::SystemFiles,
        )
    }
}

fn plenty(_: &Path) -> Option<u64> {
    Some(1 << 40)
}

fn admin() -> Caller {
    Caller {
        actor: "ann".into(),
        source: String::new(),
        label: None,
    }
}

/// A computer of its own: a temporary folder (canonical, as provenance
/// resolves paths) with the managed root, unit folder, cache, package root,
/// sockets and configuration; a release server; the recorder's state.
struct World {
    dir: PathBuf,
    root: PathBuf,
    server: TestServer,
    services: Arc<FakeServices>,
    free_space: fn(&Path) -> Option<u64>,
    host: Arc<Host>,
    installer: Arc<Installer>,
    state: Arc<RwLock<AppState>>,
    jobs: Arc<Jobs>,
}

impl World {
    async fn new() -> Self {
        Self::with_free_space(plenty).await
    }

    async fn with_free_space(free_space: fn(&Path) -> Option<u64>) -> Self {
        let dir = std::env::temp_dir().join(format!("nw-mng-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let root = dir.join("data/neurowatch/plugins");
        let server = TestServer::start().await;
        let services = Arc::new(FakeServices {
            root: root.clone(),
            address: format!("unix:{}", dir.join("m.sock").display()),
            calls: Mutex::default(),
            running: Mutex::default(),
            broken: Mutex::default(),
            refuse_stop: AtomicBool::new(false),
        });
        let state = Arc::new(RwLock::new(AppState::with_database(
            AppConfig::default(),
            dir.join("config.json"),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        state.read().await.save_config().unwrap();
        // The recorder's own connection shows the plugin's key, waiting.
        state.read().await.plugins.set_status_for_test(
            "nw.motion",
            ServerStatus {
                id: "nw.motion".into(),
                state: "pending_approval",
                manifest: Some(signed(&manifest("0.3.2"), &"00".repeat(32))),
                ..Default::default()
            },
        );
        Self {
            host: Arc::new(Self::host_in(&dir, &root, &services)),
            installer: Arc::new(Self::installer_in(&dir, &root, &server, free_space)),
            dir,
            root,
            server,
            services,
            free_space,
            state,
            jobs: Arc::new(Jobs::default()),
        }
    }

    fn places_in(dir: &Path, root: &Path) -> InstallPlaces {
        InstallPlaces::Linux(LinuxPlaces {
            managed_root: Some(root.to_owned()),
            package_root: dir.join("pkg"),
            trusted_owner: 0,
        })
    }

    fn host_in(dir: &Path, root: &Path, services: &Arc<FakeServices>) -> Host {
        let places = Self::places_in(dir, root);
        Host {
            platform: Platform {
                os: Os::Linux,
                arch: "x86_64".into(),
            },
            places: places.clone(),
            addresses: Addresses {
                motion: services.address.clone(),
                detect: format!("unix:{}", dir.join("d.sock").display()),
            },
            witness: Arc::new(ManagedWitness {
                places,
                root: root.to_owned(),
            }),
            services: Arc::clone(services) as Arc<dyn Services>,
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

    fn installer_in(
        dir: &Path,
        root: &Path,
        server: &TestServer,
        free_space: fn(&Path) -> Option<u64>,
    ) -> Installer {
        Installer::new(
            Endpoints::local(server.base()),
            Arc::new(AcceptSums),
            Some(download_dir::DownloadPlaces {
                base: dir.join("cache"),
            }),
            ReceiptStore::Linux {
                root: root.to_owned(),
            },
            Some(dir.join("units")),
            None,
            free_space,
        )
    }

    /// Another host and installer for the same computer (for the IPC handler).
    fn host(&self) -> Host {
        Self::host_in(&self.dir, &self.root, &self.services)
    }

    fn installer(&self) -> Installer {
        Self::installer_in(&self.dir, &self.root, &self.server, self.free_space)
    }

    fn plugin_dir(&self) -> PathBuf {
        self.root.join("nw-motion")
    }

    fn unit_file(&self) -> PathBuf {
        self.dir.join("units").join(UNIT)
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("cache/neurowatch/plugin-downloads")
    }

    fn config_bytes(&self) -> Vec<u8> {
        std::fs::read(self.dir.join("config.json")).unwrap()
    }

    fn current(&self) -> Option<String> {
        std::fs::read_link(self.plugin_dir().join("current"))
            .ok()
            .map(|target| target.to_string_lossy().into_owned())
    }

    /// The Linux package's program, where `start::installed` looks.
    fn install_package(&self) {
        let bin = self.dir.join("pkg/opt/nw-motion/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("nw-motion"), b"").unwrap();
    }

    /// Publish `version` as the latest release, whose signed checksums list
    /// `listed`'s digest and whose file (behind one redirect) is `served`.
    fn publish_as(&self, version: &str, listed: &[u8], served: Body, signed_for: &str) {
        let tag = format!("v{version}");
        let at = |file: &str| format!("/{REPO}/releases/download/{tag}/{file}");
        self.server.answer(
            &format!("/{REPO}/releases/latest"),
            Answer::redirect(
                302,
                &self.server.url(&format!("/{REPO}/releases/tag/{tag}")),
            ),
        );
        self.server.answer(
            &at(release::SUMS),
            Answer::ok(format!(
                "{}  {ASSET}\n{}  nw-motion-windows-x86_64-setup.exe\n",
                super::super::receipt::hex(&sha(listed)),
                "00".repeat(32)
            )),
        );
        self.server
            .answer(&at(release::BUNDLE), Answer::ok(signed_for.to_owned()));
        let stored = format!("/assets/{version}");
        self.server
            .answer(&at(ASSET), Answer::redirect(302, &stored));
        self.server.answer(&stored, Answer::body(served));
    }

    fn publish(&self, version: &str, archive: &[u8]) {
        self.publish_as(
            version,
            archive,
            Body::Bytes(archive.to_vec()),
            &format!("signed {REPO} v{version}"),
        );
    }

    /// Only which release is the latest (nothing to download).
    fn publish_latest(&self, version: &str) {
        self.server.answer(
            &format!("/{REPO}/releases/latest"),
            Answer::redirect(
                302,
                &self.server.url(&format!("/{REPO}/releases/tag/v{version}")),
            ),
        );
    }

    fn start(&self, action: Action) -> String {
        run(
            Arc::clone(&self.host),
            Arc::clone(&self.installer),
            Arc::clone(&self.state),
            &self.jobs,
            OfficialPlugin::Motion,
            action,
            admin(),
        )
        .unwrap()
    }

    async fn wait(&self, job: &str) -> JobView {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let view = self.jobs.get(job).unwrap();
            if matches!(view.step, Step::Done | Step::Failed | Step::Cancelled) {
                return view;
            }
            assert!(Instant::now() < deadline, "the job did not end: {view:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn run(&self, action: Action) -> JobView {
        let job = self.start(action);
        self.wait(&job).await
    }

    /// The job failed with `code`; its message.
    async fn fails(&self, action: Action, code: &str) -> String {
        let view = self.run(action).await;
        assert_eq!(view.step, Step::Failed, "{view:?}");
        let error = view.error.unwrap();
        assert_eq!(error.code, code, "{}", error.message);
        error.message
    }

    /// Nothing of an install is left: no version, link, staging folder,
    /// unit file or download.
    fn nothing_installed(&self) {
        let left: Vec<String> = std::fs::read_dir(self.plugin_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        assert!(left.is_empty(), "left in the plugin folder: {left:?}");
        assert!(!self.unit_file().exists());
        self.no_downloads();
    }

    fn no_downloads(&self) {
        let left: Vec<PathBuf> = std::fs::read_dir(self.downloads())
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "downloads left: {left:?}");
    }

    async fn servers(&self) -> Vec<crate::plugin_host::PluginServer> {
        self.state.read().await.config.plugins.servers.clone()
    }

    /// The install, update and uninstall entries: (target, result, details).
    async fn installs_audited(&self) -> Vec<(String, &'static str, Value)> {
        let (audit, db) = {
            let st = self.state.read().await;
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
            .into_iter()
            .filter(|entry| entry.target.starts_with("plugins.official."))
            .map(|entry| {
                assert_eq!(entry.actor, "ann");
                assert_eq!(entry.action, "setting_changed");
                (
                    entry.target,
                    entry.result,
                    serde_json::from_str(&entry.details).unwrap(),
                )
            })
            .collect()
    }

    /// The settings changes an install, update or uninstall made (as a
    /// `plugins.set` request's are audited): (target, result, details).
    async fn settings_audited(&self) -> Vec<(String, &'static str, Value)> {
        let (audit, db) = {
            let st = self.state.read().await;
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
            .into_iter()
            .filter(|entry| !entry.target.starts_with("plugins.official."))
            .map(|entry| {
                let details: Value = serde_json::from_str(&entry.details).unwrap();
                (entry, details)
            })
            .filter(|(_, details)| details["by"] == BY_INSTALL)
            .map(|(entry, details)| {
                assert_eq!(entry.actor, "ann");
                assert_eq!(entry.action, "setting_changed");
                (entry.target, entry.result, details)
            })
            .collect()
    }

    async fn list(&self) -> Vec<super::super::PluginView> {
        list_with(&self.host, Some(&self.installer), &self.state, &self.jobs).await
    }

    /// A stored credential for server `id` approved with `key`; its file.
    async fn store_credential(&self, id: &str, key: &str) -> PathBuf {
        let config = self.state.read().await.config_path.clone();
        let path = credentials::path(&config, id, key).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"secret").unwrap();
        path
    }

    /// The servers' ids and the bindings' (server, camera), in memory.
    async fn plugin_settings(&self) -> (Vec<String>, Vec<(String, String)>) {
        let plugins = self.state.read().await.config.plugins.clone();
        ids_and_bindings(&serde_json::to_value(plugins).unwrap())
    }

    /// The same, as saved in `config.json`.
    fn saved_plugin_settings(&self) -> (Vec<String>, Vec<(String, String)>) {
        let saved: Value = serde_json::from_slice(&self.config_bytes()).unwrap();
        ids_and_bindings(&saved["plugins"])
    }

    /// After an install: a camera bound to the installed Motion (its key
    /// [`KEY`] approved, a credential stored), to Motion added at another
    /// address on this computer, and to Detect at its default address, both
    /// approved with credentials. Their credential files.
    async fn with_neighbours(&self) -> Neighbours {
        let lab = format!("unix:{}", self.dir.join("lab.sock").display());
        let detect = self.host.addresses.detect.clone();
        let camera = {
            let mut st = self.state.write().await;
            let camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://camera.invalid");
            let camera_id = camera.id.clone();
            st.config.cameras.push(camera);
            let approved = |byte: u8| nw_analytics_protocol::auth::Approval {
                public_key: key_of(byte),
                permissions: vec!["video".into(), "events".into()],
            };
            for (id, address, plugin_id, byte) in [
                ("motion-lab", lab, None, 6),
                ("nw.detect", detect, Some("nw.detect"), 7),
            ] {
                let server = crate::plugin_host::PluginServer {
                    id: id.into(),
                    address,
                    enabled: true,
                    approval: Some(approved(byte)),
                    credential_revision: 1,
                    plugin_id: plugin_id.map(Into::into),
                    managed: None,
                };
                st.config.plugins.servers.push(server);
            }
            for server in ["nw.motion", "motion-lab", "nw.detect"] {
                let binding = json!({"server": server, "camera_id": camera_id});
                let binding: crate::plugin_host::PluginBinding =
                    serde_json::from_value(binding).unwrap();
                st.config.plugins.bindings.push(binding);
            }
            st.save_config().unwrap();
            camera_id
        };
        Neighbours {
            camera,
            motion: self.store_credential("nw.motion", &key()).await,
            lab: self.store_credential("motion-lab", &key_of(6)).await,
            detect: self.store_credential("nw.detect", &key_of(7)).await,
        }
    }
}

struct Neighbours {
    camera: String,
    motion: PathBuf,
    lab: PathBuf,
    detect: PathBuf,
}

fn key_of(byte: u8) -> String {
    nw_analytics_sdk::identity::public_key(&SigningKey::from_bytes(&[byte; 32]))
}

/// `plugins` settings (as JSON): the servers' ids and the bindings' (server,
/// camera).
fn ids_and_bindings(plugins: &Value) -> (Vec<String>, Vec<(String, String)>) {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let servers = plugins["servers"].as_array().cloned().unwrap_or_default();
    let bindings = plugins["bindings"].as_array().cloned().unwrap_or_default();
    (
        servers.iter().map(|server| text(&server["id"])).collect(),
        bindings
            .iter()
            .map(|binding| (text(&binding["server"]), text(&binding["camera_id"])))
            .collect(),
    )
}

impl Drop for World {
    fn drop(&mut self) {
        *self.services.running.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn install_downloads_verifies_installs_and_enables() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    let program = program("0.3.2", RUNS);
    let archive = archive(&program);
    world.publish("0.3.2", &archive);

    let view = world.run(Action::Install).await;
    assert_eq!(view.step, Step::Done, "{view:?}");
    assert_eq!(view.approved, Some(true), "{view:?}");
    assert_eq!(view.server_id.as_deref(), Some("nw.motion"));
    assert_eq!(view.version.as_deref(), Some("0.3.2"));
    let size = archive.len() as u64;
    assert_eq!(
        view.progress,
        Some(Progress {
            done: size,
            total: Some(size)
        })
    );

    // The layout: the version folder with its receipt, `current` naming it.
    assert_eq!(world.current().as_deref(), Some("0.3.2"));
    let installed = world.plugin_dir().join("0.3.2/nw-motion/bin/nw-motion");
    assert_eq!(std::fs::read(&installed).unwrap(), program);
    assert_ne!(
        std::fs::metadata(&installed).unwrap().permissions().mode() & 0o111,
        0
    );
    let receipt = ReceiptStore::Linux {
        root: world.root.clone(),
    }
    .read(OfficialPlugin::Motion, Some("0.3.2"))
    .unwrap();
    assert_eq!(
        (
            receipt.plugin.as_str(),
            receipt.version.as_str(),
            receipt.tag.as_str(),
            receipt.asset.as_str()
        ),
        ("nw.motion", "0.3.2", "v0.3.2", ASSET)
    );
    assert_eq!(receipt.binary_hash(), Some(sha(&program)));
    assert_eq!(
        receipt.asset_sha256,
        super::super::receipt::hex(&sha(&archive))
    );
    let mut names: Vec<String> = std::fs::read_dir(world.plugin_dir())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["0.3.2", "current"], "no staging left");
    let private = std::fs::metadata(world.plugin_dir())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(private & 0o077, 0);

    // Its unit runs the program through `current`, and says it is ours.
    let unit = std::fs::read_to_string(world.unit_file()).unwrap();
    assert!(unit.starts_with(UNIT_MARKER), "{unit}");
    assert!(
        unit.contains(&format!(
            "ExecStart=\"{}\"",
            world
                .plugin_dir()
                .join("current/nw-motion/bin/nw-motion")
                .display()
        )),
        "{unit}"
    );
    assert_eq!(
        world.services.calls(),
        [
            "check".to_owned(),
            "daemon-reload".to_owned(),
            format!("enable {UNIT}"),
            format!("restart {UNIT}"),
        ]
    );
    world.no_downloads();

    // Added and approved, as Enable does.
    let [server] = world.servers().await.try_into().unwrap();
    assert_eq!(server.id, "nw.motion");
    assert_eq!(
        server.approval.map(|approval| approval.public_key),
        Some(key())
    );

    // The requests: the redirect, the checksums, the bundle, the file.
    let asked: Vec<(String, String)> = world.server.requests();
    let at = |file: &str| format!("/{REPO}/releases/download/v0.3.2/{file}");
    assert_eq!(
        asked,
        [
            ("HEAD".to_owned(), format!("/{REPO}/releases/latest")),
            ("GET".to_owned(), at(release::SUMS)),
            ("GET".to_owned(), at(release::BUNDLE)),
            ("GET".to_owned(), at(ASSET)),
            ("GET".to_owned(), "/assets/0.3.2".to_owned()),
        ]
    );

    let audited = world.installs_audited().await;
    assert_eq!(
        audited,
        [(
            "plugins.official.install".to_owned(),
            "ok",
            json!({"by": BY_INSTALL, "plugin": "nw.motion", "version": "0.3.2",
                   "previous_version": null, "error": null})
        )]
    );

    // The list shows NeuroWatch's copy, and the latest release it knows.
    let views = world.list().await;
    let motion = &views[0];
    let managed = motion.managed.as_ref().unwrap();
    assert_eq!(managed.version, "0.3.2");
    assert!(!managed.changed);
    assert_eq!(
        motion.installed.as_ref().unwrap().source,
        "recorder_managed"
    );
    assert_eq!(motion.latest.as_deref(), Some("0.3.2"));
    assert_eq!(motion.update_available, Some(false));
    assert!(motion.notice.is_none());

    // Installing again downloads nothing.
    world.server.clear_requests();
    let again = world.run(Action::Install).await;
    assert_eq!(again.step, Step::Done, "{again:?}");
    assert_eq!(again.approved, Some(true));
    assert_eq!(
        world.server.requests(),
        [("HEAD".to_owned(), format!("/{REPO}/releases/latest"))]
    );
    assert_eq!(world.installs_audited().await.len(), 1);
}

#[tokio::test]
async fn a_stalled_or_cancelled_download_leaves_nothing_behind() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    let config = world.config_bytes();
    let archive = archive(&program("0.3.2", RUNS));

    world.publish_as(
        "0.3.2",
        &archive,
        Body::Stall {
            first: archive[..archive.len() / 2].to_vec(),
            length: archive.len() as u64,
        },
        &format!("signed {REPO} v0.3.2"),
    );
    world.fails(Action::Install, release::DOWNLOAD_FAILED).await;
    world.nothing_installed();
    assert_eq!(world.config_bytes(), config);

    // Cancelled while downloading.
    let quarter = archive.len() / 4 + 1;
    world.publish_as(
        "0.3.2",
        &archive,
        Body::Slow {
            pieces: archive.chunks(quarter).map(<[u8]>::to_vec).collect(),
            pause: Duration::from_millis(300),
        },
        &format!("signed {REPO} v0.3.2"),
    );
    let job = world.start(Action::Install);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let view = world.jobs.get(&job).unwrap();
        if view.step == Step::Downloading && view.progress.is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "{view:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(world.jobs.cancel(&job));
    let view = world.wait(&job).await;
    assert_eq!(view.step, Step::Cancelled, "{view:?}");
    world.nothing_installed();
    assert_eq!(world.config_bytes(), config);
    assert!(world.services.calls().is_empty());

    // Nothing left in the way: it installs on the next try.
    world.publish("0.3.2", &archive);
    let view = world.run(Action::Install).await;
    assert_eq!(view.step, Step::Done, "{view:?}");
    assert_eq!(view.approved, Some(true));
}

#[tokio::test]
async fn a_copy_that_cannot_run_here_is_not_installed() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    let check =
        "echo 'nw-motion: version GLIBC_2.39 not found (required by nw-motion)' >&2; exit 1";
    world.publish("0.3.2", &archive(&program("0.3.2", check)));

    let message = world.fails(Action::Install, INSTALL_FAILED).await;
    assert!(message.contains("GLIBC_2.39"), "{message}");
    assert!(message.contains("cannot run on this computer"), "{message}");
    world.nothing_installed();
    assert!(world.servers().await.is_empty());
    let audited = world.installs_audited().await;
    assert_eq!(audited.len(), 1);
    assert_eq!(audited[0].1, "failed");
    assert_eq!(audited[0].2["error"], INSTALL_FAILED);
}

#[tokio::test]
async fn a_download_unlike_its_signed_release_is_refused() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    let good = archive(&program("0.3.2", RUNS));
    let other = archive(&program("0.3.2", "exit 0 # changed"));
    let signed = format!("signed {REPO} v0.3.2");

    // The file served is not the one the checksums list.
    world.publish_as("0.3.2", &good, Body::Bytes(other), &signed);
    let message = world.fails(Action::Install, release::VERIFY_FAILED).await;
    assert!(
        message.contains("does not match its signed checksum"),
        "{message}"
    );
    world.nothing_installed();

    // Signed for another release.
    world.publish_as(
        "0.3.2",
        &good,
        Body::Bytes(good.clone()),
        &format!("signed {REPO} v0.3.1"),
    );
    world
        .fails(Action::Install, release::IDENTITY_MISMATCH)
        .await;
    world.nothing_installed();

    // Not signed at all.
    world.server.forget(&format!(
        "/{REPO}/releases/download/v0.3.2/{}",
        release::BUNDLE
    ));
    world.fails(Action::Install, release::VERIFY_FAILED).await;

    // Older than NeuroWatch can use: nothing is downloaded.
    world.publish("0.2.0", &good);
    world.server.clear_requests();
    world.fails(Action::Install, INSTALL_FAILED).await;
    assert_eq!(world.server.requests().len(), 1);
    world.nothing_installed();
    assert!(world.servers().await.is_empty());
}

#[tokio::test]
async fn too_little_space_stops_before_anything_is_written() {
    let _serial = SERIAL.lock().await;
    fn tiny(_: &Path) -> Option<u64> {
        Some(1024 * 1024)
    }
    let world = World::with_free_space(tiny).await;
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    let message = world.fails(Action::Install, download_dir::DISK_FULL).await;
    assert!(message.contains("free disk space"), "{message}");
    world.nothing_installed();
}

#[tokio::test]
async fn updates_go_forward_and_back_when_the_new_version_does_not_start() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    // Nothing to update yet.
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    world
        .fails(Action::Update, crate::plugin_host::official::NOT_INSTALLED)
        .await;
    let view = world.run(Action::Install).await;
    assert_eq!(view.step, Step::Done, "{view:?}");

    // The same or an older release: up to date, nothing downloaded.
    world.server.clear_requests();
    world.fails(Action::Update, UP_TO_DATE).await;
    world.publish_latest("0.3.1");
    let message = world.fails(Action::Update, UP_TO_DATE).await;
    assert!(message.contains("0.3.2 is up to date"), "{message}");
    assert!(world
        .server
        .requests()
        .iter()
        .all(|(method, _)| method == "HEAD"));

    // A newer one replaces it; the old folder goes.
    world.publish("0.4.0", &archive(&program("0.4.0", RUNS)));
    let view = world.run(Action::Update).await;
    assert_eq!(view.step, Step::Done, "{view:?}");
    assert_eq!(view.approved, Some(true));
    assert_eq!(view.version.as_deref(), Some("0.4.0"));
    assert_eq!(world.current().as_deref(), Some("0.4.0"));
    assert!(!world.plugin_dir().join("0.3.2").exists());
    let answers =
        crate::plugin_host::official::hello(&world.host.addresses.motion, Duration::from_secs(2))
            .await
            .unwrap();
    assert_eq!(answers.version, "0.4.0");
    assert_eq!(
        world.list().await[0].managed.as_ref().unwrap().version,
        "0.4.0"
    );

    // One that does not start: the version before runs again.
    world.services.broken.lock().unwrap().push("0.5.0".into());
    world.publish("0.5.0", &archive(&program("0.5.0", RUNS)));
    let message = world
        .fails(Action::Update, crate::plugin_host::official::DID_NOT_START)
        .await;
    assert!(message.contains("version 0.4.0 runs again"), "{message}");
    assert!(
        message.contains(&format!("systemctl --user status {UNIT}")),
        "{message}"
    );
    assert_eq!(world.current().as_deref(), Some("0.4.0"));
    assert!(!world.plugin_dir().join("0.5.0").exists());
    let answers =
        crate::plugin_host::official::hello(&world.host.addresses.motion, Duration::from_secs(2))
            .await
            .unwrap();
    assert_eq!(answers.version, "0.4.0");

    let audited = world.installs_audited().await;
    let updates: Vec<(&str, &Value)> = audited
        .iter()
        .filter(|(target, ..)| target == "plugins.official.update")
        .map(|(_, result, details)| (*result, details))
        .collect();
    assert_eq!(updates.len(), 2, "{audited:?}");
    assert_eq!(updates[0].0, "ok");
    assert_eq!(updates[0].1["version"], "0.4.0");
    assert_eq!(updates[0].1["previous_version"], "0.3.2");
    // The 0.5.0 copy was installed (then taken back when it did not start).
    assert_eq!(updates[1].1["version"], "0.5.0");
}

#[tokio::test]
async fn the_linux_packages_copy_is_left_to_the_package_manager() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    world.install_package();
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));

    let message = world.fails(Action::Install, ALREADY_INSTALLED).await;
    assert!(message.contains("Enable"), "{message}");
    world.fails(Action::Update, NOT_MANAGED).await;
    let message = world.fails(Action::Uninstall, NOT_MANAGED).await;
    assert!(message.contains("package manager"), "{message}");
    // Nothing was asked of GitHub, nothing installed.
    assert!(world.server.requests().is_empty());
    world.nothing_installed();
    assert!(world.services.calls().is_empty());
}

#[tokio::test]
async fn a_service_file_neurowatch_did_not_write_is_never_replaced() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    let theirs = "[Service]\nExecStart=/usr/local/bin/nw-motion\n";
    std::fs::create_dir_all(world.dir.join("units")).unwrap();
    std::fs::write(world.unit_file(), theirs).unwrap();
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));

    let message = world.fails(Action::Install, INSTALL_FAILED).await;
    assert!(message.contains("did not write"), "{message}");
    assert_eq!(std::fs::read_to_string(world.unit_file()).unwrap(), theirs);
    // No version folder left behind, nothing switched.
    assert_eq!(world.current(), None);
    assert!(!world.plugin_dir().join("0.3.2").exists());
    world.no_downloads();
}

#[tokio::test]
async fn uninstall_removes_only_neurowatchs_copy() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    world
        .fails(
            Action::Uninstall,
            crate::plugin_host::official::NOT_INSTALLED,
        )
        .await;
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    assert_eq!(world.run(Action::Install).await.step, Step::Done);

    // The package installed later: both are reported.
    world.install_package();
    let views = world.list().await;
    let notice = views[0].notice.as_deref().unwrap();
    assert!(notice.contains("installed twice"), "{notice}");

    let config = world.config_bytes();
    let calls_before = world.services.calls().len();
    world.server.clear_requests();
    let view = world.run(Action::Uninstall).await;
    assert_eq!(view.step, Step::Done, "{view:?}");
    assert_eq!((view.server_id, view.approved), (None, None));
    world.nothing_installed();
    assert!(!world.plugin_dir().exists());
    assert_eq!(
        world.services.calls()[calls_before..],
        [format!("disable --now {UNIT}"), "daemon-reload".to_owned()]
    );
    // The package, the configuration (the plugin and its approval: the
    // package's copy still answers at that address) and the network:
    // untouched.
    assert!(world.dir.join("pkg/opt/nw-motion/bin/nw-motion").is_file());
    assert_eq!(world.config_bytes(), config);
    assert_eq!(world.servers().await.len(), 1);
    assert!(world.server.requests().is_empty());

    let audited = world.installs_audited().await;
    assert_eq!(
        audited.last().unwrap(),
        &(
            "plugins.official.uninstall".to_owned(),
            "ok",
            json!({"by": BY_INSTALL, "plugin": "nw.motion", "version": "0.3.2",
                   "previous_version": null, "error": null})
        )
    );
    assert!(world.settings_audited().await.is_empty());
    assert!(world.list().await[0].notice.is_none());
    world.fails(Action::Uninstall, NOT_MANAGED).await;
}

#[tokio::test]
async fn uninstall_removes_the_plugin_from_the_settings_and_nothing_else() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    assert_eq!(world.run(Action::Install).await.step, Step::Done);
    let neighbours = world.with_neighbours().await;
    let camera = neighbours.camera.clone();
    let bound = |server: &str| (server.to_owned(), camera.clone());
    assert_eq!(
        world.plugin_settings().await,
        (
            vec![
                "nw.motion".to_owned(),
                "motion-lab".to_owned(),
                "nw.detect".to_owned(),
            ],
            vec![bound("nw.motion"), bound("motion-lab"), bound("nw.detect")]
        )
    );

    let view = world.run(Action::Uninstall).await;
    assert_eq!(view.step, Step::Done, "{view:?}");
    world.nothing_installed();

    // The server at Motion's default address, its approval and its binding
    // are gone, in memory and on disk; its credential is forgotten. Motion at
    // another address and Detect keep theirs.
    let kept = (
        vec!["motion-lab".to_owned(), "nw.detect".to_owned()],
        vec![bound("motion-lab"), bound("nw.detect")],
    );
    assert_eq!(world.plugin_settings().await, kept);
    assert_eq!(world.saved_plugin_settings(), kept);
    let servers = world.servers().await;
    assert!(servers.iter().all(|server| server.approval.is_some()));
    assert!(!neighbours.motion.exists());
    assert!(neighbours.lab.is_file());
    assert!(neighbours.detect.is_file());
    assert!(world.list().await[0].server_id.is_none());

    // The files' entry first, then the settings change, as `plugins.set`'s
    // is recorded, both as the user who chose Uninstall.
    assert_eq!(
        world.installs_audited().await.last().unwrap(),
        &(
            "plugins.official.uninstall".to_owned(),
            "ok",
            json!({"by": BY_INSTALL, "plugin": "nw.motion", "version": "0.3.2",
                   "previous_version": null, "error": null})
        )
    );
    let changes = world.settings_audited().await;
    let targets: Vec<(&str, &str)> = changes
        .iter()
        .map(|(target, result, _)| (target.as_str(), *result))
        .collect();
    assert_eq!(
        targets,
        [("plugins.bindings", "ok"), ("plugins.servers", "ok")]
    );
    let ids = |servers: &Value| -> Vec<String> {
        servers
            .as_array()
            .unwrap()
            .iter()
            .map(|server| server["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let servers_entry = &changes[1].2;
    assert_eq!(
        ids(&servers_entry["old"]),
        ["nw.motion", "motion-lab", "nw.detect"]
    );
    assert_eq!(ids(&servers_entry["new"]), ["motion-lab", "nw.detect"]);
}

#[tokio::test]
async fn a_credential_that_cannot_be_forgotten_is_reported() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    assert_eq!(world.run(Action::Install).await.step, Step::Done);
    let neighbours = world.with_neighbours().await;
    // Where the credential is kept, a folder that cannot be removed as a file.
    std::fs::remove_file(&neighbours.motion).unwrap();
    std::fs::create_dir_all(neighbours.motion.join("inside")).unwrap();

    let message = world
        .fails(
            Action::Uninstall,
            crate::plugin_host::official::CREDENTIAL_NOT_REMOVED,
        )
        .await;
    assert!(
        message.contains("credential could not be removed"),
        "{message}"
    );
    // The settings were saved without it all the same, and audited so.
    let (servers, _) = world.saved_plugin_settings();
    assert_eq!(servers, ["motion-lab", "nw.detect"]);
    let changes = world.settings_audited().await;
    assert!(
        changes.iter().all(|(_, result, _)| *result == "ok"),
        "{changes:?}"
    );
    assert_eq!(changes.len(), 2, "{changes:?}");
}

#[tokio::test]
async fn a_copy_that_could_not_be_removed_keeps_its_settings() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    assert_eq!(world.run(Action::Install).await.step, Step::Done);
    let neighbours = world.with_neighbours().await;
    let settings = world.plugin_settings().await;
    let config = world.config_bytes();

    world.services.refuse_stop.store(true, Ordering::Release);
    let message = world.fails(Action::Uninstall, INSTALL_FAILED).await;
    assert!(message.contains("could not be stopped"), "{message}");
    assert!(world.plugin_dir().join("0.3.2").exists());
    assert_eq!(world.plugin_settings().await, settings);
    assert_eq!(world.config_bytes(), config);
    assert!(neighbours.motion.is_file());
    assert_eq!(
        world.installs_audited().await.last().unwrap().2["error"],
        INSTALL_FAILED
    );
    assert!(world.settings_audited().await.is_empty());
}

#[tokio::test]
async fn a_bundled_era_server_at_the_address_goes_too_and_a_failed_save_puts_it_back() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    assert_eq!(world.run(Action::Install).await.step, Step::Done);
    let neighbours = world.with_neighbours().await;
    // The server at Motion's address keeps its bundled-era id.
    {
        let mut st = world.state.write().await;
        let plugins = &mut st.config.plugins;
        for server in &mut plugins.servers {
            if server.id == "nw.motion" {
                server.id = crate::plugin_host::legacy_motion::ID.into();
            }
        }
        for binding in &mut plugins.bindings {
            if binding.server == "nw.motion" {
                binding.server = crate::plugin_host::legacy_motion::ID.into();
            }
        }
        st.save_config().unwrap();
    }
    let legacy = world
        .store_credential(crate::plugin_host::legacy_motion::ID, &key())
        .await;
    let settings = world.plugin_settings().await;
    let config = world.config_bytes();

    // The configuration cannot be written: its temporary file is a folder.
    let blocker = PathBuf::from(format!("{}.tmp", world.dir.join("config.json").display()));
    std::fs::create_dir_all(&blocker).unwrap();
    let message = world
        .fails(Action::Uninstall, crate::plugin_host::official::SAVE_FAILED)
        .await;
    assert!(message.contains("was uninstalled"), "{message}");
    assert!(message.contains("Plugins page"), "{message}");
    // The copy is gone; the settings are as they were.
    world.nothing_installed();
    assert_eq!(world.plugin_settings().await, settings);
    assert_eq!(world.config_bytes(), config);
    assert!(legacy.is_file());
    assert!(neighbours.lab.is_file());
    let changes = world.settings_audited().await;
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(
        (changes[0].0.as_str(), changes[0].1),
        ("plugins.set", "failed")
    );

    // Once it can be saved, the server goes whatever its id, with its
    // binding and credential (the copy is gone, so this is Uninstall's last
    // step on its own).
    std::fs::remove_dir(&blocker).unwrap();
    let job = world
        .jobs
        .begin(OfficialPlugin::Motion, Action::Uninstall.name())
        .unwrap();
    let caller = admin();
    let cx = Job {
        host: &world.host,
        installer: &world.installer,
        state: &world.state,
        jobs: &world.jobs,
        plugin: OfficialPlugin::Motion,
        job: &job,
        caller: &caller,
    };
    remove_server(&cx).await.unwrap();
    let camera = neighbours.camera.clone();
    let kept = (
        vec!["motion-lab".to_owned(), "nw.detect".to_owned()],
        vec![
            ("motion-lab".to_owned(), camera.clone()),
            ("nw.detect".to_owned(), camera),
        ],
    );
    assert_eq!(world.plugin_settings().await, kept);
    assert_eq!(world.saved_plugin_settings(), kept);
    assert!(!legacy.exists());
    assert!(neighbours.lab.is_file());
    assert!(neighbours.detect.is_file());
    assert_eq!(world.settings_audited().await.len(), 3);
}

#[tokio::test]
async fn the_update_check_asks_for_the_latest_release_only() {
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    // Nothing installed.
    world.publish_latest("0.4.0");
    let checked = check_update(
        &world.host,
        &world.installer,
        &world.jobs,
        OfficialPlugin::Motion,
    )
    .await
    .unwrap();
    assert_eq!(
        checked,
        UpdateCheck {
            latest: "0.4.0".into(),
            installed: None,
            newer: false
        }
    );

    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    assert_eq!(world.run(Action::Install).await.step, Step::Done);
    world.publish_latest("0.4.0");
    world.server.clear_requests();
    let checked = check_update(
        &world.host,
        &world.installer,
        &world.jobs,
        OfficialPlugin::Motion,
    )
    .await
    .unwrap();
    assert_eq!(
        checked,
        UpdateCheck {
            latest: "0.4.0".into(),
            installed: Some("0.3.2".into()),
            newer: true
        }
    );
    assert_eq!(
        serde_json::to_value(&checked).unwrap(),
        json!({"latest": "0.4.0", "installed": "0.3.2", "newer": true})
    );
    assert_eq!(
        world.server.requests(),
        [("HEAD".to_owned(), format!("/{REPO}/releases/latest"))]
    );
    // The list shows it without asking again.
    let views = world.list().await;
    assert_eq!(views[0].latest.as_deref(), Some("0.4.0"));
    assert_eq!(views[0].update_available, Some(true));
    assert_eq!(views[1].latest, None);
    assert_eq!(world.server.requests().len(), 1);

    world.publish_latest("0.3.2");
    let checked = check_update(
        &world.host,
        &world.installer,
        &world.jobs,
        OfficialPlugin::Motion,
    )
    .await
    .unwrap();
    assert!(!checked.newer);
    assert_eq!(world.list().await[0].update_available, Some(false));
}

/// Through the IPC handler, as a client calls it.
#[tokio::test]
async fn the_ipc_methods_install_check_and_uninstall() {
    use crate::ipc::plugins_handler::PluginsHandler;
    let _serial = SERIAL.lock().await;
    let world = World::new().await;
    world.publish("0.3.2", &archive(&program("0.3.2", RUNS)));
    let handler = &PluginsHandler::with_official_installer(
        Arc::clone(&world.state),
        world.host(),
        world.installer(),
    );
    let call = move |method: &'static str, params: Value| async move {
        let caller = admin();
        let answer = handler.dispatch_as(method, &params, &caller).await;
        answer
    };
    let call = &call;
    let finish = move |job: String| async move {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let view = call("plugins.official.job", json!({ "job": &job }))
                .await
                .unwrap();
            if ["done", "failed", "cancelled"].contains(&view["step"].as_str().unwrap()) {
                return view;
            }
            assert!(Instant::now() < deadline, "{view}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    let started = call(
        "plugins.official.run",
        json!({"plugin": "nw.motion", "action": "install"}),
    )
    .await
    .unwrap();
    let view = finish(started["job"].as_str().unwrap().to_owned()).await;
    assert_eq!(view["step"], "done", "{view}");
    assert_eq!(view["approved"], true);
    assert_eq!(view["version"], "0.3.2");
    assert_eq!(view["action"], "install");

    let checked = call(
        "plugins.official.check_update",
        json!({"plugin": "nw.motion"}),
    )
    .await
    .unwrap();
    assert_eq!(
        checked,
        json!({"latest": "0.3.2", "installed": "0.3.2", "newer": false})
    );
    let listed = call("plugins.official.list", json!({})).await.unwrap();
    let motion = &listed["plugins"][0];
    assert_eq!(motion["managed"]["version"], "0.3.2");
    assert_eq!(motion["managed"]["changed"], false);
    assert_eq!(motion["installed"]["source"], "recorder_managed");
    assert_eq!(motion["latest"], "0.3.2");
    assert_eq!(motion["update_available"], false);

    let error = call(
        "plugins.official.check_update",
        json!({"plugin": "nw.counter"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "not_found");
    let error = call(
        "plugins.official.run",
        json!({"plugin": "nw.motion", "action": "reinstall"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "invalid_action");

    let started = call(
        "plugins.official.run",
        json!({"plugin": "nw.motion", "action": "uninstall"}),
    )
    .await
    .unwrap();
    let view = finish(started["job"].as_str().unwrap().to_owned()).await;
    assert_eq!(view["step"], "done", "{view}");
    assert_eq!(view["action"], "uninstall");
    assert!(!world.plugin_dir().exists());
    let settings = call("plugins.get", json!({})).await.unwrap();
    assert_eq!(settings["servers"], json!([]), "{settings}");
}
