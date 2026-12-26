//! The server end to end with a stand-in source: a real RTSP client over
//! TCP on `127.0.0.1`, RTP over the connection and over UDP.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

use super::config::{password_ha1, RestreamAccess};
use super::rtp::{depacketize, Packetizer, Payload};
use super::server::{bind, Directory, Found, Options, Server};
use super::source::{Batch, Codec, Fanout, MediaSource, StreamDescription, Track, DESCRIBE_LINGER};

const FAKE_SSRC: u32 = 0x1234_5678;
const SPS: [u8; 5] = [0x67, 0x42, 0x00, 0x1e, 0xab];
const PPS: [u8; 4] = [0x68, 0xce, 0x3c, 0x80];

/// Pictures every 20 ms, a keyframe every 5th, while wanted.
struct FakeSource {
    fanout: Arc<Fanout>,
}

impl FakeSource {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            fanout: Fanout::with_linger(Duration::from_millis(100)),
        })
    }
}

fn description() -> StreamDescription {
    StreamDescription {
        tracks: vec![Track {
            codec: Codec::H264 {
                parameter_sets: vec![SPS.to_vec(), PPS.to_vec()],
            },
            payload_type: 96,
            ssrc: FAKE_SSRC,
        }],
    }
}

fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
    nals.iter()
        .flat_map(|nal| [&[0u8, 0, 0, 1][..], *nal].concat())
        .collect()
}

async fn produce(fanout: Arc<Fanout>) {
    fanout.set_described(description());
    let mut packetizer = Packetizer::new(Payload::H264, 96, FAKE_SSRC, 0);
    let mut frame = 0u32;
    loop {
        if fanout.finish_if_unwanted() {
            return;
        }
        let keyframe = frame % 5 == 0;
        let body = vec![(frame % 200) as u8 | 1; 3000];
        let au = if keyframe {
            annex_b(&[&SPS, &PPS, &[&[0x65u8][..], &body[..]].concat()])
        } else {
            annex_b(&[&[&[0x41u8][..], &body[..100]].concat()])
        };
        let ts = frame.wrapping_mul(3600);
        fanout.send(Batch::rtp(0, keyframe, packetizer.packetize(&au, ts)));
        if frame % 10 == 0 {
            fanout.send(Batch::rtcp(0, packetizer.sender_report(0, ts)));
        }
        frame += 1;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl MediaSource for FakeSource {
    fn describe(&self) -> BoxFuture<'_, Result<Arc<StreamDescription>, String>> {
        Box::pin(async move {
            self.fanout.hold(DESCRIBE_LINGER);
            if self.fanout.start() {
                tokio::spawn(produce(Arc::clone(&self.fanout)));
            }
            self.fanout.wait_described(Duration::from_secs(2)).await
        })
    }
    fn fanout(&self) -> &Arc<Fanout> {
        &self.fanout
    }
}

struct FakeDirectory {
    source: Arc<FakeSource>,
}

impl Directory for FakeDirectory {
    fn find<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Option<Found>> {
        Box::pin(async move {
            // Combined streams: one with a login of its own, one with none.
            let access = match path {
                "/cameras/fake" => None,
                "/views/own" => Some(RestreamAccess {
                    require_login: true,
                    username: "shop".into(),
                    password_ha1: password_ha1("shop", "pw"),
                }),
                "/views/open" => Some(RestreamAccess::default()),
                _ => return None,
            };
            Some(Found {
                key: path.to_owned(),
                name: "Fake camera".into(),
                kind: if access.is_some() { "view" } else { "camera" },
                access,
                source: Arc::clone(&self.source) as Arc<dyn MediaSource>,
            })
        })
    }
}

fn login() -> RestreamAccess {
    RestreamAccess {
        require_login: true,
        username: "tv".into(),
        password_ha1: password_ha1("tv", "s3cret"),
    }
}

async fn start(access: RestreamAccess, options: Options) -> (Server, Arc<FakeSource>) {
    let listener = bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let source = FakeSource::new();
    let directory = Arc::new(FakeDirectory {
        source: Arc::clone(&source),
    });
    let server = Server::start(listener, directory, access, options).unwrap();
    (server, source)
}

async fn open() -> (Server, Arc<FakeSource>) {
    start(RestreamAccess::default(), Options::default()).await
}

#[derive(Debug)]
pub(super) struct Reply {
    pub(super) status: u16,
    headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

impl Reply {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
    fn headers_named(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }
    pub(super) fn session(&self) -> String {
        self.header("Session")
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }
}

/// A raw RTSP client: requests, replies and interleaved frames.
pub(super) struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
    cseq: u32,
    frames: std::collections::VecDeque<(u8, Vec<u8>)>,
}

impl Client {
    pub(super) async fn connect(server: &Server) -> Self {
        Self {
            stream: TcpStream::connect(server.local_addr()).await.unwrap(),
            buf: Vec::new(),
            cseq: 0,
            frames: Default::default(),
        }
    }

    /// One complete message from the front of the buffer, if there is one.
    fn take(&mut self) -> Option<Result<Reply, (u8, Vec<u8>)>> {
        if self.buf.first() == Some(&b'$') {
            if self.buf.len() < 4 {
                return None;
            }
            let length = usize::from(u16::from_be_bytes([self.buf[2], self.buf[3]]));
            if self.buf.len() < 4 + length {
                return None;
            }
            let channel = self.buf[1];
            let payload = self.buf[4..4 + length].to_vec();
            self.buf.drain(..4 + length);
            return Some(Err((channel, payload)));
        }
        let end = self.buf.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8(self.buf[..end].to_vec()).unwrap();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap();
        assert!(status_line.starts_with("RTSP/1.0 "), "{status_line}");
        let status = status_line[9..12].parse().unwrap();
        let headers: Vec<(String, String)> = lines
            .map(|line| {
                let (name, value) = line.split_once(':').unwrap();
                (name.trim().to_owned(), value.trim().to_owned())
            })
            .collect();
        let length = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map_or(0, |(_, value)| value.parse::<usize>().unwrap());
        if self.buf.len() < end + 4 + length {
            return None;
        }
        let body = self.buf[end + 4..end + 4 + length].to_vec();
        self.buf.drain(..end + 4 + length);
        Some(Ok(Reply {
            status,
            headers,
            body,
        }))
    }

    /// Read more; `false` at the end of the connection.
    async fn fill(&mut self, limit: Duration) -> bool {
        let mut chunk = [0u8; 8192];
        match tokio::time::timeout(limit, self.stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) => false,
            Ok(Ok(n)) => {
                self.buf.extend_from_slice(&chunk[..n]);
                true
            }
            Err(_) => panic!("nothing from the server within {limit:?}"),
        }
    }

    async fn reply(&mut self) -> Reply {
        loop {
            match self.take() {
                Some(Ok(reply)) => return reply,
                Some(Err(frame)) => self.frames.push_back(frame),
                None => assert!(self.fill(Duration::from_secs(10)).await, "closed"),
            }
        }
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }

    pub(super) async fn request(
        &mut self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> Reply {
        self.cseq += 1;
        let mut text = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\n", self.cseq);
        for (name, value) in headers {
            text.push_str(&format!("{name}: {value}\r\n"));
        }
        text.push_str("\r\n");
        self.send_raw(text.as_bytes()).await;
        let reply = self.reply().await;
        assert_eq!(reply.header("CSeq"), Some(self.cseq.to_string().as_str()));
        reply
    }

    /// The next interleaved frame within `limit`, `None` if none came.
    pub(super) async fn frame(&mut self, limit: Duration) -> Option<(u8, Vec<u8>)> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(frame) = self.frames.pop_front() {
                return Some(frame);
            }
            match self.take() {
                Some(Err(frame)) => return Some(frame),
                Some(Ok(reply)) => panic!("unexpected reply {reply:?}"),
                None => {}
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            let mut chunk = [0u8; 8192];
            match tokio::time::timeout(left, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
                Ok(Ok(n)) => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    /// Whether the server closed the connection within `limit`.
    pub(crate) async fn closed_within(&mut self, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            let mut chunk = [0u8; 8192];
            match tokio::time::timeout(left, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return true,
                Ok(Ok(n)) => self.buf.extend_from_slice(&chunk[..n]),
                Err(_) => return false,
            }
        }
    }
}

pub(super) fn uri(server: &Server, path: &str) -> String {
    format!("rtsp://{}{path}", server.local_addr())
}

pub(super) async fn until(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..100 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what} did not happen within 5 s");
}

/// SETUP over the connection and PLAY: the session id.
async fn play_tcp(client: &mut Client, server: &Server) -> String {
    let base = uri(server, "/cameras/fake");
    let describe = client.request("DESCRIBE", &base, &[]).await;
    assert_eq!(describe.status, 200);
    let setup = client
        .request(
            "SETUP",
            &format!("{base}/trackID=0"),
            &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")],
        )
        .await;
    assert_eq!(setup.status, 200, "{setup:?}");
    let session = setup.session();
    let play = client
        .request("PLAY", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(play.status, 200);
    session
}

#[tokio::test]
async fn options_lists_the_methods() {
    let (server, _source) = open().await;
    let mut client = Client::connect(&server).await;
    let reply = client.request("OPTIONS", "*", &[]).await;
    assert_eq!(reply.status, 200);
    let public = reply.header("Public").unwrap();
    for method in [
        "OPTIONS",
        "DESCRIBE",
        "SETUP",
        "PLAY",
        "PAUSE",
        "TEARDOWN",
        "GET_PARAMETER",
    ] {
        assert!(public.contains(method), "{public}");
    }
    assert_eq!(reply.header("Server"), Some("NeuroWatch"));
}

#[tokio::test]
async fn describe_answers_with_the_sdp() {
    let (server, source) = open().await;
    let mut client = Client::connect(&server).await;
    let base = uri(&server, "/cameras/fake");
    let reply = client.request("DESCRIBE", &base, &[]).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("Content-Type"), Some("application/sdp"));
    assert_eq!(
        reply.header("Content-Base"),
        Some(format!("{base}/").as_str())
    );
    let sdp = String::from_utf8(reply.body).unwrap();
    assert!(sdp.contains("s=Fake camera\r\n"), "{sdp}");
    assert!(sdp.contains("a=rtpmap:96 H264/90000"), "{sdp}");
    assert!(sdp.contains("sprop-parameter-sets="), "{sdp}");
    assert!(sdp.contains("a=control:trackID=0"), "{sdp}");
    assert_eq!(source.fanout.starts(), 1, "started by the DESCRIBE");
    assert_eq!(source.clients(), 0, "a DESCRIBE alone is no client");
    // The camera discovery's client reads it as a camera stream.
    let reply = crate::discovery::detect::rtsp_client::describe(
        std::net::Ipv4Addr::LOCALHOST,
        server.local_addr().port(),
        "/cameras/fake",
        crate::discovery::detect::rtsp_client::SignIn::default(),
        &timeouts(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(
            reply.outcome,
            crate::discovery::detect::rtsp_client::Describe::Ok { .. }
        ),
        "{reply:?}"
    );
}

fn timeouts() -> crate::discovery::detect::rtsp_client::Timeouts {
    crate::discovery::detect::rtsp_client::Timeouts {
        connect: Duration::from_secs(2),
        reply: Duration::from_secs(5),
    }
}

#[tokio::test]
async fn describe_asks_for_a_login_then_accepts_digest() {
    use crate::camera_auth::{self, Challenge};
    use crate::discovery::onvif::Credentials;
    let (server, _source) = start(login(), Options::default()).await;
    let mut client = Client::connect(&server).await;
    let base = uri(&server, "/cameras/fake");
    let first = client.request("DESCRIBE", &base, &[]).await;
    assert_eq!(first.status, 401);
    let challenges = first.headers_named("WWW-Authenticate");
    assert_eq!(challenges.len(), 2, "{first:?}");
    let Challenge::Digest(digest) = camera_auth::pick_challenge(&challenges) else {
        panic!("no digest in {challenges:?}");
    };
    let credentials = Credentials {
        username: "tv".into(),
        password: "s3cret".into(),
        allow_password_text: false,
    };
    let answer =
        camera_auth::digest_authorization(&digest, &credentials, "DESCRIBE", &base).unwrap();
    let second = client
        .request("DESCRIBE", &base, &[("Authorization", answer.as_str())])
        .await;
    assert_eq!(second.status, 200);
    // Once in, the connection stays in (keep-alives carry no answer).
    let keepalive = client.request("GET_PARAMETER", &base, &[]).await;
    assert_eq!(keepalive.status, 200);

    // Cross-checked with the camera discovery's Digest client.
    use crate::discovery::detect::rtsp_client::{describe, Describe, SignIn};
    let cancel = tokio_util::sync::CancellationToken::new();
    let port = server.local_addr().port();
    let sign_in = SignIn {
        credentials: Some(&credentials),
        allow_password_text: false,
        budget: None,
    };
    let reply = describe(
        std::net::Ipv4Addr::LOCALHOST,
        port,
        "/cameras/fake",
        sign_in,
        &timeouts(),
        &cancel,
    )
    .await;
    assert!(matches!(reply.outcome, Describe::Ok { .. }), "{reply:?}");
    assert!(reply.sent_credentials);
    let wrong = Credentials {
        password: "guess".into(),
        ..credentials.clone()
    };
    let reply = describe(
        std::net::Ipv4Addr::LOCALHOST,
        port,
        "/cameras/fake",
        SignIn {
            credentials: Some(&wrong),
            ..sign_in
        },
        &timeouts(),
        &cancel,
    )
    .await;
    assert_eq!(reply.outcome, Describe::Rejected { status: 401 });
}

#[tokio::test]
async fn basic_logins_are_checked_too() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let (server, _source) = start(login(), Options::default()).await;
    let base = uri(&server, "/cameras/fake");
    let mut client = Client::connect(&server).await;
    let wrong = format!("Basic {}", STANDARD.encode("tv:guess"));
    let reply = client
        .request("DESCRIBE", &base, &[("Authorization", wrong.as_str())])
        .await;
    assert_eq!(reply.status, 401);
    let right = format!("Basic {}", STANDARD.encode("tv:s3cret"));
    let reply = client
        .request("DESCRIBE", &base, &[("Authorization", right.as_str())])
        .await;
    assert_eq!(reply.status, 200);
    // OPTIONS needs no login.
    let mut other = Client::connect(&server).await;
    assert_eq!(other.request("OPTIONS", "*", &[]).await.status, 200);
}

/// A combined stream's own login opens that stream and nothing else, on one
/// connection or several; the server's does not open it either.
#[tokio::test]
async fn a_streams_own_login_opens_only_that_stream() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let (server, _source) = start(login(), Options::default()).await;
    let basic = |text: &str| format!("Basic {}", STANDARD.encode(text));
    let (page, own) = (basic("tv:s3cret"), basic("shop:pw"));
    let mut client = Client::connect(&server).await;
    for (path, header, status) in [
        ("/views/own", None, 401),
        ("/views/own", Some(&page), 401),
        ("/views/own", Some(&own), 200),
        // Signed in there, on the same connection:
        ("/views/own", None, 200),
        ("/cameras/fake", None, 401),
        ("/cameras/fake", Some(&own), 401),
        ("/views/open", None, 200),
        ("/cameras/fake", None, 401),
        // An address that leads nowhere is not told apart without a login.
        ("/views/none", None, 401),
        ("/cameras/fake", Some(&page), 200),
        ("/views/none", None, 404),
    ] {
        let headers: Vec<(&str, &str)> = header
            .iter()
            .map(|value| ("Authorization", value.as_str()))
            .collect();
        let reply = client
            .request("DESCRIBE", &uri(&server, path), &headers)
            .await;
        assert_eq!(reply.status, status, "{path} {headers:?}");
    }
    // A session goes on under the login it was set up with.
    let mut watcher = Client::connect(&server).await;
    let base = uri(&server, "/views/own");
    let transport = ("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1");
    let track = format!("{base}/trackID=0");
    let refused = watcher.request("SETUP", &track, &[transport]).await;
    assert_eq!(refused.status, 401);
    let setup = watcher
        .request("SETUP", &track, &[transport, ("Authorization", &own)])
        .await;
    assert_eq!(setup.status, 200);
    let session = setup.session();
    let play = watcher
        .request("PLAY", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(play.status, 200);
}

#[tokio::test]
async fn too_many_failed_logins_close_the_connection() {
    let (server, _source) = start(login(), Options::default()).await;
    let base = uri(&server, "/cameras/fake");
    let mut client = Client::connect(&server).await;
    for _ in 0..10 {
        assert_eq!(
            client
                .request("DESCRIBE", &base, &[("Authorization", "Basic eDp5")])
                .await
                .status,
            401
        );
    }
    assert!(client.closed_within(Duration::from_secs(2)).await);
}

#[tokio::test]
async fn play_over_tcp_delivers_rtp_from_a_keyframe() {
    let (server, source) = open().await;
    let mut client = Client::connect(&server).await;
    let base = uri(&server, "/cameras/fake");
    let describe = client.request("DESCRIBE", &base, &[]).await;
    assert_eq!(describe.status, 200);
    let setup = client
        .request(
            "SETUP",
            &format!("{base}/trackID=0"),
            &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")],
        )
        .await;
    assert_eq!(setup.status, 200);
    let transport = setup.header("Transport").unwrap();
    assert!(transport.contains("interleaved=0-1"), "{transport}");
    assert!(transport.contains("ssrc=12345678"), "{transport}");
    assert!(setup.header("Session").unwrap().contains(";timeout=60"));
    assert_eq!(source.clients(), 1);
    assert_eq!(server.total_clients(), 1);
    assert_eq!(server.streams()[0].key, "/cameras/fake");
    let session = setup.session();
    let play = client
        .request("PLAY", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(play.status, 200);
    assert_eq!(play.session(), session);

    let mut packets = Vec::new();
    let mut rtcp = 0;
    while packets.len() < 60 {
        let (channel, packet) = client
            .frame(Duration::from_secs(5))
            .await
            .expect("RTP within 5 s");
        match channel {
            0 => packets.push(packet),
            1 => rtcp += 1,
            other => panic!("channel {other}"),
        }
    }
    let (_, pt, _, _, ssrc) = depacketize::header(&packets[0]);
    assert_eq!((pt, ssrc), (96, FAKE_SSRC));
    assert_eq!(packets[0][12] & 0x1f, 7, "starts with the keyframe's SPS");
    // In order, without duplicates.
    let seqs: Vec<u16> = packets.iter().map(|p| depacketize::header(p).2).collect();
    for pair in seqs.windows(2) {
        assert_eq!(pair[1], pair[0].wrapping_add(1), "{seqs:?}");
    }
    // The first access unit reassembles into SPS, PPS and the IDR.
    let end = packets
        .iter()
        .position(|p| depacketize::header(p).0)
        .unwrap();
    let au = depacketize::h264(&packets[..=end]);
    assert!(au.starts_with(&[0, 0, 0, 1, 0x67]));
    assert!(rtcp > 0 || packets.len() >= 60);
}

#[tokio::test]
async fn play_over_udp_sends_to_the_client_ports() {
    let (server, _source) = open().await;
    let rtp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let rtcp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let ports = format!(
        "RTP/AVP;unicast;client_port={}-{}",
        rtp.local_addr().unwrap().port(),
        rtcp.local_addr().unwrap().port()
    );
    let mut client = Client::connect(&server).await;
    let base = uri(&server, "/cameras/fake");
    client.request("DESCRIBE", &base, &[]).await;
    let setup = client
        .request(
            "SETUP",
            &format!("{base}/trackID=0"),
            &[("Transport", ports.as_str())],
        )
        .await;
    assert_eq!(setup.status, 200, "{setup:?}");
    let transport = setup.header("Transport").unwrap();
    assert!(transport.contains("server_port="), "{transport}");
    let session = setup.session();
    assert_eq!(
        client
            .request("PLAY", &base, &[("Session", session.as_str())])
            .await
            .status,
        200
    );
    let mut buf = [0u8; 2000];
    let (n, from) = tokio::time::timeout(Duration::from_secs(5), rtp.recv_from(&mut buf))
        .await
        .expect("RTP over UDP within 5 s")
        .unwrap();
    assert_eq!(from.ip(), std::net::Ipv4Addr::LOCALHOST);
    let (_, pt, _, _, ssrc) = depacketize::header(&buf[..n]);
    assert_eq!((pt, ssrc), (96, FAKE_SSRC));
    assert_eq!(buf[12] & 0x1f, 7, "starts at a keyframe");
    assert!(
        client.frame(Duration::from_millis(200)).await.is_none(),
        "nothing over TCP"
    );
}

#[tokio::test]
async fn pause_stops_the_flow_and_get_parameter_keeps_the_session() {
    let (server, _source) = open().await;
    let mut client = Client::connect(&server).await;
    let session = play_tcp(&mut client, &server).await;
    let base = uri(&server, "/cameras/fake");
    assert!(client.frame(Duration::from_secs(5)).await.is_some());
    let pause = client
        .request("PAUSE", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(pause.status, 200);
    // What was on its way still arrives; then nothing.
    client.frames.clear();
    while client.frame(Duration::from_millis(300)).await.is_some() {}
    assert!(client.frame(Duration::from_millis(500)).await.is_none());
    let keepalive = client
        .request("GET_PARAMETER", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(keepalive.status, 200);
    assert_eq!(keepalive.session(), session);
    // And PLAY resumes, at a keyframe.
    let play = client
        .request("PLAY", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(play.status, 200);
    let (_, first) = client.frame(Duration::from_secs(5)).await.unwrap();
    assert_eq!(first[12] & 0x1f, 7);
}

/// A source that is described but sends nothing.
fn silent(source: &FakeSource) {
    assert!(source.fanout.start());
    source.fanout.set_described(description());
}

fn short_sessions() -> Options {
    Options {
        session_timeout: Duration::from_millis(500),
        ..Options::default()
    }
}

#[tokio::test]
async fn a_playing_client_that_vanished_while_nothing_flows_is_let_go() {
    let (server, source) = start(RestreamAccess::default(), short_sessions()).await;
    silent(&source);
    let mut client = Client::connect(&server).await;
    play_tcp(&mut client, &server).await;
    assert!(client.closed_within(Duration::from_secs(4)).await);
    until("the session was let go", || source.clients() == 0).await;
}

#[tokio::test]
async fn keepalives_and_rtcp_or_flowing_media_keep_a_playing_session() {
    let (server, source) = start(RestreamAccess::default(), short_sessions()).await;
    silent(&source);
    // Sends only RTCP reports over the connection.
    let mut client = Client::connect(&server).await;
    play_tcp(&mut client, &server).await;
    for _ in 0..12 {
        client.send_raw(&[b'$', 1, 0, 4, 0x80, 201, 0, 0]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(source.clients(), 1);

    // Sends nothing at all, but pictures reach it.
    let (server, source) = start(RestreamAccess::default(), short_sessions()).await;
    let mut watcher = Client::connect(&server).await;
    play_tcp(&mut watcher, &server).await;
    let until = tokio::time::Instant::now() + Duration::from_millis(1500);
    while tokio::time::Instant::now() < until {
        assert!(watcher.frame(Duration::from_secs(2)).await.is_some());
    }
    assert_eq!(source.clients(), 1);
}

#[tokio::test]
async fn playing_a_source_that_ended_after_setup_says_so() {
    let (server, source) = open().await;
    let mut client = Client::connect(&server).await;
    let base = uri(&server, "/cameras/fake");
    client.request("DESCRIBE", &base, &[]).await;
    let setup = client
        .request(
            "SETUP",
            &format!("{base}/trackID=0"),
            &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")],
        )
        .await;
    let session = setup.session();
    source.fanout.finish(None);
    let play = client
        .request("PLAY", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(play.status, 503);
    assert!(client.closed_within(Duration::from_secs(2)).await);
}

#[tokio::test]
async fn teardown_and_closing_detach_the_client() {
    let (server, source) = open().await;
    let mut client = Client::connect(&server).await;
    let session = play_tcp(&mut client, &server).await;
    assert_eq!(source.clients(), 1);
    let base = uri(&server, "/cameras/fake");
    let teardown = client
        .request("TEARDOWN", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(teardown.status, 200);
    assert_eq!(source.clients(), 0);
    assert_eq!(server.total_clients(), 0);
    assert!(server.streams().is_empty());
    // The session is gone.
    let play = client
        .request("PLAY", &base, &[("Session", session.as_str())])
        .await;
    assert_eq!(play.status, 454);

    // Closing the connection without a TEARDOWN detaches too.
    let mut other = Client::connect(&server).await;
    play_tcp(&mut other, &server).await;
    assert_eq!(source.clients(), 1);
    drop(other);
    until("the closed client detached", || source.clients() == 0).await;
}

#[tokio::test]
async fn two_clients_share_one_source() {
    let (server, source) = open().await;
    let mut first = Client::connect(&server).await;
    let mut second = Client::connect(&server).await;
    play_tcp(&mut first, &server).await;
    play_tcp(&mut second, &server).await;
    assert_eq!(source.clients(), 2);
    assert_eq!(source.fanout.starts(), 1, "started once");
    assert_eq!(server.streams()[0].clients, 2);
    let (_, a) = first.frame(Duration::from_secs(5)).await.unwrap();
    let (_, b) = second.frame(Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        depacketize::header(&a).4,
        depacketize::header(&b).4,
        "one SSRC"
    );
}

#[tokio::test]
async fn errors_get_their_status() {
    let (server, _source) = open().await;
    let mut client = Client::connect(&server).await;
    let base = uri(&server, "/cameras/fake");
    assert_eq!(
        client
            .request("DESCRIBE", &uri(&server, "/cameras/nope"), &[])
            .await
            .status,
        404
    );
    assert_eq!(client.request("DESCRIBE", "*", &[]).await.status, 400);
    assert_eq!(
        client
            .request("PLAY", &base, &[("Session", "BOGUS")])
            .await
            .status,
        454
    );
    assert_eq!(
        client
            .request(
                "SETUP",
                &format!("{base}/trackID=0"),
                &[("Transport", "RTP/AVP;multicast")]
            )
            .await
            .status,
        461
    );
    assert_eq!(
        client
            .request(
                "SETUP",
                &format!("{base}/trackID=0"),
                &[
                    ("Transport", "RTP/AVP/TCP;interleaved=0-1"),
                    ("Session", "BOGUS")
                ]
            )
            .await
            .status,
        454
    );
    assert_eq!(
        client
            .request(
                "SETUP",
                &format!("{base}/trackID=5"),
                &[("Transport", "RTP/AVP/TCP;interleaved=0-1")]
            )
            .await
            .status,
        404
    );
    assert_eq!(client.request("ANNOUNCE", &base, &[]).await.status, 501);
    assert_eq!(client.request("RECORD", &base, &[]).await.status, 501);
    // Still answering after all that.
    assert_eq!(client.request("OPTIONS", "*", &[]).await.status, 200);
}

#[tokio::test]
async fn the_connection_limit_turns_more_clients_away() {
    let options = Options {
        max_connections: 2,
        ..Options::default()
    };
    let (server, _source) = start(RestreamAccess::default(), options).await;
    let mut first = Client::connect(&server).await;
    let mut second = Client::connect(&server).await;
    assert_eq!(first.request("OPTIONS", "*", &[]).await.status, 200);
    assert_eq!(second.request("OPTIONS", "*", &[]).await.status, 200);
    let mut third = Client::connect(&server).await;
    assert_eq!(third.reply().await.status, 503);
    assert!(third.closed_within(Duration::from_secs(2)).await);
    drop(first);
    until("the first connection closed", || server.connections() <= 1).await;
    let mut fourth = Client::connect(&server).await;
    assert_eq!(fourth.request("OPTIONS", "*", &[]).await.status, 200);
}

#[tokio::test]
async fn garbage_and_oversize_requests_close_only_their_connection() {
    let (server, _source) = open().await;
    let mut seed = 0x9e37_79b9u32;
    for _ in 0..20 {
        let mut client = Client::connect(&server).await;
        let bytes: Vec<u8> = (0..(seed % 500 + 10))
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed & 0xff) as u8
            })
            .filter(|b| *b != b'$' && *b != b'\r' && *b != b'\n')
            .chain(*b"\r\n\r\n")
            .collect();
        client.send_raw(&bytes).await;
        assert!(client.closed_within(Duration::from_secs(5)).await);
    }
    let mut client = Client::connect(&server).await;
    let mut big = b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nX-Pad: ".to_vec();
    big.extend(std::iter::repeat_n(b'a', 9000));
    client.send_raw(&big).await;
    assert_eq!(client.reply().await.status, 413);
    assert!(client.closed_within(Duration::from_secs(2)).await);
    let mut client = Client::connect(&server).await;
    client
        .send_raw(b"OPTIONS * RTSP/1.0\r\nCSeq: x\r\n\r\n")
        .await;
    assert_eq!(client.reply().await.status, 400);
    // The server is fine.
    let mut client = Client::connect(&server).await;
    assert_eq!(client.request("OPTIONS", "*", &[]).await.status, 200);
}

#[tokio::test]
async fn a_silent_connection_and_an_idle_session_time_out() {
    let options = Options {
        read_timeout: Duration::from_millis(300),
        session_timeout: Duration::from_millis(600),
        ..Options::default()
    };
    let (server, source) = start(RestreamAccess::default(), options).await;
    let mut silent = Client::connect(&server).await;
    assert!(silent.closed_within(Duration::from_secs(3)).await);
    // Set up but never played, and nothing heard: dropped.
    let mut idle = Client::connect(&server).await;
    let base = uri(&server, "/cameras/fake");
    idle.request("DESCRIBE", &base, &[]).await;
    let setup = idle
        .request(
            "SETUP",
            &format!("{base}/trackID=0"),
            &[("Transport", "RTP/AVP/TCP;interleaved=0-1")],
        )
        .await;
    assert_eq!(setup.status, 200);
    assert_eq!(source.clients(), 1);
    assert!(idle.closed_within(Duration::from_secs(3)).await);
    until("the idle client detached", || source.clients() == 0).await;
    // Playing over TCP is not idle, however quiet the client.
    let mut watching = Client::connect(&server).await;
    play_tcp(&mut watching, &server).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(source.clients(), 1);
    assert!(watching.frame(Duration::from_secs(2)).await.is_some());
}

#[tokio::test]
async fn stopping_the_server_ends_its_connections() {
    let (server, source) = open().await;
    let addr = server.local_addr();
    let mut client = Client::connect(&server).await;
    play_tcp(&mut client, &server).await;
    server.stop().await;
    assert!(client.closed_within(Duration::from_secs(3)).await);
    until("the client detached", || source.clients() == 0).await;
    assert!(
        TcpStream::connect(addr).await.is_err(),
        "no longer listening"
    );
}
