use super::*;
use crate::app_state::AppState;
use crate::cloud::cloud_handler::CloudHandler;
use crate::cloud::link::{CloudNode, CloudOptions};
use crate::config::AppConfig;
use crate::pipeline::hwaccel::HwAccelKind;
use crate::stats::test_support::{StaticCameras, StaticGpu, StaticIpc, StaticSystem};
use crate::stats::{IpcMetricsSource, PerformanceAggregator};
use crate::viewer::capabilities::ViewerCapabilities;
use crate::viewer::ViewerManager;
use nw_core::stats::GpuStatus;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::RwLock;

struct Fixture {
    root: PathBuf,
    state: Arc<RwLock<AppState>>,
    handler: Arc<RpcHandler>,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("nw-ipc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            root.join("config.json"),
            HwAccelKind::Software,
        )));
        let viewer = Arc::new(ViewerManager::new(
            HwAccelKind::Software,
            ViewerCapabilities::unavailable("test"),
        ));
        let stats = Arc::new(PerformanceAggregator::new(
            Arc::new(StaticSystem(Default::default())),
            Arc::new(StaticGpu(GpuStatus::unavailable("test"))),
            Arc::new(StaticIpc(Default::default())),
            Arc::new(StaticCameras(Mutex::new(vec![]))),
        ));
        let node = CloudNode::open_with_options(
            root.join("cloud"),
            CloudOptions {
                endpoint: None,
                ..CloudOptions::default()
            },
        )
        .unwrap();
        let handler = Arc::new(
            RpcHandler::new(Arc::clone(&state), viewer, stats)
                .with_cloud(Arc::new(CloudHandler::new(node))),
        );
        Self {
            root,
            state,
            handler,
        }
    }

    async fn exchange(
        &self,
        input: &[u8],
        admission: Admission,
    ) -> (Vec<Value>, IpcMetricsRecorder, anyhow::Result<()>) {
        exchange_with(&self.handler, input, admission).await
    }
}

/// Sends `input` on one connection to `handler` and reads every reply line
/// until the server closes it.
async fn exchange_with(
    handler: &Arc<RpcHandler>,
    input: &[u8],
    admission: Admission,
) -> (Vec<Value>, IpcMetricsRecorder, anyhow::Result<()>) {
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let metrics = IpcMetricsRecorder::new();
    let task = tokio::spawn(handle_connection(
        server,
        Arc::clone(handler),
        metrics.handle(),
        admission,
        None,
    ));
    // A refused peer is disconnected: what it sends after that may not arrive.
    let _ = client.write_all(input).await;
    let _ = client.shutdown().await;
    let mut output = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_to_string(&mut output))
        .await
        .expect("IPC connection must finish")
        .unwrap();
    let result = task.await.unwrap();
    let responses = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(metrics.snapshot().bytes_out_total, output.len() as u64);
    (responses, metrics, result)
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn connection_frames_multiple_requests_and_records_only_nonempty_lines() {
    let fixture = Fixture::new();
    let first = json!({"jsonrpc":"2.0", "id":7, "method":"system.status"}).to_string();
    let second = json!({"jsonrpc":"2.0", "id":"next", "method":"unknown"}).to_string();
    let input = format!("\n{first}\n\n{second}\n");
    let (replies, metrics, result) = fixture.exchange(input.as_bytes(), Admission::Peer).await;
    result.unwrap();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 7);
    assert!(replies[0]["result"]["pid"].is_number());
    assert_eq!(replies[1]["id"], "next");
    assert_eq!(replies[1]["error"]["code"], -32601);
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.requests_total, 2);
    assert_eq!(snapshot.bytes_in_total, (first.len() + second.len()) as u64);
    assert_eq!(snapshot.inflight, 0);
    assert_eq!(snapshot.drops_total, 0);
}

#[tokio::test]
async fn a_request_line_without_an_end_is_refused_at_its_limit() {
    // Checklist "Recorder local": IPC lines were unbounded.
    let mut short: &[u8] = b"abc\ndef";
    assert_eq!(
        read_request_line(&mut short, 8).await.unwrap().as_deref(),
        Some("abc")
    );
    assert_eq!(
        read_request_line(&mut short, 8).await.unwrap().as_deref(),
        Some("def")
    );
    assert!(read_request_line(&mut short, 8).await.unwrap().is_none());
    let mut exact: &[u8] = b"12345678\n";
    assert_eq!(
        read_request_line(&mut exact, 8).await.unwrap().as_deref(),
        Some("12345678")
    );
    let mut long: &[u8] = b"123456789";
    assert!(read_request_line(&mut long, 8).await.is_err());
    let endless = vec![b'x'; MAX_REQUEST_LINE + 10];
    let mut endless: &[u8] = &endless;
    assert!(read_request_line(&mut endless, MAX_REQUEST_LINE)
        .await
        .is_err());
}

#[tokio::test]
async fn malformed_json_closes_the_connection_and_releases_the_request_span() {
    let fixture = Fixture::new();
    let (replies, metrics, result) = fixture.exchange(b"{invalid json}\n", Admission::Peer).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("Malformed JSON-RPC"));
    assert!(replies.is_empty());
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.requests_total, 1);
    assert_eq!(snapshot.drops_total, 1);
    assert_eq!(snapshot.inflight, 0);
}

fn token_admission() -> Admission {
    Admission::Token(Some("secret".into()))
}

fn line(id: usize, method: &str, auth: &Value) -> String {
    let mut request = json!({"jsonrpc":"2.0", "id": id, "method": method, "params": {}});
    if !auth.is_null() {
        request["auth"] = auth.clone();
    }
    format!("{request}\n")
}

fn assert_refused(reply: &Value, id: usize) {
    assert_eq!(reply["id"], id, "{reply}");
    assert_eq!(reply["error"]["code"], LOCAL_TOKEN_REQUIRED, "{reply}");
    assert_eq!(reply["error"]["message"], TOKEN_REFUSAL, "{reply}");
    assert!(reply.get("result").is_none(), "{reply}");
    assert!(
        reply["error"].get("data").is_none(),
        "nothing more is said: {reply}"
    );
}

use super::super::handler::LOCAL_TOKEN_REQUIRED;

#[tokio::test]
async fn tcp_requests_without_this_users_token_are_refused() {
    let fixture = Fixture::new();
    let bad_tokens = [
        Value::Null,
        json!(""),
        json!("wrong"),
        json!("secre"),
        json!("secret "),
        json!("SECRET"),
        json!(7),
        json!(["secret"]),
        json!({"token": "secret"}),
    ];
    for method in [
        "system.status",
        "system.capabilities",
        "camera.list",
        "config.get",
        "system.shutdown",
        "cloud.status",
        "no.such.method",
    ] {
        for auth in &bad_tokens {
            // The refused line, then one with the right token that is never read.
            let input = format!(
                "{}{}",
                line(1, method, auth),
                line(2, method, &json!("secret"))
            );
            let (replies, metrics, result) =
                fixture.exchange(input.as_bytes(), token_admission()).await;
            result.unwrap();
            assert_eq!(replies.len(), 2, "{method} {auth}");
            assert_refused(&replies[0], 1);
            // The next request on the connection is checked on its own.
            assert_eq!(replies[1]["id"], 2);
            assert_ne!(
                replies[1]["error"]["code"], LOCAL_TOKEN_REQUIRED,
                "{method}: {}",
                replies[1]
            );
            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.inflight, 0);
            assert_eq!(snapshot.drops_total, 0);
        }
    }
    // The token in the parameters does not count either.
    let input = format!(
        "{}\n",
        json!({"id": 3, "method": "camera.list", "params": {"auth": "secret"}})
    );
    let (replies, _, _) = fixture.exchange(input.as_bytes(), token_admission()).await;
    assert_refused(&replies[0], 3);
}

#[tokio::test]
async fn each_tcp_request_needs_the_token_not_only_the_first() {
    let fixture = Fixture::new();
    let input = format!(
        "{}{}{}{}",
        line(1, "system.status", &json!("secret")),
        line(2, "cloud.status", &json!("secret")),
        line(3, "camera.list", &Value::Null),
        line(4, "system.status", &json!("secret")),
    );
    let (replies, _, result) = fixture.exchange(input.as_bytes(), token_admission()).await;
    result.unwrap();
    assert_eq!(replies.len(), 4, "{replies:?}");
    assert!(replies[0]["result"]["pid"].is_number(), "{}", replies[0]);
    assert!(
        replies[1]["result"].is_object(),
        "cloud methods for token holders: {}",
        replies[1]
    );
    assert_refused(&replies[2], 3);
    assert!(replies[3]["result"]["pid"].is_number(), "{}", replies[3]);
}

#[tokio::test]
async fn a_recorder_that_could_not_write_its_token_serves_nothing_over_tcp() {
    let fixture = Fixture::new();
    for auth in [Value::Null, json!("secret"), json!("")] {
        let (replies, _, result) = fixture
            .exchange(
                line(1, "system.status", &auth).as_bytes(),
                Admission::Token(None),
            )
            .await;
        result.unwrap();
        assert_eq!(replies.len(), 1);
        assert_refused(&replies[0], 1);
    }
}

#[tokio::test]
async fn a_refused_request_never_reaches_the_handler() {
    let fixture = Fixture::new();
    let (shutdown, mut stopping) = broadcast::channel(1);
    let handler = Arc::new(
        RpcHandler::new(
            Arc::clone(&fixture.state),
            Arc::new(ViewerManager::new(
                HwAccelKind::Software,
                ViewerCapabilities::unavailable("test"),
            )),
            Arc::new(PerformanceAggregator::new(
                Arc::new(StaticSystem(Default::default())),
                Arc::new(StaticGpu(GpuStatus::unavailable("test"))),
                Arc::new(StaticIpc(Default::default())),
                Arc::new(StaticCameras(Mutex::new(vec![]))),
            )),
        )
        .with_shutdown(shutdown),
    );
    let add = json!({"id": 1, "method": "camera.add", "auth": "wrong",
        "params": {"id": "cam-x", "name": "X", "url": "rtsp://user:pw@cam.invalid/1"}});
    let (replies, _, _) =
        exchange_with(&handler, format!("{add}\n").as_bytes(), token_admission()).await;
    assert_refused(&replies[0], 1);
    let (replies, _, _) = exchange_with(
        &handler,
        line(2, "system.shutdown", &Value::Null).as_bytes(),
        token_admission(),
    )
    .await;
    assert_refused(&replies[0], 2);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        stopping.try_recv().is_err(),
        "the recorder must keep running"
    );
    assert!(fixture.state.read().await.config.cameras.is_empty());

    // The same request with the token is served.
    let (replies, _, _) = exchange_with(
        &handler,
        line(3, "system.shutdown", &json!("secret")).as_bytes(),
        token_admission(),
    )
    .await;
    assert_eq!(replies[0]["result"]["stopping"], true, "{}", replies[0]);
    tokio::time::timeout(Duration::from_secs(3), stopping.recv())
        .await
        .expect("shutdown requested")
        .unwrap();
}

/// The methods `accounts::access::open` serves without sign-in (kept in step
/// with it by the assertion below).
const OPEN_METHODS: &[&str] = &[
    "system.status",
    "system.capabilities",
    "auth.login",
    "auth.login_code",
    "auth.logout",
    "auth.status",
    "camera.status_all",
    "recording.status_all",
    "stats.get_performance",
    "cloud.status",
];

#[tokio::test]
async fn open_methods_still_need_no_sign_in_but_need_the_token_over_tcp() {
    let fixture = Fixture::new();
    fixture.state.write().await.config.accounts.enabled = true;
    for method in OPEN_METHODS {
        assert!(crate::accounts::access::open(method), "{method}");
        let (replies, _, _) = fixture
            .exchange(line(1, method, &Value::Null).as_bytes(), token_admission())
            .await;
        assert_refused(&replies[0], 1);
        let (replies, _, _) = fixture
            .exchange(
                line(1, method, &json!("secret")).as_bytes(),
                token_admission(),
            )
            .await;
        let code = &replies[0]["error"]["code"];
        assert_ne!(code, LOCAL_TOKEN_REQUIRED, "{method}: {}", replies[0]);
        assert_ne!(code, -32001, "{method} needs no sign-in: {}", replies[0]);
        let (replies, _, _) = fixture
            .exchange(line(1, method, &Value::Null).as_bytes(), Admission::Peer)
            .await;
        let code = &replies[0]["error"]["code"];
        assert_ne!(code, LOCAL_TOKEN_REQUIRED, "{method}: {}", replies[0]);
        assert_ne!(code, -32001, "{method} needs no sign-in: {}", replies[0]);
    }
    // A method that needs sign-in still asks for it after the token.
    let (replies, _, _) = fixture
        .exchange(
            line(1, "camera.list", &json!("secret")).as_bytes(),
            token_admission(),
        )
        .await;
    assert_eq!(replies[0]["error"]["code"], -32001, "{}", replies[0]);
}

#[test]
fn refusals_are_logged_as_warnings_at_most_once_a_minute() {
    let last = std::sync::atomic::AtomicU64::new(0);
    assert!(refusal_warning_due(1_000, &last));
    assert!(!refusal_warning_due(1_000, &last));
    assert!(!refusal_warning_due(1_059, &last));
    assert!(refusal_warning_due(1_060, &last));
    assert!(!refusal_warning_due(1_061, &last));
    // A clock that went back does not hold warnings back.
    assert!(refusal_warning_due(10, &last));
    assert!(!refusal_warning_due(11, &last));
}

#[tokio::test]
async fn protected_transport_still_enforces_local_account_sign_in() {
    let fixture = Fixture::new();
    fixture.state.write().await.config.accounts.enabled = true;
    let (replies, _, result) = fixture
        .exchange(
            b"{\"id\":1,\"method\":\"camera.list\"}\n{\"id\":2,\"method\":\"system.status\"}\n",
            Admission::Peer,
        )
        .await;
    result.unwrap();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["error"]["code"], -32001);
    assert!(replies[1]["result"].is_object());
}

#[cfg(unix)]
#[tokio::test]
async fn unix_listener_protects_its_path_serves_requests_and_replaces_stale_sockets() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixStream;

    let fixture = Fixture::new();
    let path = fixture.root.join("private/control.sock");
    for stale in [false, true] {
        if stale {
            // The preceding listener left an owned socket at the same path.
            assert!(path.exists());
        }
        let (shutdown, stopped) = broadcast::channel(1);
        let server = tokio::spawn({
            let path = path.clone();
            let handler = Arc::clone(&fixture.handler);
            async move {
                run_unix(
                    path.to_str().unwrap(),
                    handler,
                    stopped,
                    IpcMetricsRecorder::new(),
                )
                .await
            }
        });
        let mut client = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(client) = UnixStream::connect(&path).await {
                    break client;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("listener must bind");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        client
            .write_all(b"{\"id\":42,\"method\":\"system.status\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            BufReader::new(client).read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 42);
        assert!(reply["result"].is_object());
        shutdown.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn unix_listener_preserves_regular_files_and_rejects_unsafe_directories() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let fixture = Fixture::new();
    let path = fixture.root.join("existing");
    std::fs::write(&path, b"must stay").unwrap();
    let (_, stopped) = broadcast::channel(1);
    let result = run_unix(
        path.to_str().unwrap(),
        Arc::clone(&fixture.handler),
        stopped,
        IpcMetricsRecorder::new(),
    )
    .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("Refusing to replace"));
    assert_eq!(std::fs::read(&path).unwrap(), b"must stay");

    let link = fixture.root.join("link");
    symlink(&path, &link).unwrap();
    let (_, stopped) = broadcast::channel(1);
    assert!(run_unix(
        link.to_str().unwrap(),
        Arc::clone(&fixture.handler),
        stopped,
        IpcMetricsRecorder::new()
    )
    .await
    .is_err());
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());

    let public = fixture.root.join("public");
    std::fs::create_dir(&public).unwrap();
    std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o755)).unwrap();
    let directory_link = fixture.root.join("directory-link");
    symlink(&public, &directory_link).unwrap();
    for directory in [&public, &directory_link] {
        let socket = directory.join("control.sock");
        let (_, stopped) = broadcast::channel(1);
        let result = run_unix(
            socket.to_str().unwrap(),
            Arc::clone(&fixture.handler),
            stopped,
            IpcMetricsRecorder::new(),
        )
        .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("private and owner-controlled"));
        assert!(!socket.exists());
    }
}

#[tokio::test]
async fn occupied_tcp_port_fails_without_publishing_a_token() {
    let fixture = Fixture::new();
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = occupied.local_addr().unwrap().to_string();
    let (_, stopped) = broadcast::channel(1);
    let error = run_tcp(
        &addr,
        Arc::clone(&fixture.handler),
        stopped,
        IpcMetricsRecorder::new(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("Cannot bind to TCP listener"));
}

/// One request on a new TCP connection: its reply, or None when the server
/// closed the connection without one.
async fn tcp_request(addr: &str, request: &str) -> Option<Value> {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (reader, mut writer) = tokio::io::split(stream);
    writer
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(reader).lines();
    let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
        .await
        .expect("a reply or the end of the connection")
        .unwrap()?;
    Some(serde_json::from_str(&line).unwrap())
}

#[tokio::test]
async fn tcp_listener_serves_token_holders_only_and_stops_on_shutdown() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (shutdown, stopped) = broadcast::channel(1);
    let server = tokio::spawn(serve_tcp(
        listener,
        token_admission(),
        Arc::clone(&fixture.handler),
        stopped,
        IpcMetricsRecorder::new(),
    ));
    let refused = tcp_request(&addr, r#"{"id":1,"method":"system.status"}"#)
        .await
        .unwrap();
    assert_refused(&refused, 1);
    let served = tcp_request(
        &addr,
        r#"{"id":2,"method":"system.status","auth":"secret"}"#,
    )
    .await
    .unwrap();
    assert!(served["result"]["pid"].is_number(), "{served}");
    let cloud = tcp_request(&addr, r#"{"id":3,"method":"cloud.status","auth":"secret"}"#)
        .await
        .unwrap();
    assert!(cloud["result"].is_object(), "{cloud}");

    // A refusal is answered in full even with another line sent right behind
    // it, and that next request is checked on its own.
    let stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let (reader, mut writer) = tokio::io::split(stream);
    writer
        .write_all(
            b"{\"id\":4,\"method\":\"camera.list\"}\n\
              {\"id\":5,\"method\":\"camera.list\",\"auth\":\"secret\"}\n",
        )
        .await
        .unwrap();
    let mut lines = BufReader::new(reader).lines();
    let mut replies = Vec::new();
    for _ in 0..2 {
        let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        replies.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    assert_refused(&replies[0], 4);
    assert_eq!(replies[1]["id"], 5);
    assert!(replies[1]["result"].is_array(), "{}", replies[1]);
    drop(writer);

    // A malformed line only ends that connection.
    let stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let (reader, mut writer) = tokio::io::split(stream);
    writer.write_all(b"not json\n").await.unwrap();
    assert!(tokio::time::timeout(
        Duration::from_secs(3),
        BufReader::new(reader).lines().next_line()
    )
    .await
    .unwrap()
    .unwrap_or(None)
    .is_none());

    shutdown.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn the_tcp_endpoint_writes_a_token_and_refuses_requests_without_it() {
    let fixture = Fixture::new();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap().to_string();
    drop(probe);
    let (shutdown, stopped) = broadcast::channel(1);
    let server = tokio::spawn({
        let addr = addr.clone();
        let handler = Arc::clone(&fixture.handler);
        async move { run_tcp(&addr, handler, stopped, IpcMetricsRecorder::new()).await }
    });
    let refused = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if tokio::net::TcpStream::connect(&addr).await.is_ok() {
                break tcp_request(&addr, r#"{"id":1,"method":"system.status"}"#).await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("listener must bind")
    .unwrap();
    assert_refused(&refused, 1);
    // The token file (when this user has a data directory; another test may
    // point XDG_DATA_HOME elsewhere meanwhile) lets this user's clients in.
    let token_path = token::path_for(&addr);
    if let Some(token) = token_path
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
    {
        let request = json!({"id": 2, "method": "system.status", "auth": token.trim()});
        let served = tcp_request(&addr, &request.to_string()).await.unwrap();
        assert!(served["result"]["pid"].is_number(), "{served}");
    }
    shutdown.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    if let Some(path) = token_path {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn the_default_endpoint_is_a_unix_socket_in_the_runtime_dir_unless_overridden() {
    let endpoint = ipc_endpoint();
    match std::env::var("NW_IPC_ENDPOINT") {
        Ok(set) if set != "unix:/control.sock" => assert_eq!(endpoint, set),
        _ => {
            if cfg!(unix) {
                assert!(
                    endpoint.starts_with("unix:") && endpoint.ends_with("/control.sock"),
                    "{endpoint}"
                );
            } else {
                assert_eq!(endpoint, "tcp:127.0.0.1:7676");
            }
        }
    }
}

#[cfg(unix)]
fn tmp_fallback_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("nw-fallback-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[cfg(unix)]
#[test]
fn the_tmp_fallback_is_a_per_user_folder_when_the_shared_name_is_not_safe() {
    use std::os::unix::fs::PermissionsExt;
    let uid = unsafe { libc::geteuid() };
    let root = tmp_fallback_root();

    // Nothing there yet: a new install takes its own name.
    assert_eq!(
        tmp_fallback_endpoint(&root, uid),
        format!("unix:{}/neurowatch-{uid}/control.sock", root.display())
    );

    // A folder of ours nobody else can write stays in use (existing installs).
    let legacy = root.join("neurowatch");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        tmp_fallback_endpoint(&root, uid),
        format!("unix:{}/neurowatch/control.sock", root.display())
    );

    // Writable by others: not trusted.
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(tmp_fallback_endpoint(&root, uid).contains("/neurowatch-"));

    // Owned by someone else (pretend we are another user): not trusted.
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(tmp_fallback_endpoint(&root, uid.wrapping_add(1)).contains("/neurowatch-"));

    // A symlink another user planted is not a folder of ours.
    std::fs::remove_dir(&legacy).unwrap();
    let target = root.join("elsewhere");
    std::fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &legacy).unwrap();
    assert!(tmp_fallback_endpoint(&root, uid).contains("/neurowatch-"));
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn the_per_user_fallback_folder_is_created_private_and_refused_when_shared() {
    use std::os::unix::fs::PermissionsExt;
    let uid = unsafe { libc::geteuid() };
    let root = tmp_fallback_root();
    let endpoint = tmp_fallback_endpoint(&root, uid);
    let path = endpoint.strip_prefix("unix:").unwrap().to_owned();
    let (tx, rx) = broadcast::channel(1);
    let fixture = Fixture::new();
    let server = tokio::spawn(run_unix(
        Box::leak(path.clone().into_boxed_str()),
        Arc::clone(&fixture.handler),
        rx,
        IpcMetricsRecorder::new(),
    ));
    let folder = std::path::Path::new(&path).parent().unwrap().to_owned();
    for _ in 0..100 {
        if std::path::Path::new(&path).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    let _ = tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(3), server).await;

    // A pre-made folder others can use is refused with an explanation.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o777)).unwrap();
    let (_tx, rx) = broadcast::channel(1);
    let error = run_unix(
        Box::leak(path.into_boxed_str()),
        Arc::clone(&fixture.handler),
        rx,
        IpcMetricsRecorder::new(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("private"), "{error}");
    let _ = std::fs::remove_dir_all(&root);
}
