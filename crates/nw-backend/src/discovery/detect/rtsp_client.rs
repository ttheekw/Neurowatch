//! One RTSP `DESCRIBE` of one stream path, answering the camera's sign-in
//! challenge, and the `OPTIONS` check of an RTSP port.
//!
//! The request goes to the camera's IPv4 address only; redirects and
//! `Content-Base` are not followed. A Digest challenge is answered whenever
//! the camera offers one; the password is sent unencrypted (Basic) only when
//! the caller allows it. With a sign-in budget, every request carrying the
//! password (a re-sent one too) is counted before it is sent, and none is sent
//! once the budget is spent. Replies are capped (headers 8 KiB, SDP 64 KiB), every
//! step has a time limit, and the cancel token ends the exchange at once.
//! Nothing here logs; replies never carry credentials back to the caller.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::budget::{AuthBudget, Service, Spend};
use super::sdp::{self, SdpInfo};
use crate::camera_auth::{self, Challenge};
use crate::discovery::onvif::Credentials;

const MAX_HEAD_BYTES: usize = 8 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;

/// How long to wait for a connection, and for each reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timeouts {
    pub connect: Duration,
    pub reply: Duration,
}

/// What one `DESCRIBE` of a path found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Describe {
    /// A video stream is there.
    Ok {
        sdp: SdpInfo,
    },
    /// No video stream on this path (404, 400, 454, a redirect, an
    /// audio-only answer…).
    NotFound,
    /// The camera refused the credentials (401 to an answered challenge, or
    /// 403).
    Rejected {
        status: u16,
    },
    /// The camera asks for credentials and none were given.
    NeedsCredentials,
    /// The camera offers only Basic, and sending the password unencrypted
    /// is not allowed. Nothing was sent.
    NeedsPasswordText,
    /// A sign-in this node cannot answer (another scheme or algorithm).
    Unsupported,
    /// Something other than an RTSP server answered.
    NotRtsp,
    /// The camera asked for the password again and the sign-in budget is
    /// spent: nothing was sent.
    HeldBack,
    Timeout,
    /// The connection failed or closed before a whole reply.
    Closed,
    Cancelled,
}

/// A `DESCRIBE`'s outcome, and how many requests carried the credentials (a
/// Digest answer or, when allowed, Basic; re-sent ones included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    pub outcome: Describe,
    pub sent_credentials: bool,
    pub password_sends: u32,
}

/// The credentials of a `DESCRIBE`, and the budget their sending counts
/// against.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SignIn<'a> {
    pub credentials: Option<&'a Credentials>,
    /// Basic sign-in (the password unencrypted) is allowed.
    pub allow_password_text: bool,
    pub budget: Option<&'a AuthBudget>,
}

/// What an `OPTIONS` check of a port found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PortCheck {
    /// An RTSP server answered, with its `Server` header if it sent one.
    Rtsp {
        server: Option<String>,
    },
    /// The port accepts connections but did not answer as RTSP.
    Open,
    /// No connection.
    Closed,
    Cancelled,
}

enum Stop {
    Timeout,
    Cancelled,
    Io,
}

async fn guarded<T>(
    cancel: &CancellationToken,
    limit: Duration,
    work: impl Future<Output = std::io::Result<T>>,
) -> Result<T, Stop> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Stop::Cancelled),
        result = tokio::time::timeout(limit, work) => match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(Stop::Io),
            Err(_) => Err(Stop::Timeout),
        },
    }
}

/// A parsed reply.
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn headers_named(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

enum ReadError {
    Stop(Stop),
    /// Not an RTSP reply, or over the caps.
    NotRtsp,
    /// Closed before a whole reply.
    Closed,
}

fn head_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_head(head: &str) -> Option<(u16, Vec<(String, String)>)> {
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let rest = status_line.strip_prefix("RTSP/")?;
    let status = rest
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (100..=599).contains(code))?;
    let headers = lines
        .take(64)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect();
    Some((status, headers))
}

/// Read one reply within `limit`.
async fn read_reply(
    stream: &mut TcpStream,
    limit: Duration,
    cancel: &CancellationToken,
) -> Result<Response, ReadError> {
    let deadline = tokio::time::Instant::now() + limit;
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let end = loop {
        if let Some(end) = head_end(&buf) {
            break end;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(ReadError::NotRtsp);
        }
        if buf.len() >= 5 && !buf.starts_with(b"RTSP/") {
            return Err(ReadError::NotRtsp);
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let n = guarded(cancel, left, stream.read(&mut chunk))
            .await
            .map_err(ReadError::Stop)?;
        if n == 0 {
            return Err(if buf.is_empty() || buf.starts_with(b"RTSP/") {
                ReadError::Closed
            } else {
                ReadError::NotRtsp
            });
        }
        buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
    };
    if end > MAX_HEAD_BYTES {
        return Err(ReadError::NotRtsp);
    }
    let head = String::from_utf8_lossy(buf.get(..end).unwrap_or_default()).into_owned();
    let (status, headers) = parse_head(&head).ok_or(ReadError::NotRtsp)?;
    let length = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.parse::<usize>().map_err(|_| ReadError::NotRtsp))
        .transpose()?
        .unwrap_or(0);
    if length > MAX_BODY_BYTES {
        return Err(ReadError::NotRtsp);
    }
    let mut body = buf.get(end + 4..).unwrap_or_default().to_vec();
    while body.len() < length {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let n = guarded(cancel, left, stream.read(&mut chunk))
            .await
            .map_err(ReadError::Stop)?;
        if n == 0 {
            return Err(ReadError::Closed);
        }
        body.extend_from_slice(chunk.get(..n).unwrap_or_default());
    }
    body.truncate(length);
    Ok(Response {
        status,
        headers,
        body,
    })
}

async fn connect(
    ip: Ipv4Addr,
    port: u16,
    timeouts: &Timeouts,
    cancel: &CancellationToken,
) -> Result<TcpStream, Stop> {
    guarded(
        cancel,
        timeouts.connect,
        TcpStream::connect(SocketAddr::from((ip, port))),
    )
    .await
}

fn describe_request(uri: &str, cseq: u32, authorization: Option<&str>) -> String {
    let mut request = format!(
        "DESCRIBE {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: NeuroWatch\r\nAccept: application/sdp\r\n"
    );
    if let Some(authorization) = authorization {
        request.push_str("Authorization: ");
        request.push_str(authorization);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request
}

fn stopped(stop: Stop) -> Describe {
    match stop {
        Stop::Timeout => Describe::Timeout,
        Stop::Cancelled => Describe::Cancelled,
        Stop::Io => Describe::Closed,
    }
}

fn read_failed(error: ReadError) -> Describe {
    match error {
        ReadError::Stop(stop) => stopped(stop),
        ReadError::NotRtsp => Describe::NotRtsp,
        ReadError::Closed => Describe::Closed,
    }
}

/// The outcome of a reply other than 401.
fn settled(response: &Response, sent_credentials: bool) -> Describe {
    match response.status {
        200..=299 => {
            let info = sdp::parse(&String::from_utf8_lossy(&response.body));
            if info.has_video {
                Describe::Ok { sdp: info }
            } else {
                Describe::NotFound
            }
        }
        403 if sent_credentials => Describe::Rejected { status: 403 },
        _ => Describe::NotFound,
    }
}

/// One exchange on an open connection: send, read.
async fn exchange(
    stream: &mut TcpStream,
    request: &str,
    timeouts: &Timeouts,
    cancel: &CancellationToken,
) -> Result<Response, Describe> {
    guarded(cancel, timeouts.reply, stream.write_all(request.as_bytes()))
        .await
        .map_err(stopped)?;
    read_reply(stream, timeouts.reply, cancel)
        .await
        .map_err(read_failed)
}

/// `DESCRIBE rtsp://ip:port{path}`: first without credentials; on a 401,
/// once more with the answer to its challenge (and once again only when the
/// camera says the nonce merely went stale, or closed the connection before
/// answering).
pub(crate) async fn describe(
    ip: Ipv4Addr,
    port: u16,
    path: &str,
    sign_in: SignIn<'_>,
    timeouts: &Timeouts,
    cancel: &CancellationToken,
) -> Reply {
    let mut password_sends = 0;
    let outcome = describe_inner(
        ip,
        port,
        path,
        sign_in,
        timeouts,
        cancel,
        &mut password_sends,
    )
    .await;
    Reply {
        outcome,
        sent_credentials: password_sends > 0,
        password_sends,
    }
}

/// A new connection and the camera's reply to an unauthenticated `DESCRIBE`.
async fn ask(
    ip: Ipv4Addr,
    port: u16,
    uri: &str,
    cseq: u32,
    timeouts: &Timeouts,
    cancel: &CancellationToken,
) -> Result<(TcpStream, Response), Describe> {
    let mut stream = connect(ip, port, timeouts, cancel).await.map_err(stopped)?;
    let response = exchange(
        &mut stream,
        &describe_request(uri, cseq, None),
        timeouts,
        cancel,
    )
    .await?;
    Ok((stream, response))
}

fn closes(response: &Response) -> bool {
    response
        .header("connection")
        .is_some_and(|v| v.eq_ignore_ascii_case("close"))
}

/// What a reply to a request carrying the password says about it, for the
/// budget: a 2xx or 404 means the camera accepted it, 401 (unless only the
/// nonce went stale) or 403 that it refused it; anything else stays counted.
fn judge(budget: Option<&AuthBudget>, spend: Option<Spend>, response: &Response) {
    let (Some(budget), Some(spend)) = (budget, spend) else {
        return;
    };
    match response.status {
        200..=299 | 404 => budget.accepted(spend),
        403 => budget.refused(spend),
        401 => {
            let stale = matches!(pick(response), Challenge::Digest(c) if camera_auth::is_stale(&c));
            if !stale {
                budget.refused(spend);
            }
        }
        _ => {}
    }
}

async fn describe_inner(
    ip: Ipv4Addr,
    port: u16,
    path: &str,
    sign_in: SignIn<'_>,
    timeouts: &Timeouts,
    cancel: &CancellationToken,
    password_sends: &mut u32,
) -> Describe {
    let uri = format!("rtsp://{ip}:{port}{path}");
    let mut cseq = 1;
    let (mut stream, first) = match ask(ip, port, &uri, cseq, timeouts, cancel).await {
        Ok(asked) => asked,
        Err(outcome) => return outcome,
    };
    if first.status != 401 {
        return settled(&first, false);
    }
    let Some(credentials) = sign_in.credentials.filter(|c| !c.username.is_empty()) else {
        return Describe::NeedsCredentials;
    };
    let mut challenge = pick(&first);
    let mut reconnect = closes(&first);
    let mut stale_retried = false;
    // A camera may close the connection after its 401 without saying so:
    // then the answer is sent once more on a new connection, to a new
    // challenge (counted again).
    let mut asked_again = false;
    loop {
        let authorization = match &challenge {
            Challenge::Digest(challenge) => {
                match camera_auth::digest_authorization(challenge, credentials, "DESCRIBE", &uri) {
                    Some(header) => header,
                    None => return Describe::Unsupported,
                }
            }
            Challenge::Basic if sign_in.allow_password_text => {
                camera_auth::basic_authorization(credentials)
            }
            Challenge::Basic => return Describe::NeedsPasswordText,
            Challenge::Unsupported => return Describe::Unsupported,
        };
        // Counted before it is sent; none once the budget is spent.
        let spend = match sign_in.budget {
            Some(budget) => match budget.spend(Service::Rtsp, u32::MAX) {
                Some(spend) => Some(spend),
                None => return Describe::HeldBack,
            },
            None => None,
        };
        if reconnect {
            stream = match connect(ip, port, timeouts, cancel).await {
                Ok(stream) => stream,
                Err(stop) => return stopped(stop),
            };
        }
        let same_connection = !reconnect;
        cseq += 1;
        let request = describe_request(&uri, cseq, Some(&authorization));
        let result =
            match guarded(cancel, timeouts.reply, stream.write_all(request.as_bytes())).await {
                Ok(()) => {
                    *password_sends += 1;
                    read_reply(&mut stream, timeouts.reply, cancel).await
                }
                Err(stop) => Err(ReadError::Stop(stop)),
            };
        let response = match result {
            Ok(response) => response,
            Err(ReadError::Closed | ReadError::Stop(Stop::Io))
                if same_connection && !asked_again =>
            {
                asked_again = true;
                cseq += 1;
                let (again, reply) = match ask(ip, port, &uri, cseq, timeouts, cancel).await {
                    Ok(asked) => asked,
                    Err(outcome) => return outcome,
                };
                if reply.status != 401 {
                    return settled(&reply, *password_sends > 0);
                }
                drop(again);
                challenge = pick(&reply);
                // It closes after a challenge: answer on a new connection.
                reconnect = true;
                continue;
            }
            Err(error) => return read_failed(error),
        };
        judge(sign_in.budget, spend, &response);
        if response.status != 401 {
            return settled(&response, true);
        }
        let next = pick(&response);
        let stale = matches!(&next, Challenge::Digest(c) if camera_auth::is_stale(c));
        if !stale || stale_retried {
            return Describe::Rejected { status: 401 };
        }
        stale_retried = true;
        challenge = next;
        reconnect = closes(&response);
    }
}

fn pick(response: &Response) -> Challenge {
    camera_auth::pick_challenge(&response.headers_named("www-authenticate"))
}

/// `OPTIONS` on `ip:port`: is it an RTSP server?
pub(crate) async fn options(
    ip: Ipv4Addr,
    port: u16,
    timeouts: &Timeouts,
    cancel: &CancellationToken,
) -> PortCheck {
    let mut stream = match connect(ip, port, timeouts, cancel).await {
        Ok(stream) => stream,
        Err(Stop::Cancelled) => return PortCheck::Cancelled,
        Err(_) => return PortCheck::Closed,
    };
    let request = format!(
        "OPTIONS rtsp://{ip}:{port}/ RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: NeuroWatch\r\n\r\n"
    );
    match exchange(&mut stream, &request, timeouts, cancel).await {
        Ok(response) => PortCheck::Rtsp {
            server: response
                .header("server")
                .map(|v| {
                    v.chars()
                        .filter(|c| !c.is_control())
                        .take(64)
                        .collect::<String>()
                })
                .filter(|v| !v.is_empty()),
        },
        Err(Describe::Cancelled) => PortCheck::Cancelled,
        Err(_) => PortCheck::Open,
    }
}
