//! A mock RTSP camera on loopback (`OPTIONS`, `DESCRIBE` with Digest or
//! Basic sign-in checked by the RFC formula) and the tests run against it.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use md5::{Digest as _, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::rtsp_client::{self, Describe, PortCheck, Timeouts};
use crate::discovery::onvif::Credentials;

pub(super) const USER: &str = "admin";
pub(super) const PASS: &str = "S3cr3t-pw!";

/// One request the mock received.
#[derive(Debug, Clone)]
pub(super) struct Seen {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    pub at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MockAuth {
    None,
    Basic,
    Digest,
}

#[derive(Debug, Clone)]
pub(super) struct MockSpec {
    /// Path (with query) → SDP served for it.
    pub routes: Vec<(&'static str, String)>,
    pub auth: MockAuth,
    pub user: &'static str,
    pub pass: &'static str,
    /// Answer every request that carries credentials with this status.
    pub reject_all: Option<u16>,
    /// Status for a path that is not routed.
    pub missing_status: u16,
    /// Special statuses for chosen paths (after sign-in).
    pub statuses: Vec<(&'static str, u16)>,
    pub reply_delay: Duration,
    /// Accept connections and never answer.
    pub silent: bool,
    /// The first Digest answer gets `stale=true` with a new nonce.
    pub stale_once: bool,
    /// Close the connection after each 401 (without saying so).
    pub close_after_401: bool,
    /// The `Server` header of every reply.
    pub server: Option<&'static str>,
    /// Sent instead of any reply.
    pub raw_reply: Option<&'static str>,
}

impl Default for MockSpec {
    fn default() -> Self {
        Self {
            routes: Vec::new(),
            auth: MockAuth::Digest,
            user: USER,
            pass: PASS,
            reject_all: None,
            missing_status: 404,
            statuses: Vec::new(),
            reply_delay: Duration::ZERO,
            silent: false,
            stale_once: false,
            close_after_401: false,
            server: None,
            raw_reply: None,
        }
    }
}

pub(super) struct MockRtsp {
    pub addr: SocketAddr,
    pub log: Arc<Mutex<Vec<Seen>>>,
    /// Most connections open at the same time.
    pub max_parallel: Arc<AtomicUsize>,
    pub connections: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockRtsp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockRtsp {
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.log.lock().unwrap().clone()
    }

    pub fn describes(&self) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| s.method == "DESCRIBE")
            .collect()
    }

    pub fn authenticated(&self) -> usize {
        self.describes()
            .iter()
            .filter(|s| s.authorization.is_some())
            .count()
    }
}

/// An H.264 SDP of the given size (`a=framesize`).
pub(super) fn sdp(width: u32, height: u32) -> String {
    format!(
        "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=Mock\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=framesize:96 {width}-{height}\r\na=control:track1\r\n"
    )
}

fn field(header: &str, name: &str) -> Option<String> {
    let start = header.find(&format!("{name}="))? + name.len() + 1;
    let rest = &header[start..];
    Some(match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?.to_owned(),
        None => rest.split(',').next()?.trim().to_owned(),
    })
}

fn md5(text: &str) -> String {
    format!("{:x}", Md5::digest(text.as_bytes()))
}

fn digest_valid(header: &str, spec: &MockSpec, nonce: &str) -> bool {
    let (Some(user), Some(realm), Some(got_nonce), Some(uri), Some(response)) = (
        field(header, "username"),
        field(header, "realm"),
        field(header, "nonce"),
        field(header, "uri"),
        field(header, "response"),
    ) else {
        return false;
    };
    let ha1 = md5(&format!("{user}:{realm}:{}", spec.pass));
    let ha2 = md5(&format!("DESCRIBE:{uri}"));
    let expected = match (
        field(header, "qop"),
        field(header, "nc"),
        field(header, "cnonce"),
    ) {
        (Some(qop), Some(nc), Some(cnonce)) => {
            md5(&format!("{ha1}:{got_nonce}:{nc}:{cnonce}:{qop}:{ha2}"))
        }
        _ => md5(&format!("{ha1}:{got_nonce}:{ha2}")),
    };
    user == spec.user && got_nonce == nonce && response == expected
}

fn basic_valid(header: &str, spec: &MockSpec) -> bool {
    header.strip_prefix("Basic ").is_some_and(|token| {
        STANDARD.decode(token.trim()).ok().as_deref()
            == Some(format!("{}:{}", spec.user, spec.pass).as_bytes())
    })
}

struct Request {
    method: String,
    path: String,
    cseq: String,
    authorization: Option<String>,
}

fn parse_request(text: &str) -> Option<Request> {
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_owned();
    let uri = first.next()?;
    let path = uri
        .strip_prefix("rtsp://")
        .and_then(|rest| rest.find('/').map(|at| rest[at..].to_owned()))
        .unwrap_or_else(|| "/".into());
    let mut cseq = String::from("0");
    let mut authorization = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("cseq") {
                cseq = value.trim().to_owned();
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_owned());
            }
        }
    }
    Some(Request {
        method,
        path,
        cseq,
        authorization,
    })
}

fn reply(spec: &MockSpec, status: u16, cseq: &str, extra: &str, body: &str) -> String {
    let server = spec
        .server
        .map(|s| format!("Server: {s}\r\n"))
        .unwrap_or_default();
    let body_head = if body.is_empty() {
        String::new()
    } else {
        format!(
            "Content-Type: application/sdp\r\nContent-Length: {}\r\n",
            body.len()
        )
    };
    format!("RTSP/1.0 {status} X\r\nCSeq: {cseq}\r\n{server}{extra}{body_head}\r\n{body}")
}

/// Serve one connection; returns when it closes.
async fn serve(
    mut stream: tokio::net::TcpStream,
    spec: Arc<MockSpec>,
    log: Arc<Mutex<Vec<Seen>>>,
    stale_sent: Arc<AtomicUsize>,
    nonce: Arc<Mutex<String>>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    continue;
                }
            }
        };
        let text = String::from_utf8_lossy(&buf[..end]).into_owned();
        buf.drain(..end + 4);
        let Some(request) = parse_request(&text) else {
            return;
        };
        log.lock().unwrap().push(Seen {
            method: request.method.clone(),
            path: request.path.clone(),
            authorization: request.authorization.clone(),
            at: Instant::now(),
        });
        if spec.silent {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            return;
        }
        if !spec.reply_delay.is_zero() {
            tokio::time::sleep(spec.reply_delay).await;
        }
        if let Some(raw) = spec.raw_reply {
            let _ = stream.write_all(raw.as_bytes()).await;
            return;
        }
        let cseq = request.cseq.clone();
        if request.method == "OPTIONS" {
            let out = reply(
                &spec,
                200,
                &cseq,
                "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n",
                "",
            );
            let _ = stream.write_all(out.as_bytes()).await;
            continue;
        }
        let challenge = |nonce: &str, stale: bool| match spec.auth {
            MockAuth::Digest => format!(
                "WWW-Authenticate: Digest realm=\"Mock Camera\", nonce=\"{nonce}\"{}\r\n",
                if stale { ", stale=TRUE" } else { "" }
            ),
            _ => "WWW-Authenticate: Basic realm=\"Mock Camera\"\r\n".to_owned(),
        };
        let current = nonce.lock().unwrap().clone();
        let stale = spec.stale_once
            && request.authorization.is_some()
            && stale_sent.fetch_add(1, Ordering::SeqCst) == 0;
        let signed_in = match (&spec.auth, &request.authorization) {
            (MockAuth::None, _) => true,
            (_, None) => false,
            _ if stale => false,
            (_, Some(_)) if spec.reject_all.is_some() => false,
            (MockAuth::Digest, Some(header)) => digest_valid(header, &spec, &current),
            (MockAuth::Basic, Some(header)) => basic_valid(header, &spec),
        };
        if !signed_in {
            let status = match (&request.authorization, spec.reject_all) {
                (Some(_), Some(status)) if !stale => status,
                _ => 401,
            };
            let mut current = current;
            if stale {
                current = format!("n{}", rand_suffix());
                *nonce.lock().unwrap() = current.clone();
            }
            let extra = if status == 401 {
                challenge(&current, stale)
            } else {
                String::new()
            };
            let out = reply(&spec, status, &cseq, &extra, "");
            let _ = stream.write_all(out.as_bytes()).await;
            if status == 401 && spec.close_after_401 {
                return;
            }
            continue;
        }
        let status = spec
            .statuses
            .iter()
            .find(|(path, _)| *path == request.path)
            .map(|(_, status)| *status);
        let out = match (
            status,
            spec.routes.iter().find(|(path, _)| *path == request.path),
        ) {
            (Some(status), _) => {
                let extra = if (300..400).contains(&status) {
                    "Location: rtsp://192.0.2.1/elsewhere\r\n"
                } else {
                    ""
                };
                reply(&spec, status, &cseq, extra, "")
            }
            (None, Some((_, body))) => reply(&spec, 200, &cseq, "", body),
            (None, None) => reply(&spec, spec.missing_status, &cseq, "", ""),
        };
        let _ = stream.write_all(out.as_bytes()).await;
    }
}

fn rand_suffix() -> String {
    let mut bytes = [0u8; 6];
    let _ = getrandom::getrandom(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Start a mock camera on 127.0.0.1 (any port).
pub(super) async fn mock_rtsp(spec: MockSpec) -> MockRtsp {
    mock_rtsp_at(spec, 0).await
}

pub(super) async fn mock_rtsp_at(spec: MockSpec, port: u16) -> MockRtsp {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("listen");
    let addr = listener.local_addr().expect("addr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let max_parallel = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(AtomicUsize::new(0));
    let spec = Arc::new(spec);
    let stale_sent = Arc::new(AtomicUsize::new(0));
    let nonce = Arc::new(Mutex::new(format!("n{}", rand_suffix())));
    let task = {
        let log = Arc::clone(&log);
        let max_parallel = Arc::clone(&max_parallel);
        let connections = Arc::clone(&connections);
        tokio::spawn(async move {
            let open = Arc::new(AtomicUsize::new(0));
            while let Ok((stream, _)) = listener.accept().await {
                connections.fetch_add(1, Ordering::SeqCst);
                let now = open.fetch_add(1, Ordering::SeqCst) + 1;
                max_parallel.fetch_max(now, Ordering::SeqCst);
                let (spec, log, open, stale_sent, nonce) = (
                    Arc::clone(&spec),
                    Arc::clone(&log),
                    Arc::clone(&open),
                    Arc::clone(&stale_sent),
                    Arc::clone(&nonce),
                );
                tokio::spawn(async move {
                    serve(stream, spec, log, stale_sent, nonce).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        })
    };
    MockRtsp {
        addr,
        log,
        max_parallel,
        connections,
        task,
    }
}

/// A port nothing listens on.
pub(super) fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
}

/// A plain HTTP server (not RTSP).
pub(super) async fn http_server() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let port = listener.local_addr().expect("addr").port();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                    .await;
            });
        }
    });
    (port, task)
}

pub(super) fn credentials(password: &str) -> Credentials {
    Credentials {
        username: USER.into(),
        password: password.into(),
        allow_password_text: false,
    }
}

pub(super) const FAST: Timeouts = Timeouts {
    connect: Duration::from_millis(300),
    reply: Duration::from_millis(300),
};

async fn describe(mock: &MockRtsp, path: &str, password: Option<&str>) -> rtsp_client::Reply {
    let creds = password.map(credentials);
    rtsp_client::describe(
        Ipv4Addr::LOCALHOST,
        mock.port(),
        path,
        creds.as_ref(),
        false,
        &FAST,
        &CancellationToken::new(),
    )
    .await
}

// ---------------------------------------------------------------------------
// The DESCRIBE client
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_digest_camera_answers_with_its_sdp_after_one_challenge() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/Streaming/Channels/101", sdp(1920, 1080))],
        ..MockSpec::default()
    })
    .await;
    let reply = describe(&mock, "/Streaming/Channels/101", Some(PASS)).await;
    let Describe::Ok { sdp } = reply.outcome else {
        panic!("{reply:?}");
    };
    assert!(reply.sent_credentials);
    assert_eq!(sdp.codec.as_deref(), Some("H264"));
    assert_eq!((sdp.width, sdp.height), (Some(1920), Some(1080)));
    let seen = mock.describes();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].authorization.is_none());
    let auth = seen[1].authorization.clone().unwrap();
    assert!(auth.starts_with("Digest username=\"admin\""));
    assert!(auth.contains(&format!(
        "uri=\"rtsp://127.0.0.1:{}/Streaming/Channels/101\"",
        mock.port()
    )));
    assert!(!auth.contains(PASS));
}

#[tokio::test]
async fn statuses_map_to_found_absent_or_refused() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/ok", sdp(640, 360))],
        statuses: vec![("/moved", 302), ("/gone", 454), ("/bad", 400), ("/no", 403)],
        ..MockSpec::default()
    })
    .await;
    assert!(matches!(
        describe(&mock, "/ok", Some(PASS)).await.outcome,
        Describe::Ok { .. }
    ));
    for path in ["/moved", "/gone", "/bad", "/missing"] {
        let reply = describe(&mock, path, Some(PASS)).await;
        assert_eq!(reply.outcome, Describe::NotFound, "{path}");
        assert!(reply.sent_credentials);
    }
    // 403 after the credentials were sent is a refusal.
    assert_eq!(
        describe(&mock, "/no", Some(PASS)).await.outcome,
        Describe::Rejected { status: 403 }
    );
    // A redirect is never followed.
    assert!(!mock.seen().iter().any(|s| s.path == "/elsewhere"));
}

#[tokio::test]
async fn an_open_camera_spends_no_credentials_and_a_missing_path_costs_none() {
    let mock = mock_rtsp(MockSpec {
        auth: MockAuth::None,
        routes: vec![("/live", sdp(1280, 720))],
        ..MockSpec::default()
    })
    .await;
    let reply = describe(&mock, "/live", Some(PASS)).await;
    assert!(matches!(reply.outcome, Describe::Ok { .. }));
    assert!(!reply.sent_credentials);
    let reply = describe(&mock, "/nothing", Some(PASS)).await;
    assert_eq!(reply.outcome, Describe::NotFound);
    assert!(!reply.sent_credentials);
    assert_eq!(mock.authenticated(), 0);
}

#[tokio::test]
async fn a_wrong_password_is_rejected_after_one_answer() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/s", sdp(640, 360))],
        ..MockSpec::default()
    })
    .await;
    let reply = describe(&mock, "/s", Some("wrong")).await;
    assert_eq!(reply.outcome, Describe::Rejected { status: 401 });
    assert_eq!(mock.authenticated(), 1);
}

#[tokio::test]
async fn a_stale_nonce_is_answered_once_more() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/s", sdp(640, 360))],
        stale_once: true,
        ..MockSpec::default()
    })
    .await;
    let reply = describe(&mock, "/s", Some(PASS)).await;
    assert!(matches!(reply.outcome, Describe::Ok { .. }), "{reply:?}");
    assert_eq!(mock.authenticated(), 2);
}

#[tokio::test]
async fn a_camera_that_closes_after_its_challenge_is_asked_again_on_a_new_connection() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/s", sdp(640, 360))],
        close_after_401: true,
        ..MockSpec::default()
    })
    .await;
    let reply = describe(&mock, "/s", Some(PASS)).await;
    assert!(matches!(reply.outcome, Describe::Ok { .. }), "{reply:?}");
    // The answer that went to the closed connection was never read.
    assert_eq!(mock.authenticated(), 1);
    assert!(mock.connections.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn no_credentials_stop_at_the_challenge() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/s", sdp(640, 360))],
        ..MockSpec::default()
    })
    .await;
    let reply = describe(&mock, "/s", None).await;
    assert_eq!(reply.outcome, Describe::NeedsCredentials);
    assert!(!reply.sent_credentials);
    assert_eq!(mock.authenticated(), 0);
}

#[tokio::test]
async fn basic_is_sent_only_when_allowed() {
    let mock = mock_rtsp(MockSpec {
        auth: MockAuth::Basic,
        routes: vec![("/s", sdp(640, 360))],
        ..MockSpec::default()
    })
    .await;
    let reply = describe(&mock, "/s", Some(PASS)).await;
    assert_eq!(reply.outcome, Describe::NeedsPasswordText);
    assert!(!reply.sent_credentials);
    assert_eq!(mock.authenticated(), 0);
    let creds = credentials(PASS);
    let reply = rtsp_client::describe(
        Ipv4Addr::LOCALHOST,
        mock.port(),
        "/s",
        Some(&creds),
        true,
        &FAST,
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(reply.outcome, Describe::Ok { .. }), "{reply:?}");
    assert_eq!(mock.authenticated(), 1);
}

#[tokio::test]
async fn garbage_silence_and_oversized_replies_are_bounded() {
    let garbage = mock_rtsp(MockSpec {
        raw_reply: Some("HTTP/1.1 200 OK\r\n\r\n"),
        ..MockSpec::default()
    })
    .await;
    assert_eq!(
        describe(&garbage, "/s", Some(PASS)).await.outcome,
        Describe::NotRtsp
    );
    let huge = mock_rtsp(MockSpec {
        raw_reply: Some("RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: 999999\r\n\r\nv=0"),
        ..MockSpec::default()
    })
    .await;
    assert_eq!(
        describe(&huge, "/s", Some(PASS)).await.outcome,
        Describe::NotRtsp
    );
    let silent = mock_rtsp(MockSpec {
        silent: true,
        ..MockSpec::default()
    })
    .await;
    let started = Instant::now();
    assert_eq!(
        describe(&silent, "/s", Some(PASS)).await.outcome,
        Describe::Timeout
    );
    assert!(started.elapsed() < FAST.reply + Duration::from_millis(150));
    assert_eq!(
        describe_closed(closed_port()).await.outcome,
        Describe::Closed
    );
}

async fn describe_closed(port: u16) -> rtsp_client::Reply {
    rtsp_client::describe(
        Ipv4Addr::LOCALHOST,
        port,
        "/s",
        None,
        false,
        &FAST,
        &CancellationToken::new(),
    )
    .await
}

#[tokio::test]
async fn a_cancelled_describe_ends_at_once() {
    let mock = mock_rtsp(MockSpec {
        reply_delay: Duration::from_secs(5),
        ..MockSpec::default()
    })
    .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let slow = Timeouts {
        connect: Duration::from_secs(5),
        reply: Duration::from_secs(5),
    };
    let reply = rtsp_client::describe(
        Ipv4Addr::LOCALHOST,
        mock.port(),
        "/s",
        None,
        false,
        &slow,
        &cancel,
    )
    .await;
    assert_eq!(reply.outcome, Describe::Cancelled);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn the_port_check_tells_rtsp_from_other_servers() {
    let mock = mock_rtsp(MockSpec {
        server: Some("Hikvision-Webs"),
        ..MockSpec::default()
    })
    .await;
    let cancel = CancellationToken::new();
    assert_eq!(
        rtsp_client::options(Ipv4Addr::LOCALHOST, mock.port(), &FAST, &cancel).await,
        PortCheck::Rtsp {
            server: Some("Hikvision-Webs".into())
        }
    );
    let (web, _task) = http_server().await;
    assert_eq!(
        rtsp_client::options(Ipv4Addr::LOCALHOST, web, &FAST, &cancel).await,
        PortCheck::Open
    );
    assert_eq!(
        rtsp_client::options(Ipv4Addr::LOCALHOST, closed_port(), &FAST, &cancel).await,
        PortCheck::Closed
    );
    // OPTIONS carries no credentials.
    assert!(mock.seen().iter().all(|s| s.authorization.is_none()));
}
