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

use super::budget::{AuthBudget, Service, REMEMBER_FOR};
use super::rtsp_client::{self, Describe, PortCheck, SignIn, Timeouts};
use crate::discovery::onvif::Credentials;

pub(crate) const USER: &str = "admin";
pub(crate) const PASS: &str = "S3cr3t-pw!";

/// One request the mock received.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    pub at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MockAuth {
    None,
    Basic,
    Digest,
}

#[derive(Debug, Clone)]
pub(crate) struct MockSpec {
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
    /// Before each `DESCRIBE` reply.
    pub reply_delay: Duration,
    /// Accept connections and never answer.
    pub silent: bool,
    /// The first Digest answer gets `stale=true` with a new nonce.
    pub stale_once: bool,
    /// Close the connection after each 401 (without saying so).
    pub close_after_401: bool,
    /// The `Server` header of every reply.
    pub server: Option<&'static str>,
    /// Paths served without a sign-in.
    pub open_paths: Vec<&'static str>,
    /// Hang up, without a reply, on a request carrying wrong credentials
    /// (as some cameras do after a failed login).
    pub hang_up_on_wrong: bool,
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
            open_paths: Vec::new(),
            hang_up_on_wrong: false,
            raw_reply: None,
        }
    }
}

pub(crate) struct MockRtsp {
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
pub(crate) fn sdp(width: u32, height: u32) -> String {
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
        if !spec.reply_delay.is_zero() && request.method == "DESCRIBE" {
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
            _ if spec.open_paths.contains(&request.path.as_str()) => true,
            (_, None) => false,
            _ if stale => false,
            (_, Some(_)) if spec.reject_all.is_some() => false,
            (MockAuth::Digest, Some(header)) => digest_valid(header, &spec, &current),
            (MockAuth::Basic, Some(header)) => basic_valid(header, &spec),
        };
        if !signed_in && spec.hang_up_on_wrong && request.authorization.is_some() && !stale {
            return;
        }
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
pub(crate) async fn mock_rtsp(spec: MockSpec) -> MockRtsp {
    mock_rtsp_at(spec, 0).await
}

pub(crate) async fn mock_rtsp_at(spec: MockSpec, port: u16) -> MockRtsp {
    mock_rtsp_on(spec, "127.0.0.1", port).await
}

/// A mock camera on another loopback address (127.0.0.2, …).
pub(crate) async fn mock_rtsp_on(spec: MockSpec, ip: &str, port: u16) -> MockRtsp {
    let listener = tokio::net::TcpListener::bind((ip, port))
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
pub(crate) fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
}

/// A plain HTTP server (not RTSP).
pub(crate) async fn http_server() -> (u16, tokio::task::JoinHandle<()>) {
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

pub(crate) fn credentials(password: &str) -> Credentials {
    Credentials {
        username: USER.into(),
        password: password.into(),
        allow_password_text: false,
    }
}

pub(crate) const FAST: Timeouts = Timeouts {
    connect: Duration::from_millis(300),
    reply: Duration::from_millis(300),
};

async fn describe(mock: &MockRtsp, path: &str, password: Option<&str>) -> rtsp_client::Reply {
    let creds = password.map(credentials);
    rtsp_client::describe(
        Ipv4Addr::LOCALHOST,
        mock.port(),
        path,
        SignIn {
            credentials: creds.as_ref(),
            ..SignIn::default()
        },
        &FAST,
        &CancellationToken::new(),
    )
    .await
}

async fn describe_counted(
    mock: &MockRtsp,
    path: &str,
    password: &str,
    budget: &AuthBudget,
) -> rtsp_client::Reply {
    let creds = credentials(password);
    rtsp_client::describe(
        Ipv4Addr::LOCALHOST,
        mock.port(),
        path,
        SignIn {
            credentials: Some(&creds),
            allow_password_text: false,
            budget: Some(budget),
        },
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
async fn a_describe_re_sent_after_a_hang_up_counts_each_password_sent() {
    // The camera hangs up on a wrong password; the answer is sent again on a
    // new connection, and both sends count.
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/s", sdp(640, 360))],
        hang_up_on_wrong: true,
        ..MockSpec::default()
    })
    .await;
    let budget = AuthBudget::new(2, None);
    let reply = describe_counted(&mock, "/s", "wrong", &budget).await;
    assert_eq!(reply.outcome, Describe::Closed, "{reply:?}");
    assert_eq!(reply.password_sends, 2);
    assert_eq!(mock.authenticated(), 2);
    assert_eq!(budget.tally().rtsp_sent, 2);
    assert!(budget.is_spent(Service::Rtsp));

    // With one sign-in left, the re-send is held back.
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/s", sdp(640, 360))],
        hang_up_on_wrong: true,
        ..MockSpec::default()
    })
    .await;
    let budget = AuthBudget::new(1, None);
    let reply = describe_counted(&mock, "/s", "wrong", &budget).await;
    assert_eq!(reply.outcome, Describe::HeldBack, "{reply:?}");
    assert_eq!(reply.password_sends, 1);
    assert_eq!(mock.authenticated(), 1);
    // A spent budget sends nothing at all.
    let reply = describe_counted(&mock, "/s", "wrong", &budget).await;
    assert_eq!(reply.outcome, Describe::HeldBack);
    assert_eq!(reply.password_sends, 0);
    assert_eq!(mock.authenticated(), 1);
}

#[tokio::test]
async fn only_a_2xx_or_404_after_the_password_counts_as_accepted() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/ok", sdp(640, 360))],
        statuses: vec![("/bad", 400), ("/broken", 500), ("/gone", 454)],
        ..MockSpec::default()
    })
    .await;
    let budget = AuthBudget::new(5, None);
    for path in ["/bad", "/broken", "/gone"] {
        let reply = describe_counted(&mock, path, PASS, &budget).await;
        assert_eq!(reply.outcome, Describe::NotFound, "{path}");
    }
    assert!(!budget.is_accepted(Service::Rtsp));
    assert_eq!(budget.tally().rtsp_sent, 3);
    assert_eq!(budget.tally().rtsp_refused, 0);
    let reply = describe_counted(&mock, "/missing", PASS, &budget).await;
    assert_eq!(reply.outcome, Describe::NotFound);
    assert!(budget.is_accepted(Service::Rtsp), "a 404 after sign-in");
    assert_eq!(budget.tally().sent(), 0);

    let budget = AuthBudget::new(5, None);
    let reply = describe_counted(&mock, "/ok", PASS, &budget).await;
    assert!(matches!(reply.outcome, Describe::Ok { .. }));
    assert!(budget.is_accepted(Service::Rtsp));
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
        SignIn {
            credentials: Some(&creds),
            allow_password_text: true,
            budget: None,
        },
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
        SignIn::default(),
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
        SignIn::default(),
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

// ---------------------------------------------------------------------------
// The whole check: ONVIF, ports, paths (loopback, short time limits)
// ---------------------------------------------------------------------------

use super::templates::BRANDS;
use super::{DetectConfig, DetectOutcome, DetectRequest, DetectStatus};
use crate::discovery::tests::fake_device_at;
use crate::discovery::DiscoveryService;

fn config(rtsp_ports: Vec<u16>) -> DetectConfig {
    DetectConfig {
        onvif_ports: vec![closed_port()],
        rtsp_ports,
        port_connect: Duration::from_millis(200),
        onvif_budget: Duration::from_secs(5),
        rtsp: FAST,
        concurrency: 4,
        max_auth_failures: 2,
        max_describes: 60,
        deadline: Duration::from_secs(8),
        idle_abandon: Duration::from_secs(5),
        brand_probe: None,
        probe_limits: crate::discovery::setup::common::Limits {
            connect: Duration::from_millis(200),
            reply: Duration::from_millis(300),
        },
    }
}

fn service(config: DetectConfig) -> DiscoveryService {
    // WS-Discovery goes to a port nothing answers on.
    DiscoveryService::for_test(closed_port()).with_detect_config(config)
}

fn request(password: Option<&str>) -> DetectRequest {
    DetectRequest {
        address: "127.0.0.1".into(),
        port: None,
        credentials: password.map(credentials),
        from_portal: false,
    }
}

async fn start(service: &DiscoveryService, request: DetectRequest) -> DetectStatus {
    service.detect_start(request, &[]).await.expect("started")
}

async fn finished(service: &DiscoveryService, detect_id: &str) -> DetectStatus {
    for _ in 0..800 {
        let status = service.detect_status(detect_id, &[]).expect("status");
        if status.status == "done" {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the check did not finish");
}

async fn detect(service: &DiscoveryService, request: DetectRequest) -> DetectStatus {
    let started = start(service, request).await;
    assert_eq!(started.status, "running");
    finished(service, &started.detect_id).await
}

/// The URL of a stream id in a status.
fn url_of(status: &DetectStatus, id: Option<&String>) -> Option<String> {
    let id = id?;
    status
        .streams
        .iter()
        .find(|s| &s.stream_id == id)
        .and_then(|s| s.url.clone())
}

fn main_url(status: &DetectStatus) -> Option<String> {
    url_of(status, status.main_stream_id.as_ref())
}

fn sub_url(status: &DetectStatus) -> Option<String> {
    url_of(status, status.sub_stream_id.as_ref())
}

fn hikvision() -> MockSpec {
    MockSpec {
        routes: vec![
            ("/Streaming/Channels/101", sdp(1920, 1080)),
            ("/Streaming/Channels/102", sdp(640, 360)),
        ],
        ..MockSpec::default()
    }
}

// ONVIF first -----------------------------------------------------------------

#[tokio::test]
async fn a_camera_that_answers_onvif_gets_its_onvif_streams_and_no_rtsp_probe() {
    let device = fake_device_at(true, "127.0.0.1", 0).await;
    let mock = mock_rtsp(hikvision()).await;
    let mut cfg = config(vec![mock.port()]);
    cfg.onvif_ports = vec![device.http_port];
    let service = DiscoveryService::for_test(device.udp_port).with_detect_config(cfg);
    let status = detect(&service, request(Some("secret"))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(status.method, Some("onvif"));
    assert_eq!(status.streams.len(), 2);
    assert_eq!(
        main_url(&status).as_deref(),
        Some("rtsp://127.0.0.1:554/Streaming/Channels/101")
    );
    assert_eq!(
        sub_url(&status).as_deref(),
        Some("rtsp://127.0.0.1:554/Streaming/Channels/102")
    );
    assert!(status
        .onvif_device_url
        .as_deref()
        .is_some_and(|url| url.contains(&device.http_port.to_string())));
    assert!(mock.seen().is_empty(), "no RTSP request: {:?}", mock.seen());
    assert!(!status.onvif_rejected);
    assert_eq!(status.sign_ins_unaccepted, 0);
    // The candidate is ready to be added with these credentials.
    let candidate = status.candidate.expect("candidate");
    let (_, username, password_b64) = service
        .stream_for_test(&candidate.candidate_id, "s1")
        .expect("stream");
    assert_eq!(username.as_deref(), Some("admin"));
    assert_eq!(
        password_b64.as_deref(),
        Some(STANDARD.encode("secret").as_str())
    );
}

#[tokio::test]
async fn an_onvif_refusal_still_lets_the_rtsp_addresses_be_tried() {
    // The ONVIF user's password differs from the RTSP one (as on Hikvision).
    let device = fake_device_at(true, "127.0.0.1", 0).await;
    let mock = mock_rtsp(hikvision()).await;
    let mut cfg = config(vec![mock.port()]);
    cfg.onvif_ports = vec![device.http_port];
    let service = DiscoveryService::for_test(device.udp_port).with_detect_config(cfg);
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(status.method, Some("rtsp"));
    // The device service that refused the password is not offered for the
    // camera (it would be asked with that password again and again).
    assert_eq!(status.onvif_device_url, None);
    assert!(status.onvif_rejected);
    // ONVIF sent the password once (refused), leaving RTSP its try.
    assert_eq!(device.signed.load(Ordering::SeqCst), 1);
    assert_eq!(device.refused.load(Ordering::SeqCst), 1);
    assert_eq!(
        main_url(&status),
        Some(format!(
            "rtsp://127.0.0.1:{}/Streaming/Channels/101",
            mock.port()
        ))
    );
    let candidate = status.candidate.expect("candidate");
    assert!(candidate.found_by.contains(&"onvif".to_owned()));
    assert!(candidate.found_by.contains(&"rtsp".to_owned()));
}

// Which ports answer RTSP -----------------------------------------------------

/// An HTTP server that records the first line of each request.
async fn logging_http_server() -> (u16, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let port = listener.local_addr().expect("addr").port();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&lines);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                seen.lock()
                    .unwrap()
                    .push(text.lines().next().unwrap_or_default().to_owned());
                let _ = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                    .await;
            });
        }
    });
    (port, lines, task)
}

#[tokio::test]
async fn only_ports_that_answer_rtsp_get_stream_addresses_tried() {
    let mock = mock_rtsp(hikvision()).await;
    let (web, web_lines, _task) = logging_http_server().await;
    let closed = closed_port();
    let service = service(config(vec![closed, web, mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(status.open_ports, vec![mock.port()]);
    let web_lines = web_lines.lock().unwrap().clone();
    assert!(
        web_lines.iter().all(|l| l.starts_with("OPTIONS")),
        "{web_lines:?}"
    );
    assert!(!mock.describes().is_empty());
}

#[tokio::test]
async fn a_typed_rtsp_port_is_checked_too() {
    let mock = mock_rtsp(hikvision()).await;
    let service = service(config(vec![closed_port()]));
    let mut req = request(Some(PASS));
    req.port = Some(mock.port());
    let status = detect(&service, req).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(status.open_ports, vec![mock.port()]);
}

#[tokio::test]
async fn no_rtsp_port_is_said_plainly() {
    let (web, _lines, _task) = logging_http_server().await;
    let service = service(config(vec![web, closed_port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::NoRtspPort),
        "{status:?}"
    );
    assert!(status.message.contains(&web.to_string()));
    assert!(status.streams.is_empty() && status.candidate.is_none());

    let service = DiscoveryService::for_test(closed_port())
        .with_detect_config(config(vec![closed_port(), closed_port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::Unreachable),
        "{status:?}"
    );
}

// Maker stream addresses, main and grid pairing, codec and size ---------------

const SPS_1080: &str = "Z2QAKKzZQHgCJ+XARAAAAwAEAAADAAg8YMZY";

fn sps_sdp(sps: &str) -> String {
    format!(
        "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets={sps},aOvjyyLA\r\n"
    )
}

#[tokio::test]
async fn hikvision_paths_give_main_and_grid_with_codec_and_size() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![
            ("/Streaming/Channels/101", sps_sdp(SPS_1080)),
            (
                "/Streaming/Channels/102",
                "v=0\r\nm=video 0 RTP/AVP 98\r\na=rtpmap:98 H265/90000\r\na=x-dimensions:640,360\r\n"
                    .into(),
            ),
        ],
        server: Some("Hikvision-Webs"),
        ..MockSpec::default()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(status.brand.as_deref(), Some("Hikvision"));
    let main = status
        .streams
        .iter()
        .find(|s| Some(&s.stream_id) == status.main_stream_id.as_ref())
        .expect("main");
    assert_eq!((main.width, main.height), (Some(1920), Some(1080)));
    assert_eq!(main.encoding.as_deref(), Some("H264"));
    assert_eq!(main.name, "Main stream (Hikvision address)");
    let sub = status
        .streams
        .iter()
        .find(|s| Some(&s.stream_id) == status.sub_stream_id.as_ref())
        .expect("sub");
    assert_eq!((sub.width, sub.height), (Some(640), Some(360)));
    assert_eq!(sub.encoding.as_deref(), Some("H265"));
    // The hinted brand's main path was the first asked.
    assert_eq!(mock.describes()[0].path, "/Streaming/Channels/101");
    assert!(status.message.contains("Hikvision"));
}

#[tokio::test]
async fn each_brand_is_found_by_its_own_paths() {
    for brand in BRANDS {
        let pair = brand.pairs[0];
        let mut routes = vec![(pair.main, sdp(1920, 1080))];
        if let Some(sub) = pair.sub {
            routes.push((sub, sdp(640, 360)));
        }
        let mock = mock_rtsp(MockSpec {
            routes,
            ..MockSpec::default()
        })
        .await;
        let service = service(config(vec![mock.port()]));
        let status = detect(&service, request(Some(PASS))).await;
        assert_eq!(
            status.outcome,
            Some(DetectOutcome::Found),
            "{}: {status:?}",
            brand.id
        );
        assert_eq!(
            main_url(&status),
            Some(format!("rtsp://127.0.0.1:{}{}", mock.port(), pair.main)),
            "{}",
            brand.id
        );
        assert_eq!(
            sub_url(&status),
            pair.sub
                .map(|sub| format!("rtsp://127.0.0.1:{}{sub}", mock.port())),
            "{}",
            brand.id
        );
        assert_eq!(service.detect_auth_failures(&status.detect_id), Some(0));
    }
}

#[tokio::test]
async fn the_brand_hint_from_the_server_header_is_tried_first() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/cam/realmonitor?channel=1&subtype=0", sdp(2688, 1520))],
        server: Some("Dahua Rtsp Server/3.0"),
        ..MockSpec::default()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found));
    assert_eq!(
        mock.describes()[0].path,
        "/cam/realmonitor?channel=1&subtype=0"
    );
    assert_eq!(status.brand.as_deref(), Some("Dahua"));
}

#[tokio::test]
async fn without_a_brand_pair_the_largest_is_main_and_the_smallest_grid() {
    // A multi-sensor Axis camera without the low-resolution grid path.
    let mock = mock_rtsp(MockSpec {
        routes: vec![
            ("/axis-media/media.amp", sdp(1280, 720)),
            ("/axis-media/media.amp?camera=2", sdp(1920, 1080)),
            ("/axis-media/media.amp?camera=3", sdp(640, 360)),
        ],
        ..MockSpec::default()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(status.streams.len(), 3);
    assert!(main_url(&status).unwrap().ends_with("?camera=2"));
    assert!(sub_url(&status).unwrap().ends_with("?camera=3"));
}

#[tokio::test]
async fn a_camera_with_only_a_main_stream_has_no_grid_stream() {
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/Streaming/Channels/101", sdp(1920, 1080))],
        ..MockSpec::default()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found));
    assert!(status.main_stream_id.is_some());
    assert_eq!(status.sub_stream_id, None);
    assert_eq!(status.streams.len(), 1);
}

#[tokio::test]
async fn found_streams_are_pinned_to_the_camera_ip_and_port_without_credentials() {
    let mock = mock_rtsp(hikvision()).await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    for stream in &status.streams {
        let url = stream.url.clone().expect("url");
        assert!(
            url.starts_with(&format!("rtsp://127.0.0.1:{}/", mock.port())),
            "{url}"
        );
        assert!(!url.contains('@') && !url.contains(PASS), "{url}");
    }
    let candidate = status.candidate.expect("candidate");
    let camera = service
        .build_camera(&candidate.candidate_id, "s1", Some("s2"), None)
        .expect("camera");
    assert_eq!(camera.username.as_deref(), Some(USER));
    assert_eq!(camera.password_b64, Some(STANDARD.encode(PASS)));
    assert!(!camera.url.contains('@'));
    assert_eq!(camera.onvif, None);
}

// Sign-in budget: no account lockout --------------------------------------------

#[tokio::test]
async fn rejected_credentials_stop_after_two_tries() {
    let mock = mock_rtsp(hikvision()).await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::CredentialsRejected),
        "{status:?}"
    );
    assert!(status
        .message
        .contains("refused that username and password over RTSP"));
    assert!(
        status.message.contains("sent it twice"),
        "{}",
        status.message
    );
    assert_eq!(status.sign_ins_unaccepted, 2);
    assert_eq!(mock.authenticated(), 2);
    assert_eq!(service.detect_auth_failures(&status.detect_id), Some(2));
    let seen = mock.seen().len();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(mock.seen().len(), seen, "nothing more after stopping");
}

#[tokio::test]
async fn a_403_counts_as_a_rejection() {
    let mock = mock_rtsp(MockSpec {
        reject_all: Some(403),
        ..hikvision()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::CredentialsRejected));
    assert_eq!(mock.authenticated(), 2);
}

#[tokio::test]
async fn a_stale_nonce_is_retried_not_counted() {
    let mock = mock_rtsp(MockSpec {
        stale_once: true,
        ..hikvision()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(service.detect_auth_failures(&status.detect_id), Some(0));
}

#[tokio::test]
async fn no_credentials_stop_at_the_first_challenge() {
    let mock = mock_rtsp(hikvision()).await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(None)).await;
    assert_eq!(status.outcome, Some(DetectOutcome::CredentialsNeeded));
    assert_eq!(mock.describes().len(), 1);
    assert_eq!(mock.authenticated(), 0);
}

#[tokio::test]
async fn a_basic_only_camera_gets_no_password_without_the_opt_in() {
    let mock = mock_rtsp(MockSpec {
        auth: MockAuth::Basic,
        ..hikvision()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::PasswordTextNeeded));
    assert!(mock.seen().iter().all(|s| s.authorization.is_none()));

    let mut opted_in = request(Some(PASS));
    if let Some(creds) = opted_in.credentials.as_mut() {
        creds.allow_password_text = true;
    }
    let status = detect(&service, opted_in).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert!(mock
        .seen()
        .iter()
        .filter_map(|s| s.authorization.as_deref())
        .all(|a| a.starts_with("Basic ")));
}

#[tokio::test]
async fn wrong_paths_after_good_credentials_do_not_count_as_failures() {
    // Only the last generic path answers: every other one is a 404 after
    // sign-in.
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/1", sdp(1280, 720)), ("/2", sdp(640, 360))],
        ..MockSpec::default()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(service.detect_auth_failures(&status.detect_id), Some(0));
    assert!(mock.describes().len() > 20);
    assert!(main_url(&status).unwrap().ends_with("/1"));
    assert!(sub_url(&status).unwrap().ends_with("/2"));
}

#[tokio::test]
async fn a_wrong_password_costs_two_sign_ins_across_onvif_and_rtsp() {
    // The ONVIF service and the RTSP server both refuse it.
    let device = fake_device_at(true, "127.0.0.1", 0).await;
    let mock = mock_rtsp(hikvision()).await;
    let mut cfg = config(vec![mock.port()]);
    cfg.onvif_ports = vec![device.http_port];
    let service = DiscoveryService::for_test(device.udp_port).with_detect_config(cfg);
    let status = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::CredentialsRejected),
        "{status:?}"
    );
    let onvif = device.signed.load(Ordering::SeqCst);
    let rtsp = mock.authenticated();
    assert_eq!((onvif, rtsp), (1, 1), "every password-bearing request");
    assert_eq!(device.refused.load(Ordering::SeqCst), 1);
    assert_eq!(status.sign_ins_unaccepted, 2);
    assert_eq!(status.onvif_device_url, None);
    assert!(
        status.message.contains("over ONVIF and over RTSP")
            && status.message.contains("sent it twice"),
        "{}",
        status.message
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        device.signed.load(Ordering::SeqCst) + mock.authenticated(),
        2
    );
}

#[tokio::test]
async fn an_onvif_refusal_with_no_rtsp_port_says_so() {
    let device = fake_device_at(true, "127.0.0.1", 0).await;
    let mut cfg = config(vec![closed_port()]);
    cfg.onvif_ports = vec![device.http_port];
    let service = DiscoveryService::for_test(device.udp_port).with_detect_config(cfg);
    let status = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::CredentialsRejected),
        "{status:?}"
    );
    assert_eq!(device.signed.load(Ordering::SeqCst), 1);
    assert!(
        status.message.contains("over ONVIF")
            && status.message.contains("sent it once")
            && status.message.contains("No RTSP port answered"),
        "{}",
        status.message
    );
    assert!(!status.message.contains("twice"));
}

#[tokio::test]
async fn re_sent_describes_count_in_the_whole_check() {
    // A camera that hangs up on a wrong password: each DESCRIBE answer is
    // sent twice (the second on a new connection). Two in all, then nothing.
    let mock = mock_rtsp(MockSpec {
        hang_up_on_wrong: true,
        ..hikvision()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::SignInUnconfirmed),
        "{status:?}"
    );
    assert_eq!(mock.authenticated(), 2, "{:?}", mock.describes());
    assert_eq!(status.sign_ins_unaccepted, 2);
    assert!(
        status.message.contains("no clear answer"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains("sent it twice"),
        "{}",
        status.message
    );
}

#[tokio::test]
async fn an_error_after_the_password_is_not_taken_as_accepted() {
    // A camera that answers a wrong password with 400: never accepted, so
    // one at a time and two in all.
    let mock = mock_rtsp(MockSpec {
        reject_all: Some(400),
        reply_delay: Duration::from_millis(20),
        ..hikvision()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::SignInUnconfirmed),
        "{status:?}"
    );
    assert_eq!(mock.authenticated(), 2);
    assert_eq!(mock.max_parallel.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn grid_and_extra_streams_count_while_the_password_is_unconfirmed() {
    // The main stream needs no password, the others do, and it is wrong:
    // asked one at a time, and no more than the budget.
    let mock = mock_rtsp(MockSpec {
        routes: vec![
            ("/axis-media/media.amp", sdp(1920, 1080)),
            ("/axis-media/media.amp?resolution=640x360", sdp(640, 360)),
            ("/axis-media/media.amp?camera=2", sdp(1920, 1080)),
        ],
        open_paths: vec!["/axis-media/media.amp"],
        server: Some("AXIS"),
        reply_delay: Duration::from_millis(20),
        ..MockSpec::default()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found), "{status:?}");
    assert_eq!(status.streams.len(), 1);
    assert_eq!(mock.authenticated(), 2, "{:?}", mock.describes());
    assert_eq!(mock.max_parallel.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_refused_password_is_remembered_for_the_address_until_it_changes() {
    let mock = mock_rtsp(hikvision()).await;
    let service = service(config(vec![mock.port()]));
    let first = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(first.outcome, Some(DetectOutcome::CredentialsRejected));
    assert_eq!(mock.authenticated(), 2);
    let requests = mock.seen().len();

    // Load Streams again with the same password: nothing is sent.
    let again = start(&service, request(Some("wrong-password"))).await;
    assert_eq!(again.status, "done", "{again:?}");
    assert_eq!(again.outcome, Some(DetectOutcome::CredentialsRejected));
    assert!(
        again.message.contains("in the last 10 minutes"),
        "{}",
        again.message
    );
    assert_eq!(mock.seen().len(), requests, "no request at all");

    // Another password starts a new budget.
    let other = detect(&service, request(Some("other-wrong"))).await;
    assert_eq!(other.outcome, Some(DetectOutcome::CredentialsRejected));
    assert_eq!(mock.authenticated(), 4);
    assert!(!other.message.contains("10 minutes"), "{}", other.message);

    // Ten minutes later the same password may be tried again.
    service.age_sign_ins_for_test(Ipv4Addr::LOCALHOST, REMEMBER_FOR);
    let later = detect(&service, request(Some("other-wrong"))).await;
    assert_eq!(later.outcome, Some(DetectOutcome::CredentialsRejected));
    assert_eq!(mock.authenticated(), 6);

    // The right password is found, and forgets what was refused.
    let right = detect(&service, request(Some(PASS))).await;
    assert_eq!(right.outcome, Some(DetectOutcome::Found), "{right:?}");
    let after = detect(&service, request(Some(PASS))).await;
    assert_eq!(after.outcome, Some(DetectOutcome::Found));
}

#[tokio::test]
async fn one_refusal_remembered_leaves_one_try() {
    // ONVIF refused once (no RTSP port); the next check has one try left.
    let device = fake_device_at(true, "127.0.0.1", 0).await;
    let mut cfg = config(vec![closed_port()]);
    cfg.onvif_ports = vec![device.http_port];
    let service = DiscoveryService::for_test(device.udp_port).with_detect_config(cfg.clone());
    let first = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(first.sign_ins_unaccepted, 1);
    // The camera's RTSP server is back.
    let mock = mock_rtsp(hikvision()).await;
    cfg.rtsp_ports = vec![mock.port()];
    let service = service_with_memory_of(service, cfg);
    let second = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(second.outcome, Some(DetectOutcome::CredentialsRejected));
    assert_eq!(
        device.signed.load(Ordering::SeqCst) + mock.authenticated(),
        2,
        "two in all, across both checks"
    );
    assert!(second.message.contains("in the last 10 minutes"));
}

/// The same service (its memory of sign-ins) with another detection config.
fn service_with_memory_of(service: DiscoveryService, config: DetectConfig) -> DiscoveryService {
    service.with_detect_config(config)
}

#[tokio::test]
async fn a_typed_web_port_is_not_asked_over_rtsp() {
    let (web, _lines, _task) = logging_http_server().await;
    let service = service(config(vec![web]));
    let mut req = request(Some(PASS));
    req.port = Some(80);
    let status = detect(&service, req).await;
    assert_eq!(
        status.outcome,
        Some(DetectOutcome::NoRtspPort),
        "{status:?}"
    );
    assert!(
        status.message.contains(&format!("(tried {web})")),
        "{}",
        status.message
    );
}

#[tokio::test]
async fn onvif_never_sends_the_password_in_a_soap_version_the_camera_did_not_understand() {
    use crate::discovery::onvif::{OnvifError, SoapClient};
    // SOAP 1.2 is not understood; SOAP 1.1 asks for a sign-in and refuses it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let port = listener.local_addr().expect("addr").port();
    let signed = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let seen = Arc::clone(&signed);
    let _task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if String::from_utf8_lossy(&request).contains("</s:Envelope>") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&request);
                let v12 = text.contains("http://www.w3.org/2003/05/soap-envelope");
                if text.contains("<Username>") {
                    seen.lock().unwrap().push(if v12 { "1.2" } else { "1.1" });
                }
                let body = if v12 {
                    "<s:Envelope><s:Body><s:Fault><s:Code><s:Value>s:VersionMismatch</s:Value></s:Code></s:Fault></s:Body></s:Envelope>"
                } else {
                    "<s:Envelope><s:Body><s:Fault><faultcode>ter:NotAuthorized</faultcode></s:Fault></s:Body></s:Envelope>"
                };
                let reply = format!(
                    "HTTP/1.1 400 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    let budget = Arc::new(AuthBudget::new(2, None));
    let client = SoapClient::new()
        .expect("client")
        .with_budget(Arc::clone(&budget), 1);
    let creds = credentials("wrong");
    let url = format!("http://127.0.0.1:{port}/onvif/device_service");
    let result = client
        .call(&url, "<tds:GetDeviceInformation/>", Some(&creds))
        .await;
    assert_eq!(result, Err(OnvifError::Unauthorized));
    assert_eq!(signed.lock().unwrap().clone(), vec!["1.1"]);
    let tally = budget.tally();
    assert_eq!((tally.onvif_sent, tally.onvif_refused), (1, 1));
    // Spent for ONVIF: a second call sends no password.
    let _ = client
        .call(&url, "<tds:GetDeviceInformation/>", Some(&creds))
        .await;
    assert_eq!(signed.lock().unwrap().len(), 1);
}

// Stopping, time limits and how many at once ------------------------------------

#[tokio::test]
async fn cancelling_stops_the_probe_promptly() {
    let mock = mock_rtsp(MockSpec {
        reply_delay: Duration::from_secs(1),
        ..hikvision()
    })
    .await;
    let mut cfg = config(vec![mock.port()]);
    cfg.rtsp.reply = Duration::from_secs(3);
    let service = service(cfg);
    let started = start(&service, request(Some(PASS))).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cancelled_at = Instant::now();
    service.detect_cancel(&started.detect_id).expect("cancel");
    let status = finished(&service, &started.detect_id).await;
    assert!(cancelled_at.elapsed() < Duration::from_millis(300));
    assert_eq!(status.outcome, Some(DetectOutcome::Cancelled));
    assert_eq!(status.message, "Stopped.");
    let connections = mock.connections.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mock.connections.load(Ordering::SeqCst), connections);
    assert!(mock
        .seen()
        .iter()
        .all(|s| s.at <= cancelled_at + Duration::from_millis(50)));
}

#[tokio::test]
async fn an_abandoned_probe_stops_by_itself() {
    let mock = mock_rtsp(MockSpec {
        reply_delay: Duration::from_secs(2),
        ..hikvision()
    })
    .await;
    let mut cfg = config(vec![mock.port()]);
    cfg.rtsp.reply = Duration::from_secs(5);
    cfg.idle_abandon = Duration::from_millis(300);
    let service = service(cfg);
    let started = start(&service, request(Some(PASS))).await;
    // Nobody polls.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let status = service
        .detect_status(&started.detect_id, &[])
        .expect("status");
    assert_eq!(status.status, "done");
    assert_eq!(status.outcome, Some(DetectOutcome::Cancelled));
}

#[tokio::test]
async fn a_silent_camera_is_bounded_by_the_timeouts() {
    let silent = mock_rtsp(MockSpec {
        silent: true,
        ..MockSpec::default()
    })
    .await;
    let service = service(config(vec![silent.port()]));
    let began = Instant::now();
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::NoRtspPort));
    assert!(
        began.elapsed() < Duration::from_millis(1500),
        "{:?}",
        began.elapsed()
    );

    // A camera that answers too slowly hits the overall limit.
    let slow = mock_rtsp(MockSpec {
        reply_delay: Duration::from_secs(5),
        ..hikvision()
    })
    .await;
    let mut cfg = config(vec![slow.port()]);
    cfg.rtsp.reply = Duration::from_secs(10);
    cfg.deadline = Duration::from_millis(600);
    let service = DiscoveryService::for_test(closed_port()).with_detect_config(cfg);
    let began = Instant::now();
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::TimedOut), "{status:?}");
    assert!(
        began.elapsed() < Duration::from_millis(1200),
        "{:?}",
        began.elapsed()
    );
}

#[tokio::test]
async fn describes_never_exceed_the_concurrency_limit() {
    // Wrong password: never confirmed, so one at a time.
    let mock = mock_rtsp(MockSpec {
        reply_delay: Duration::from_millis(30),
        ..hikvision()
    })
    .await;
    let service = service(config(vec![mock.port()]));
    let status = detect(&service, request(Some("wrong-password"))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::CredentialsRejected));
    assert_eq!(mock.max_parallel.load(Ordering::SeqCst), 1);

    // Confirmed (404s after sign-in): at most four at once.
    let mock = mock_rtsp(MockSpec {
        routes: vec![("/1", sdp(1280, 720))],
        reply_delay: Duration::from_millis(30),
        ..MockSpec::default()
    })
    .await;
    let service =
        DiscoveryService::for_test(closed_port()).with_detect_config(config(vec![mock.port()]));
    let status = detect(&service, request(Some(PASS))).await;
    assert_eq!(status.outcome, Some(DetectOutcome::Found));
    let most = mock.max_parallel.load(Ordering::SeqCst);
    assert!((2..=4).contains(&most), "{most}");
}

#[tokio::test]
async fn a_third_probe_at_once_is_refused() {
    let mock = mock_rtsp(MockSpec {
        reply_delay: Duration::from_secs(2),
        ..hikvision()
    })
    .await;
    let port = mock.port();
    let second_camera = mock_rtsp_on(
        MockSpec {
            reply_delay: Duration::from_secs(2),
            ..hikvision()
        },
        "127.0.0.2",
        port,
    )
    .await;
    let mut cfg = config(vec![port]);
    cfg.rtsp.reply = Duration::from_secs(5);
    let service = service(cfg);
    let at = |address: &str| DetectRequest {
        address: address.into(),
        ..request(Some(PASS))
    };
    let first = start(&service, at("127.0.0.1")).await;
    let second = start(&service, at("127.0.0.2")).await;
    let third = service.detect_start(at("127.0.0.3"), &[]).await;
    assert_eq!(
        third.err().map(|e| e.0).as_deref(),
        Some("Another camera is being checked; wait for it to finish.")
    );
    service.detect_cancel(&first.detect_id).expect("cancel");
    service.detect_cancel(&second.detect_id).expect("cancel");
    finished(&service, &first.detect_id).await;
    // With one finished, another may start.
    let fourth = start(&service, at("127.0.0.3")).await;
    service.detect_cancel(&fourth.detect_id).expect("cancel");
    drop(second_camera);
}

#[tokio::test]
async fn one_address_is_checked_once_at_a_time_even_after_stop() {
    let mock = mock_rtsp(MockSpec {
        reply_delay: Duration::from_secs(2),
        ..hikvision()
    })
    .await;
    let mut cfg = config(vec![mock.port()]);
    cfg.rtsp.reply = Duration::from_secs(5);
    let service = service(cfg);
    let first = start(&service, request(Some(PASS))).await;
    let again = service.detect_start(request(Some(PASS)), &[]).await;
    assert_eq!(
        again.err().map(|e| e.0).as_deref(),
        Some("This camera is already being checked; wait for that check to finish.")
    );
    // Stop, then Load Streams at once: still refused until the first ends.
    service.detect_cancel(&first.detect_id).expect("cancel");
    let status = service
        .detect_status(&first.detect_id, &[])
        .expect("status");
    if status.status == "running" {
        assert!(service
            .detect_start(request(Some(PASS)), &[])
            .await
            .is_err());
    }
    finished(&service, &first.detect_id).await;
    let next = start(&service, request(Some(PASS))).await;
    service.detect_cancel(&next.detect_id).expect("cancel");
}

#[tokio::test]
async fn expired_detect_ids_are_refused() {
    let service = service(config(vec![closed_port()]));
    assert!(service.detect_status("nope", &[]).is_err());
    assert!(service.detect_cancel("nope").is_err());
    // From the portal only private networks: checked before anything is sent.
    let mut portal = request(Some(PASS));
    portal.from_portal = true;
    portal.address = "8.8.8.8".into();
    assert!(service.detect_start(portal, &[]).await.is_err());
    let mut bad = request(Some(PASS));
    bad.address = "user:pw@127.0.0.1".into();
    let error = service.detect_start(bad, &[]).await.expect_err("refused");
    assert!(!error.0.contains("pw"));
}

// No password in logs, statuses or errors ---------------------------------------

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn secrets(password: &str) -> Vec<String> {
    vec![
        password.to_owned(),
        STANDARD.encode(password),
        STANDARD.encode(format!("{USER}:{password}")),
    ]
}

fn assert_clean(text: &str, password: &str, what: &str) {
    for secret in secrets(password) {
        assert!(!text.contains(&secret), "{what} carries a secret: {text}");
    }
}

#[tokio::test]
async fn no_password_reaches_logs_statuses_or_errors() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = crate::logging::test_capture::set_default(subscriber);

    let wrong = "Wr0ng-pw!";
    let digest = mock_rtsp(hikvision()).await;
    let basic = mock_rtsp(MockSpec {
        auth: MockAuth::Basic,
        ..hikvision()
    })
    .await;
    let service = service(config(vec![digest.port()]));
    let basic_service =
        DiscoveryService::for_test(closed_port()).with_detect_config(config(vec![basic.port()]));
    let mut seen_json = Vec::new();
    for (service, password, outcome) in [
        (&service, PASS, DetectOutcome::Found),
        (&service, wrong, DetectOutcome::CredentialsRejected),
        (&basic_service, PASS, DetectOutcome::PasswordTextNeeded),
    ] {
        let started = start(service, request(Some(password))).await;
        seen_json.push((password, serde_json::to_string(&started).unwrap()));
        let status = finished(service, &started.detect_id).await;
        assert_eq!(status.outcome, Some(outcome));
        seen_json.push((password, serde_json::to_string(&status).unwrap()));
        assert_clean(&status.message, password, "message");
    }
    for (password, json) in &seen_json {
        assert_clean(json, password, "status");
    }
    let shown = format!("{:?}", request(Some(PASS)));
    assert_clean(&shown, PASS, "debug output");
    assert!(!shown.contains(USER), "{shown}");
    let mut bad = request(Some(PASS));
    bad.address = format!("{USER}:{PASS}@127.0.0.1");
    let error = service.detect_start(bad, &[]).await.expect_err("refused");
    assert_clean(&error.0, PASS, "error");
    for error in [
        service.detect_status("nope", &[]).err().unwrap().0,
        service.detect_cancel("nope").err().unwrap().0,
    ] {
        assert_clean(&error, PASS, "error");
    }
    let logs = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(
        logs.contains("Camera stream detection"),
        "logs were captured"
    );
    assert_clean(&logs, PASS, "log");
    assert_clean(&logs, wrong, "log");
    // The credentials did reach the camera (Digest, never the password).
    assert!(digest.authenticated() > 0);
}
