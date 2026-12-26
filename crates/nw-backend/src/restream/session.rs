//! One RTSP connection: its requests (`OPTIONS`, `DESCRIBE`, `SETUP`,
//! `PLAY`, `PAUSE`, `TEARDOWN`, `GET_PARAMETER`), its session and the RTP
//! it forwards, over the connection itself or over UDP.
//!
//! A connection holds at most one session (what players open). Its packets
//! come from the source's fanout; a client that falls behind skips to the
//! next keyframe, one that stops reading for [`super::server::WRITE_TIMEOUT`]
//! is dropped, and one that stops answering (UDP, or not playing) for
//! [`super::server::SESSION_TIMEOUT`] is dropped too. Once a request passed
//! a login, the rest of the connection's requests under the same login pass
//! without it (a keep-alive must not fail when a nonce expires). A combined
//! stream may have a login of its own: passing one says nothing about
//! another.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpStream;
use tokio::sync::broadcast::error::RecvError;

use super::auth::Verdict;
use super::config::RestreamAccess;
use super::protocol::{self, Message, Request, Response};
use super::sdp;
use super::server::{ClientCount, Found, Shared, MAX_UDP_PAIRS};
use super::source::{random_u32, Attachment, Batch, BatchKind, MediaSource, StreamDescription};
use super::transport::{self, Requested, UdpPair};
use super::urls::uri_path;

/// Requests answered 401 before a connection is closed.
const MAX_FAILED_LOGINS: u32 = 10;
/// Most bytes waiting to be read as one message (a request with its body,
/// or an interleaved frame).
const MAX_PENDING: usize = protocol::MAX_REQUEST + protocol::MAX_BODY + 70_000;

/// UDP packets sent in a row before pausing [`PACE`], so a large keyframe
/// does not overrun the buffers on the way. Only this client's task waits.
const PACE_EVERY: usize = 64;
const PACE: Duration = Duration::from_millis(1);

/// Where one track's packets go.
enum TrackOut {
    Tcp { rtp: u8, rtcp: u8 },
    Udp(UdpPair),
}

struct Session {
    id: String,
    key: String,
    /// The stream's own login, if it has one.
    access: Option<RestreamAccess>,
    source: Arc<dyn MediaSource>,
    description: Arc<StreamDescription>,
    attachment: Attachment,
    _count: ClientCount,
    tracks: Vec<Option<TrackOut>>,
    playing: bool,
    waiting_keyframe: bool,
    /// A video packet could not be sent over UDP: video is dropped until the
    /// next keyframe rather than sent broken.
    skipping_video: bool,
    /// How often the source had ended when the session was set up.
    finishes: u64,
    /// After a `PLAY`: the source's batches since its last keyframe, sent
    /// right after the answer so the picture starts at once.
    early: Vec<Arc<Batch>>,
}

impl Session {
    fn udp_only(&self) -> bool {
        let mut any = false;
        for track in self.tracks.iter().flatten() {
            match track {
                TrackOut::Tcp { .. } => return false,
                TrackOut::Udp(_) => any = true,
            }
        }
        any
    }

    fn udp_pairs(&self) -> usize {
        self.tracks
            .iter()
            .flatten()
            .filter(|track| matches!(track, TrackOut::Udp(_)))
            .count()
    }

    fn is_video(&self, track: usize) -> bool {
        self.description
            .tracks
            .get(track)
            .is_some_and(|track| track.codec.is_video())
    }
}

/// What a request leads to besides its response.
enum After {
    Continue,
    Close,
}

struct Connection {
    shared: Arc<Shared>,
    peer: SocketAddr,
    local: SocketAddr,
    session: Option<Session>,
    /// The logins passed so far.
    signed_in: Vec<RestreamAccess>,
    failed_logins: u32,
    last_activity: Instant,
    /// When media was last written to the connection.
    last_media: Instant,
    requests: u64,
}

enum Event {
    Read(std::io::Result<usize>),
    Batch(Result<Arc<Batch>, RecvError>),
    Tick,
    Stop,
}

async fn next_batch(session: Option<&mut Session>) -> Result<Arc<Batch>, RecvError> {
    match session {
        Some(session) => session.attachment.receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn write(writer: &mut OwnedWriteHalf, bytes: &[u8], limit: Duration) -> bool {
    matches!(
        tokio::time::timeout(limit, writer.write_all(bytes)).await,
        Ok(Ok(()))
    )
}

/// Serve one connection until it closes, fails or the server stops.
pub async fn serve(stream: TcpStream, peer: SocketAddr, shared: Arc<Shared>) {
    let Ok(local) = stream.local_addr() else {
        return;
    };
    let (mut reader, mut writer) = stream.into_split();
    let options = shared.options;
    let stop = shared.stop.clone();
    let mut connection = Connection {
        shared,
        peer,
        local,
        session: None,
        signed_in: Vec::new(),
        failed_logins: 0,
        last_activity: Instant::now(),
        last_media: Instant::now(),
        requests: 0,
    };
    let opened = Instant::now();
    let mut pending: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = vec![0u8; 16 * 1024];
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tracing::debug!(%peer, "Restreaming connection opened");
    'connection: loop {
        let playing = connection.session.as_ref().is_some_and(|s| s.playing);
        let event = tokio::select! {
            read = reader.read(&mut chunk) => Event::Read(read),
            batch = next_batch(connection.session.as_mut()), if playing => Event::Batch(batch),
            _ = tick.tick() => Event::Tick,
            _ = stop.cancelled() => Event::Stop,
        };
        match event {
            Event::Stop => break,
            Event::Read(Ok(0) | Err(_)) => break,
            Event::Read(Ok(n)) => {
                pending.extend_from_slice(chunk.get(..n).unwrap_or_default());
                connection.last_activity = Instant::now();
                loop {
                    let parsed = protocol::parse(&pending);
                    let (message, used) = match parsed {
                        Ok(Some(parsed)) => parsed,
                        Ok(None) => {
                            if pending.len() > MAX_PENDING {
                                break 'connection;
                            }
                            break;
                        }
                        Err(error) => {
                            let reply = Response::new(error.status).header("Connection", "close");
                            let _ = write(
                                &mut writer,
                                &reply.to_bytes(error.cseq),
                                options.write_timeout,
                            )
                            .await;
                            break 'connection;
                        }
                    };
                    pending.drain(..used.min(pending.len()));
                    let Message::Request(request) = message else {
                        // RTCP from the client over the connection, or blank
                        // lines: a sign of life, nothing to answer.
                        continue;
                    };
                    let cseq = request.cseq;
                    let (response, after) = connection.handle(request).await;
                    if !write(
                        &mut writer,
                        &response.to_bytes(Some(cseq)),
                        options.write_timeout,
                    )
                    .await
                    {
                        break 'connection;
                    }
                    if matches!(after, After::Close) {
                        break 'connection;
                    }
                    // Right after PLAY: what the source holds since its last
                    // keyframe, so the picture starts at once.
                    if let Some(early) = connection.take_early().await {
                        if !early.is_empty()
                            && !write(&mut writer, &early, options.write_timeout).await
                        {
                            break 'connection;
                        }
                    }
                }
            }
            Event::Batch(Ok(batch)) => match connection.forward(&batch).await {
                Forward::Nothing => {}
                Forward::Bytes(bytes) => {
                    if !write(&mut writer, &bytes, options.write_timeout).await {
                        tracing::debug!(%peer, "Restreaming client stopped reading; closing its connection");
                        break;
                    }
                    if batch.kind == BatchKind::Rtp {
                        connection.last_media = Instant::now();
                    }
                }
                Forward::End => break,
            },
            Event::Batch(Err(RecvError::Lagged(_))) => {
                // Fell behind: start again at the next keyframe.
                if let Some(session) = connection.session.as_mut() {
                    session.waiting_keyframe = true;
                }
            }
            Event::Batch(Err(RecvError::Closed)) => break,
            Event::Tick => {
                if connection.requests == 0 && opened.elapsed() >= options.read_timeout {
                    break;
                }
                if connection.heard_over_udp() {
                    connection.last_activity = Instant::now();
                }
                let quiet = connection.last_activity.elapsed() >= options.session_timeout;
                let watched_over_tcp = connection
                    .session
                    .as_ref()
                    .is_some_and(|s| s.playing && !s.udp_only());
                // A player watching over the connection may send nothing
                // while media reaches it. With no media going out either,
                // a client that vanished would otherwise be kept for ever.
                let flowing =
                    watched_over_tcp && connection.last_media.elapsed() < options.session_timeout;
                if quiet && !flowing {
                    tracing::debug!(%peer, "Restreaming session timed out");
                    break;
                }
            }
        }
    }
    connection.session = None;
    let _ = tokio::time::timeout(Duration::from_millis(200), writer.shutdown()).await;
    tracing::debug!(%peer, "Restreaming connection closed");
}

enum Forward {
    Nothing,
    Bytes(Vec<u8>),
    End,
}

/// `packets` framed for the RTSP connection on `channel`.
fn interleave(out: &mut Vec<u8>, channel: u8, packets: &[Vec<u8>]) {
    for packet in packets {
        if let Some(header) = protocol::interleaved_header(channel, packet.len()) {
            out.extend_from_slice(&header);
            out.extend_from_slice(packet);
        }
    }
}

/// The track a `SETUP` URI names and the stream path before it:
/// `/cameras/x/trackID=1` → (`/cameras/x`, 1); a path without a track is
/// track 0.
fn track_of(path: &str) -> Option<(String, usize)> {
    if let Some((base, last)) = path.rsplit_once('/') {
        if let Some(index) = last.strip_prefix("trackID=") {
            let index = index.parse::<usize>().ok()?;
            let base = if base.is_empty() { "/" } else { base };
            return Some((base.to_owned(), index));
        }
    }
    Some((path.to_owned(), 0))
}

fn session_id() -> String {
    format!("{:08X}{:08X}", random_u32(), random_u32())
}

impl Connection {
    fn session_header(&self, session: &Session) -> String {
        format!(
            "{};timeout={}",
            session.id,
            self.shared.options.session_timeout.as_secs()
        )
    }

    fn heard_over_udp(&self) -> bool {
        let mut heard = false;
        if let Some(session) = &self.session {
            for track in session.tracks.iter().flatten() {
                if let TrackOut::Udp(pair) = track {
                    heard |= pair.drain_rtcp();
                }
            }
        }
        heard
    }

    /// The request's session, if it names this connection's.
    fn named_session(&self, request: &Request) -> Result<&Session, Response> {
        match (&self.session, request.session()) {
            (Some(session), Some(id)) if session.id == id => Ok(session),
            _ => Err(Response::new(454)),
        }
    }

    async fn handle(&mut self, request: Request) -> (Response, After) {
        self.requests += 1;
        let method = request.method.to_ascii_uppercase();
        if method == "OPTIONS" {
            return (
                Response::new(200).header("Public", protocol::PUBLIC_METHODS),
                After::Continue,
            );
        }
        if !matches!(
            method.as_str(),
            "DESCRIBE" | "SETUP" | "PLAY" | "PAUSE" | "TEARDOWN" | "GET_PARAMETER"
        ) {
            return (
                Response::new(501).header("Public", protocol::PUBLIC_METHODS),
                After::Continue,
            );
        }
        // What the request names. A path that leads nowhere asks for the
        // server's login before it says so.
        let path = match method.as_str() {
            "DESCRIBE" => uri_path(&request.uri),
            "SETUP" => uri_path(&request.uri)
                .and_then(|path| track_of(&path))
                .map(|(path, _)| path),
            _ => None,
        };
        let found = match &path {
            Some(path) => self.shared.directory.find(path).await,
            None => None,
        };
        let access = match (&found, &self.session) {
            (Some(found), _) => found.access.as_ref(),
            // The rest of a session that was set up under this login.
            (None, Some(session)) if path.is_none() => session.access.as_ref(),
            _ => None,
        }
        .unwrap_or(&self.shared.access)
        .clone();
        if !self.signed_in.contains(&access) {
            match self
                .shared
                .auth
                .check(&access, &method, request.header("Authorization"))
            {
                Verdict::Allowed => self.signed_in.push(access),
                Verdict::Challenge { stale } => {
                    self.failed_logins += 1;
                    let [digest, basic] = self.shared.auth.challenge(stale);
                    let after = if self.failed_logins >= MAX_FAILED_LOGINS {
                        After::Close
                    } else {
                        After::Continue
                    };
                    return (
                        Response::new(401)
                            .header("WWW-Authenticate", digest)
                            .header("WWW-Authenticate", basic),
                        after,
                    );
                }
            }
        }
        if method == "PLAY" {
            return self.play(&request);
        }
        let response = match method.as_str() {
            "DESCRIBE" => self.describe(&request, path.and(Some(found))).await,
            "SETUP" => self.setup(&request, found).await,
            "PAUSE" => self.pause(&request),
            "TEARDOWN" => self.teardown(&request),
            _ => self.get_parameter(&request),
        };
        (response, After::Continue)
    }

    /// `found`: what its address leads to, `None` for one that is no path.
    async fn describe(&mut self, request: &Request, found: Option<Option<Found>>) -> Response {
        let Some(found) = found else {
            return Response::new(400);
        };
        let Some(found) = found else {
            return Response::new(404);
        };
        match found.source.describe().await {
            Ok(description) => {
                let body = sdp::build(&description, &found.name, u64::from(random_u32()));
                let base = format!("{}/", request.uri.trim_end_matches('/'));
                Response::new(200)
                    .header("Content-Base", base)
                    .body("application/sdp", body.into_bytes())
            }
            Err(error) => {
                tracing::debug!(stream = %found.key, %error, "Restreaming stream not available");
                Response::new(503)
            }
        }
    }

    async fn setup(&mut self, request: &Request, found: Option<Found>) -> Response {
        let Some((_, index)) = uri_path(&request.uri).and_then(|path| track_of(&path)) else {
            return Response::new(400);
        };
        let Some(found) = found else {
            return Response::new(404);
        };
        let Some(requested) = request.header("Transport").and_then(transport::choose) else {
            return Response::new(461);
        };
        match (&self.session, request.session()) {
            (Some(session), Some(id)) if session.id != id => return Response::new(454),
            (None, Some(_)) => return Response::new(454),
            (Some(session), _) if session.key != found.key => return Response::new(459),
            (Some(session), _) if session.playing => return Response::new(455),
            _ => {}
        }
        // Read first, so an end during `describe` or later is noticed.
        let finishes = found.source.fanout().finishes();
        let description = match found.source.describe().await {
            Ok(description) => description,
            Err(error) => {
                tracing::debug!(stream = %found.key, %error, "Restreaming stream not available");
                return Response::new(503);
            }
        };
        let Some(ssrc) = description.tracks.get(index).map(|track| track.ssrc) else {
            return Response::new(404);
        };
        let (out, reply) = match requested {
            Requested::Tcp { interleaved } => {
                let channels = interleaved.unwrap_or_else(|| {
                    let rtp = u8::try_from(index.saturating_mul(2)).unwrap_or(0);
                    (rtp, rtp.saturating_add(1))
                });
                (
                    TrackOut::Tcp {
                        rtp: channels.0,
                        rtcp: channels.1,
                    },
                    transport::tcp_reply(channels, ssrc),
                )
            }
            Requested::Udp { client_ports } => {
                let pairs = self.session.as_ref().map_or(0, Session::udp_pairs);
                if pairs >= MAX_UDP_PAIRS {
                    return Response::new(453);
                }
                match UdpPair::bind(self.local.ip(), self.peer.ip(), client_ports).await {
                    Ok(pair) => {
                        let reply = transport::udp_reply(client_ports, pair.server_ports, ssrc);
                        (TrackOut::Udp(pair), reply)
                    }
                    Err(error) => {
                        tracing::debug!(%error, "Restreaming could not open UDP ports");
                        return Response::new(500);
                    }
                }
            }
        };
        let mut session = match self.session.take() {
            Some(session) => session,
            None => Session {
                id: session_id(),
                key: found.key.clone(),
                access: found.access.clone(),
                attachment: found.source.attach(),
                _count: self.shared.count(&found),
                source: Arc::clone(&found.source),
                tracks: Vec::new(),
                description: Arc::clone(&description),
                playing: false,
                waiting_keyframe: true,
                skipping_video: false,
                finishes,
                early: Vec::new(),
            },
        };
        // A newer description (the source restarted since): use it.
        session.description = description;
        if session.tracks.len() <= index {
            session.tracks.resize_with(index + 1, || None);
        }
        if let Some(slot) = session.tracks.get_mut(index) {
            *slot = Some(out);
        }
        let header = self.session_header(&session);
        self.session = Some(session);
        Response::new(200)
            .header("Transport", reply)
            .header("Session", header)
    }

    /// `PLAY`; a source that ended since `SETUP` is answered 503 and the
    /// connection closed (its `End` would never reach this session).
    fn play(&mut self, request: &Request) -> (Response, After) {
        if let Err(response) = self.named_session(request) {
            return (response, After::Continue);
        }
        let Some(session) = self.session.as_mut() else {
            return (Response::new(454), After::Continue);
        };
        if session.tracks.iter().all(Option::is_none) {
            return (Response::new(455), After::Continue);
        }
        if !session.playing {
            session.playing = true;
            // What the source kept since its last keyframe, then what comes
            // from now on.
            let (receiver, early) = session.source.fanout().resume();
            session.attachment.receiver = receiver;
            session.waiting_keyframe = early.is_empty();
            session.early = early;
            session.skipping_video = false;
            self.last_media = Instant::now();
        }
        // Checked after `resume`: an end from now on reaches the receiver.
        if session.source.fanout().finishes() != session.finishes {
            return (Response::new(503), After::Close);
        }
        let header = format!(
            "{};timeout={}",
            session.id,
            self.shared.options.session_timeout.as_secs()
        );
        let response = Response::new(200)
            .header("Session", header)
            .header("Range", "npt=now-");
        (response, After::Continue)
    }

    fn pause(&mut self, request: &Request) -> Response {
        if let Err(response) = self.named_session(request) {
            return response;
        }
        let Some(session) = self.session.as_mut() else {
            return Response::new(454);
        };
        session.playing = false;
        let header = format!(
            "{};timeout={}",
            session.id,
            self.shared.options.session_timeout.as_secs()
        );
        Response::new(200).header("Session", header)
    }

    fn teardown(&mut self, request: &Request) -> Response {
        if let Err(response) = self.named_session(request) {
            return response;
        }
        self.session = None;
        Response::new(200)
    }

    fn get_parameter(&mut self, request: &Request) -> Response {
        if request.session().is_some() {
            if let Err(response) = self.named_session(request) {
                return response;
            }
        }
        match &self.session {
            Some(session) => Response::new(200).header("Session", self.session_header(session)),
            None => Response::new(200),
        }
    }

    /// Right after a `PLAY`: the batches the source keeps since its last
    /// keyframe, framed for this session's TCP tracks (UDP tracks get them
    /// sent at once). `None` when nothing is due.
    async fn take_early(&mut self) -> Option<Vec<u8>> {
        let session = self.session.as_mut()?;
        let early = std::mem::take(&mut session.early);
        if early.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        for batch in &early {
            deliver(session, batch, &mut out).await;
        }
        Some(out)
    }

    async fn forward(&mut self, batch: &Arc<Batch>) -> Forward {
        let Some(session) = self.session.as_mut() else {
            return Forward::Nothing;
        };
        if batch.kind == BatchKind::End {
            return Forward::End;
        }
        if batch.kind == BatchKind::Rtp && session.waiting_keyframe {
            if batch.keyframe && session.is_video(batch.track) {
                session.waiting_keyframe = false;
            } else {
                return Forward::Nothing;
            }
        }
        if session.waiting_keyframe {
            // RTCP before the first picture is of no use.
            return Forward::Nothing;
        }
        let mut out = Vec::new();
        deliver(session, batch, &mut out).await;
        if out.is_empty() {
            Forward::Nothing
        } else {
            Forward::Bytes(out)
        }
    }
}

/// Send `batch` to this session's track: UDP now (paced), TCP into `out`.
async fn deliver(session: &mut Session, batch: &Batch, out: &mut Vec<u8>) {
    let video = session.is_video(batch.track);
    let Some(Some(track)) = session.tracks.get(batch.track) else {
        return;
    };
    let rtcp = batch.kind == BatchKind::Rtcp;
    match track {
        TrackOut::Tcp {
            rtp,
            rtcp: rtcp_channel,
        } => {
            interleave(out, if rtcp { *rtcp_channel } else { *rtp }, &batch.packets);
        }
        TrackOut::Udp(pair) => {
            if rtcp {
                for packet in &batch.packets {
                    pair.send_rtcp(packet);
                }
            } else {
                // Only video waits for a keyframe; sound has none.
                let mut sound = false;
                let skipping = if video {
                    &mut session.skipping_video
                } else {
                    &mut sound
                };
                send_udp(pair, batch, skipping).await;
            }
        }
    }
}

/// Send one frame's RTP packets. After one that could not be sent the rest
/// are dropped, and `skipping` holds back what follows until a keyframe.
async fn send_udp(pair: &UdpPair, batch: &Batch, skipping: &mut bool) {
    if *skipping && !batch.keyframe {
        return;
    }
    *skipping = false;
    for (index, packet) in batch.packets.iter().enumerate() {
        if index > 0 && index % PACE_EVERY == 0 {
            tokio::time::sleep(PACE).await;
        }
        if !pair.send_rtp(packet) {
            *skipping = true;
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_paths_name_their_track() {
        assert_eq!(
            track_of("/cameras/x/trackID=1"),
            Some(("/cameras/x".to_owned(), 1))
        );
        assert_eq!(
            track_of("/views/smart"),
            Some(("/views/smart".to_owned(), 0))
        );
        assert_eq!(track_of("/trackID=0"), Some(("/".to_owned(), 0)));
        assert_eq!(track_of("/cameras/x/trackID=x"), None);
    }

    #[tokio::test]
    async fn after_a_failed_udp_send_video_waits_for_a_keyframe() {
        let localhost: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = client.local_addr().unwrap().port();
        let pair = UdpPair::bind(localhost, localhost, (port, port))
            .await
            .unwrap();
        let mut skipping = false;
        // Too large for a datagram: the send fails, the rest is not sent.
        let broken = Batch::rtp(0, true, vec![vec![0; 70_000], vec![1]]);
        send_udp(&pair, &broken, &mut skipping).await;
        send_udp(&pair, &Batch::rtp(0, false, vec![vec![2]]), &mut skipping).await;
        send_udp(&pair, &Batch::rtp(0, true, vec![vec![3]]), &mut skipping).await;
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(5), client.recv(&mut buf))
            .await
            .expect("the keyframe arrives")
            .unwrap();
        assert_eq!(&buf[..n], &[3], "nothing of the broken picture or after it");
        assert!(!skipping);
    }

    #[test]
    fn session_ids_are_unique_hex() {
        let a = session_id();
        let b = session_id();
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
