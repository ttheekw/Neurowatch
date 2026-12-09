//! End to end: a camera over `rtsps://` with self-signed certificates, through
//! the recorder's own requests (`camera.test`, `camera.certificate.*`,
//! `camera.update`) and the config file.
//!
//! Needs an RTSPS server and a stream to serve, so it is ignored by default:
//!
//! ```text
//! NW_MEDIAMTX=/path/to/mediamtx cargo test -p nw-backend --lib rtsps_smoke -- --ignored --nocapture
//! ```
//!
//! `NW_MEDIAMTX` is a MediaMTX binary (1.x, which serves RTSPS with
//! `rtspEncryption`); `ffmpeg` with libx264 on the PATH publishes a test
//! picture to it. Without `NW_MEDIAMTX` the test says so and passes.
//! Everything it writes goes to a temporary folder, removed at the end.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer::prelude::*;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::camera_tls::fingerprint;
use crate::config::AppConfig;
use crate::ipc::handler::RpcHandler;
use crate::pipeline::hwaccel::HwAccelKind;
use crate::stats::test_support::{StaticCameras, StaticGpu, StaticIpc, StaticSystem};
use crate::stats::PerformanceAggregator;
use crate::viewer::capabilities::ViewerCapabilities;
use crate::viewer::ViewerManager;

const CAMERA: &str = "rtsps-smoke-camera";

/// A MediaMTX serving RTSP (for the publisher) and RTSPS (for the recorder)
/// with one certificate, and an ffmpeg publishing to it.
struct Server {
    mediamtx: Child,
    publisher: Child,
}

impl Server {
    fn start(binary: &str, dir: &Path, ports: (u16, u16), certificate: &str) -> Self {
        let config = dir.join(format!("mediamtx-{certificate}.yml"));
        std::fs::write(
            &config,
            format!(
                "logLevel: warn\n\
                 rtmp: no\nhls: no\nwebrtc: no\nsrt: no\napi: no\nmetrics: no\n\
                 rtspTransports: [tcp]\n\
                 rtspEncryption: \"optional\"\n\
                 rtspAddress: 127.0.0.1:{}\n\
                 rtspsAddress: 127.0.0.1:{}\n\
                 rtspServerKey: {}\n\
                 rtspServerCert: {}\n\
                 paths:\n  all_others:\n",
                ports.0,
                ports.1,
                dir.join(format!("{certificate}.key")).display(),
                dir.join(format!("{certificate}.crt")).display(),
            ),
        )
        .unwrap();
        // It writes files of its own into its working folder.
        let mediamtx = Command::new(binary)
            .arg(&config)
            .current_dir(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("MediaMTX starts");
        wait_for_port(ports.0);
        let publisher = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi"])
            .args(["-i", "testsrc=size=320x240:rate=10"])
            .args([
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-preset",
                "ultrafast",
            ])
            .args(["-tune", "zerolatency", "-g", "10"])
            .args(["-f", "rtsp", "-rtsp_transport", "tcp"])
            .arg(format!("rtsp://127.0.0.1:{}/cam", ports.0))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("ffmpeg starts");
        // The stream is ready once its first keyframes reached the server.
        std::thread::sleep(Duration::from_secs(3));
        Self {
            mediamtx,
            publisher,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for child in [&mut self.publisher, &mut self.mediamtx] {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The test's temporary folder, removed however the test ends.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wait_for_port(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            Instant::now() < deadline,
            "the server never listened on {port}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A fresh self-signed certificate and key in `dir` as `<name>.crt` and
/// `<name>.key`; its fingerprint.
fn self_signed(dir: &Path, name: &str) -> String {
    let made = rcgen::generate_simple_self_signed(vec!["camera.local".to_owned()]).unwrap();
    std::fs::write(dir.join(format!("{name}.crt")), made.cert.pem()).unwrap();
    std::fs::write(
        dir.join(format!("{name}.key")),
        made.key_pair.serialize_pem(),
    )
    .unwrap();
    fingerprint(made.cert.der())
}

fn handler(state: &Arc<RwLock<AppState>>) -> RpcHandler {
    let viewers = Arc::new(ViewerManager::new(
        HwAccelKind::Software,
        ViewerCapabilities::unavailable("no_overlay_sink"),
    ));
    let aggregator = Arc::new(PerformanceAggregator::new(
        Arc::new(StaticSystem(nw_core::stats::ProcessMetrics {
            cpu_percent: 0.0,
            rss_bytes: 0,
            memory_percent: 0.0,
            system_cpu_percent: None,
            system_memory_percent: None,
            network: None,
            siblings: vec![],
        })),
        Arc::new(StaticGpu(nw_core::stats::GpuStatus::unavailable("test"))),
        Arc::new(StaticIpc(nw_core::stats::IpcMetrics::default())),
        Arc::new(StaticCameras(std::sync::Mutex::new(vec![]))),
    ));
    RpcHandler::new(Arc::clone(state), viewers, aggregator)
}

async fn call(handler: &RpcHandler, method: &str, params: Value) -> Value {
    let reply = handler
        .dispatch(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await;
    reply.get("result").cloned().unwrap_or(reply)
}

/// Connect as the code before certificate trust existed did: an `rtspsrc`
/// with nothing answering `accept-certificate`.
fn connect_unguarded(url: &str) -> Result<(), String> {
    let pipeline = gstreamer::parse::launch(&crate::pipeline::encoded_probe_pipeline_str(url))
        .unwrap()
        .downcast::<gstreamer::Pipeline>()
        .unwrap();
    let sink = pipeline
        .by_name("probe_sink")
        .and_then(|sink| sink.downcast::<gstreamer_app::AppSink>().ok())
        .unwrap();
    pipeline.set_state(gstreamer::State::Playing).unwrap();
    let bus = pipeline.bus().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let outcome = loop {
        if sink
            .try_pull_sample(gstreamer::ClockTime::from_mseconds(100))
            .is_some()
        {
            break Ok(());
        }
        if let Some(message) = bus.pop_filtered(&[gstreamer::MessageType::Error]) {
            if let gstreamer::MessageView::Error(error) = message.view() {
                break Err(format!(
                    "{}: {}",
                    error.error(),
                    error.debug().unwrap_or_default()
                ));
            }
        }
        if Instant::now() > deadline {
            break Err("timed out".into());
        }
    };
    let _ = pipeline.set_state(gstreamer::State::Null);
    outcome
}

fn saved_pin(path: &Path) -> Option<String> {
    AppConfig::load_or_default(path)
        .unwrap()
        .cameras
        .into_iter()
        .find(|camera| camera.id == CAMERA)
        .and_then(|camera| camera.tls.pinned_sha256)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs NW_MEDIAMTX (a MediaMTX binary) and ffmpeg"]
async fn a_self_signed_camera_is_trusted_on_first_use_refused_when_changed_and_restored() {
    let Ok(binary) = std::env::var("NW_MEDIAMTX") else {
        eprintln!("skipped: set NW_MEDIAMTX to a MediaMTX binary");
        return;
    };
    gstreamer::init().unwrap();
    let temp =
        TempDir(std::env::temp_dir().join(format!("nw-rtsps-smoke-{}", uuid::Uuid::new_v4())));
    let dir = temp.0.clone();
    std::fs::create_dir_all(&dir).unwrap();
    let first = self_signed(&dir, "first");
    let second = self_signed(&dir, "second");
    let ports = (free_port(), free_port());
    let url = format!("rtsps://127.0.0.1:{}/cam", ports.1);
    let config_path = dir.join("config.json");
    let mut config = AppConfig::default();
    let mut camera = nw_core::camera::CameraConfig::new("Smoke", url.clone());
    camera.id = CAMERA.into();
    config.cameras.push(camera);
    config.save(&config_path).unwrap();
    let state = Arc::new(RwLock::new(AppState::new(
        config,
        config_path.clone(),
        HwAccelKind::Software,
    )));
    let handler = handler(&state);
    let test = || call(&handler, "camera.test", json!({"url": url}));
    let status = || call(&handler, "camera.certificate.status", json!({"id": CAMERA}));

    let server = Server::start(&binary, &dir, ports, "first");
    // (a) Before: a self-signed certificate is refused.
    let before = connect_unguarded(&url);
    assert!(before.is_err(), "{before:?}");

    // (b) First connection: accepted, pinned, saved with the camera.
    let first_use = test().await;
    assert_eq!(first_use["ok"], json!(true), "{first_use}");
    assert_eq!(status().await["pinned_sha256"], json!(first));
    state.write().await.save_certificate_pins();
    assert_eq!(saved_pin(&config_path), Some(first.clone()));
    assert_eq!(
        test().await["ok"],
        json!(true),
        "the pinned certificate connects"
    );

    // (c) Another certificate: refused, said plainly, the pin kept.
    drop(server);
    let server = Server::start(&binary, &dir, ports, "second");
    let changed = test().await;
    assert_eq!(changed["ok"], json!(false), "{changed}");
    assert_eq!(
        changed["error"],
        json!(crate::camera_tls::CERTIFICATE_CHANGED_MESSAGE)
    );
    let now = status().await;
    assert_eq!(now["pinned_sha256"], json!(first));
    assert_eq!(now["rejected_sha256"], json!(second));
    assert_eq!(saved_pin(&config_path), Some(first.clone()));

    // (d) Accept the new certificate: pinned, saved, connects.
    let accepted = call(
        &handler,
        "camera.certificate.accept",
        json!({"id": CAMERA, "sha256": second}),
    )
    .await;
    assert_eq!(accepted["pinned_sha256"], json!(second), "{accepted}");
    assert_eq!(saved_pin(&config_path), Some(second.clone()));
    assert_eq!(test().await["ok"], json!(true));

    // (d) Or reset: the next connection pins the certificate shown then.
    drop(server);
    let server = Server::start(&binary, &dir, ports, "first");
    assert_eq!(
        test().await["ok"],
        json!(false),
        "the first is no longer pinned"
    );
    let reset = call(&handler, "camera.certificate.reset", json!({"id": CAMERA})).await;
    assert_eq!(reset["pinned_sha256"], Value::Null, "{reset}");
    assert_eq!(saved_pin(&config_path), None);
    let after_reset = test().await;
    assert_eq!(after_reset["ok"], json!(true), "{after_reset}");
    assert_eq!(status().await["pinned_sha256"], json!(first));

    // (e) Skipping the check: any certificate, nothing pinned or replaced.
    drop(server);
    let server = Server::start(&binary, &dir, ports, "second");
    let mut skip = serde_json::to_value(&state.read().await.config.cameras[0]).unwrap();
    skip["tls"] = json!({"skip_check": true});
    let updated = call(&handler, "camera.update", skip).await;
    assert_eq!(updated["tls"]["skip_check"], json!(true), "{updated}");
    let skipped = test().await;
    assert_eq!(skipped["ok"], json!(true), "{skipped}");
    let now = status().await;
    assert_eq!(now["pinned_sha256"], json!(first), "kept, not replaced");
    assert_eq!(now["rejected_sha256"], Value::Null);

    drop(server);
    state.write().await.stop_all();
    crate::camera_tls::forget(CAMERA);
}
