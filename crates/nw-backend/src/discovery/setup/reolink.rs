//! A Reolink camera's local web API: sign in, read its network port settings,
//! and turn RTSP and ONVIF on.
//!
//! The API is looked for without a password: HTTPS first, then plain HTTP,
//! each with one `GetDevInfo` that a Reolink answers in its own JSON (a
//! "please login first" error included). The password goes over plain HTTP
//! only when the caller allows it; otherwise a camera that answers only on
//! HTTP ends with `EncryptionUnavailable` before anything secret is sent.
//! Over HTTPS the camera's certificate is not checked, because cameras on the
//! local network present self-signed ones. That leniency belongs to the one
//! client built for the one-shot setup of this one camera, dropped with it;
//! nothing else ever uses that client.
//!
//! The sign-in draws on the camera check's sign-in budget (`Service::Setup`),
//! shared with ONVIF and RTSP: it is counted before it is sent, never retried,
//! and not sent at all once the budget is spent. A clear refusal is recorded
//! as refused; any other failure after sending stays counted.
//!
//! Every request is bounded by the connect and reply limits of [`Limits`]
//! (finding the API tries two ports, so it may take both limits twice),
//! redirects are never followed, no proxy is used, and replies are capped at
//! 64 KiB. Cancelling is dropping the future. The session token travels in
//! the URL query, so request errors are reduced to plain words: no URL, token
//! or password reaches an error or a `Debug` output, and nothing here logs.
//! Only `rtspEnable` and `onvifEnable` are ever changed.

use std::net::{Ipv4Addr, SocketAddrV4};

use serde_json::{json, Map, Value};

use super::common::{Limits, SetupError};
use crate::discovery::detect::budget::{AuthBudget, Service};
use crate::discovery::onvif::Credentials;

/// Largest reply read.
const MAX_REPLY_BYTES: usize = 64 * 1024;
/// Longest piece of a camera's own error text kept in an error.
const MAX_DETAIL_CHARS: usize = 120;
const DEFAULT_RTSP_PORT: u16 = 554;
const DEFAULT_ONVIF_PORT: u16 = 8000;
/// The API's `rspCode` for a refused username or password.
const LOGIN_FAILED: i64 = -7;
/// The API's `rspCode` for "too many sessions": not a refusal.
const MAX_SESSION: i64 = -5;
const REDACTED: &str = "<redacted>";

/// The camera's web ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ports {
    pub http: u16,
    pub https: u16,
}

impl Ports {
    pub(crate) const REAL: Ports = Ports {
        http: 80,
        https: 443,
    };
}

/// How the API was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scheme {
    Https,
    Http,
}

impl Scheme {
    fn url_scheme(self) -> &'static str {
        match self {
            Scheme::Https => "https",
            Scheme::Http => "http",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Scheme::Https => "HTTPS",
            Scheme::Http => "HTTP",
        }
    }
}

/// One camera's web API, found by [`Reolink::connect`].
pub(crate) struct Reolink {
    http: reqwest::Client,
    address: SocketAddrV4,
    scheme: Scheme,
    limits: Limits,
    /// The session token after [`Reolink::login`].
    token: Option<String>,
}

/// Never shows the token.
impl std::fmt::Debug for Reolink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reolink")
            .field("address", &self.address)
            .field("scheme", &self.scheme)
            .field("limits", &self.limits)
            .field("token", &self.token.as_ref().map(|_| REDACTED))
            .finish()
    }
}

/// Why a request got no reply, in plain words (never the URL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// No connection, or no reply in time.
    Silent(&'static str),
    /// Connected, but the exchange broke off or the reply was too large.
    Broken(&'static str),
}

impl Failure {
    fn text(self) -> String {
        match self {
            Failure::Silent(why) | Failure::Broken(why) => why.to_owned(),
        }
    }

    fn from_reqwest(error: reqwest::Error) -> Failure {
        // The URL carries the token: drop it before anything looks at it.
        let error = error.without_url();
        if error.is_timeout() {
            Failure::Silent("timed out")
        } else if error.is_connect() {
            Failure::Silent("connection refused or unreachable")
        } else {
            Failure::Broken("the connection failed")
        }
    }
}

/// Why a probe of one port did not find the API.
enum Miss {
    /// Something answered, but not the API.
    Other(String),
    /// Nothing answered.
    Nothing(String),
}

/// The first result of a reply.
#[derive(Debug, Default)]
struct Reply {
    code: Option<i64>,
    value: Option<Value>,
    rsp_code: Option<i64>,
    detail: Option<String>,
}

impl Reply {
    /// The camera's own words for a failure, without `secrets`.
    fn describe(&self, secrets: &[&str]) -> String {
        let text = match (&self.detail, self.rsp_code, self.code) {
            (Some(detail), Some(rsp), _) => format!("{detail} (code {rsp})"),
            (Some(detail), None, _) => detail.clone(),
            (None, Some(rsp), _) => format!("code {rsp}"),
            (None, None, Some(code)) => format!("result {code}"),
            (None, None, None) => "no result".to_owned(),
        };
        scrub(&text, secrets)
    }

    /// A clear "wrong username or password". The camera's words are read
    /// without `secrets`, so an echoed password cannot look like one.
    fn is_login_refusal(&self, secrets: &[&str]) -> bool {
        if self.code.unwrap_or(0) == 0 || self.rsp_code == Some(MAX_SESSION) {
            return false;
        }
        if self.rsp_code == Some(LOGIN_FAILED) {
            return true;
        }
        let detail = scrub(self.detail.as_deref().unwrap_or_default(), secrets).to_lowercase();
        ["login failed", "password", "user"]
            .iter()
            .any(|word| detail.contains(word))
    }
}

/// A number, or a number written as text.
fn number(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// The reply's first result, when it is the API's JSON: an array whose
/// first element is an object naming its `cmd`.
fn parse_reply(body: &[u8]) -> Option<Reply> {
    let all: Value = serde_json::from_slice(body).ok()?;
    let first = all.as_array()?.first()?.as_object()?;
    first.get("cmd")?.as_str()?;
    let error = first.get("error").and_then(Value::as_object);
    Some(Reply {
        code: first.get("code").and_then(number),
        value: first.get("value").cloned(),
        rsp_code: error.and_then(|e| e.get("rspCode")).and_then(number),
        detail: error
            .and_then(|e| e.get("detail"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Camera text made safe to show: no secret, no control characters, short.
fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut text = text.to_owned();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        text = text.replace(secret, REDACTED);
    }
    text.retain(|c| !c.is_control());
    if text.chars().count() > MAX_DETAIL_CHARS {
        text = text.chars().take(MAX_DETAIL_CHARS).collect::<String>() + "…";
    }
    text
}

fn command(cmd: &str, param: Value) -> Value {
    json!([{ "cmd": cmd, "action": 0, "param": param }])
}

impl Reolink {
    /// Find the camera's API: HTTPS on `ports.https`, then HTTP on
    /// `ports.http`. No password is sent. A camera answering only over HTTP
    /// is `EncryptionUnavailable` unless `allow_http`.
    pub(crate) async fn connect(
        ip: Ipv4Addr,
        ports: Ports,
        allow_http: bool,
        limits: Limits,
    ) -> Result<Reolink, SetupError> {
        let https = Reolink::new(ip, ports.https, Scheme::Https, limits)?;
        let over_https = match https.probe().await {
            Ok(()) => return Ok(https),
            Err(miss) => miss,
        };
        drop(https);
        let http = Reolink::new(ip, ports.http, Scheme::Http, limits)?;
        match (over_https, http.probe().await) {
            (_, Ok(())) if allow_http => Ok(http),
            (_, Ok(())) => Err(SetupError::EncryptionUnavailable),
            (Miss::Other(why), _) | (_, Err(Miss::Other(why))) => {
                Err(SetupError::NotThisBrand(why))
            }
            (Miss::Nothing(https_why), Err(Miss::Nothing(http_why))) => Err(
                SetupError::Unreachable(format!("HTTPS: {https_why}; HTTP: {http_why}")),
            ),
        }
    }

    /// A client for this one camera. Over HTTPS it accepts the camera's
    /// self-signed certificate (and a name that does not match its address):
    /// it is used only for the setup of this camera on the local network and
    /// dropped with it, never reused for anything else.
    fn new(ip: Ipv4Addr, port: u16, scheme: Scheme, limits: Limits) -> Result<Self, SetupError> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(limits.connect)
            .timeout(limits.connect.saturating_add(limits.reply));
        if scheme == Scheme::Https {
            builder = builder
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true);
        }
        let http = builder.build().map_err(|_| {
            SetupError::Unreachable("the connection could not be prepared".to_owned())
        })?;
        Ok(Self {
            http,
            address: SocketAddrV4::new(ip, port),
            scheme,
            limits,
            token: None,
        })
    }

    /// How the API was reached.
    pub(crate) fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// One request and its capped reply body (any HTTP status), within the
    /// limits.
    async fn exchange(
        &self,
        cmd: &str,
        token: Option<&str>,
        body: &Value,
    ) -> Result<(u16, Vec<u8>), Failure> {
        let url = format!(
            "{}://{}/cgi-bin/api.cgi",
            self.scheme.url_scheme(),
            self.address
        );
        let mut request = self.http.post(url).query(&[("cmd", cmd)]);
        if let Some(token) = token {
            request = request.query(&[("token", token)]);
        }
        let request = request.json(body);
        let bound = self.limits.connect.saturating_add(self.limits.reply);
        match tokio::time::timeout(bound, read(request)).await {
            Ok(result) => result,
            Err(_) => Err(Failure::Silent("timed out")),
        }
    }

    /// Ask, without a password, whether this port answers the API.
    async fn probe(&self) -> Result<(), Miss> {
        let body = command("GetDevInfo", json!({}));
        match self.exchange("GetDevInfo", None, &body).await {
            Ok((_, reply)) if parse_reply(&reply).is_some() => Ok(()),
            Ok((status, _)) => Err(Miss::Other(format!(
                "{} answered (status {status}) without the Reolink API",
                self.scheme.name()
            ))),
            Err(Failure::Silent(why)) => Err(Miss::Nothing(why.to_owned())),
            Err(Failure::Broken(why)) => Err(Miss::Other(format!("{}: {why}", self.scheme.name()))),
        }
    }

    /// Sign in once with `credentials`, counted in `budget` before the
    /// password is sent; never retried.
    pub(crate) async fn login(
        &mut self,
        credentials: &Credentials,
        budget: &AuthBudget,
    ) -> Result<(), SetupError> {
        let body = command(
            "Login",
            json!({ "User": {
                "Version": "0",
                "userName": credentials.username,
                "password": credentials.password,
            } }),
        );
        let secrets = [credentials.password.as_str()];
        let Some(spend) = budget.spend(Service::Setup, u32::MAX) else {
            return Err(SetupError::HeldBack);
        };
        let (_, raw) = self
            .exchange("Login", None, &body)
            .await
            .map_err(|failure| SetupError::NoClearAnswer(failure.text()))?;
        let Some(reply) = parse_reply(&raw) else {
            return Err(SetupError::NoClearAnswer(
                "the answer could not be read".to_owned(),
            ));
        };
        if reply.code == Some(0) {
            let token = reply
                .value
                .as_ref()
                .and_then(|v| v.get("Token"))
                .and_then(|t| t.get("name"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty());
            return match token {
                Some(token) => {
                    self.token = Some(token.to_owned());
                    budget.accepted(spend);
                    Ok(())
                }
                None => Err(SetupError::NoClearAnswer(
                    "signed in without a session token".to_owned(),
                )),
            };
        }
        if reply.is_login_refusal(&secrets) {
            budget.refused(spend);
            return Err(SetupError::Refused);
        }
        Err(SetupError::NoClearAnswer(reply.describe(&secrets)))
    }

    /// The camera's `NetPort` settings exactly as read.
    pub(crate) async fn net_port(&self) -> Result<Map<String, Value>, SetupError> {
        let token = self.signed_in()?;
        let body = command("GetNetPort", json!({}));
        let reply = self.call("GetNetPort", token, &body).await?;
        if reply.code != Some(0) {
            return Err(SetupError::Unsupported(reply.describe(&[token])));
        }
        reply
            .value
            .as_ref()
            .and_then(|v| v.get("NetPort"))
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| SetupError::Unsupported("no network port settings".to_owned()))
    }

    /// Write `net_port` back as the camera's `NetPort` settings.
    pub(crate) async fn set_net_port(
        &self,
        net_port: &Map<String, Value>,
    ) -> Result<(), SetupError> {
        let token = self.signed_in()?;
        let body = command("SetNetPort", json!({ "NetPort": net_port }));
        let reply = self.call("SetNetPort", token, &body).await?;
        if reply.code != Some(0) {
            return Err(SetupError::ChangeFailed(reply.describe(&[token])));
        }
        let rsp_code = reply
            .value
            .as_ref()
            .and_then(|v| v.get("rspCode"))
            .and_then(number);
        match rsp_code {
            None | Some(0) | Some(200) => Ok(()),
            Some(other) => Err(SetupError::ChangeFailed(format!("code {other}"))),
        }
    }

    /// Sign out, best effort; the token is forgotten either way.
    pub(crate) async fn logout(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        let body = command("Logout", json!({}));
        let _ = self.exchange("Logout", Some(&token), &body).await;
    }

    fn signed_in(&self) -> Result<&str, SetupError> {
        self.token
            .as_deref()
            .ok_or_else(|| SetupError::Invalid("not signed in".to_owned()))
    }

    /// A signed-in request whose reply must be the API's JSON.
    async fn call(&self, cmd: &str, token: &str, body: &Value) -> Result<Reply, SetupError> {
        let (_, raw) = self
            .exchange(cmd, Some(token), body)
            .await
            .map_err(|failure| SetupError::Unreachable(failure.text()))?;
        parse_reply(&raw).ok_or_else(|| SetupError::Invalid("not the Reolink API".to_owned()))
    }
}

/// Send `request` and read its reply, at most [`MAX_REPLY_BYTES`].
async fn read(request: reqwest::RequestBuilder) -> Result<(u16, Vec<u8>), Failure> {
    let mut response = request.send().await.map_err(Failure::from_reqwest)?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Failure::from_reqwest)? {
        if body.len().saturating_add(chunk.len()) > MAX_REPLY_BYTES {
            return Err(Failure::Broken("answer too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

/// `1`, `true` and `"1"` mean on.
fn is_on(value: &Value) -> bool {
    match value {
        Value::Bool(on) => *on,
        Value::String(s) => s.trim() == "1",
        other => number(other) == Some(1),
    }
}

/// rtspEnable and onvifEnable set to 1; every other field exactly as read.
/// None when both are already 1. A field the camera does not list is not
/// added (its firmware has no such switch).
pub(crate) fn with_rtsp_and_onvif_on(net_port: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut changed = net_port.clone();
    let mut any = false;
    for key in ["rtspEnable", "onvifEnable"] {
        if let Some(value) = changed.get_mut(key) {
            if !is_on(value) {
                *value = Value::from(1);
                any = true;
            }
        }
    }
    any.then_some(changed)
}

fn port(net_port: &Map<String, Value>, key: &str, default: u16) -> u16 {
    net_port
        .get(key)
        .and_then(number)
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&p| p != 0)
        .unwrap_or(default)
}

/// The RTSP port the settings name (`rtspPort`), else 554 (also for 0 / out
/// of range / non-numbers).
pub(crate) fn rtsp_port(net_port: &Map<String, Value>) -> u16 {
    port(net_port, "rtspPort", DEFAULT_RTSP_PORT)
}

/// The ONVIF port (`onvifPort`), else 8000.
pub(crate) fn onvif_port(net_port: &Map<String, Value>) -> u16 {
    port(net_port, "onvifPort", DEFAULT_ONVIF_PORT)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    use super::*;

    const PASSWORD: &str = "Zq7-PASSWORD-tangerine-4411";
    const TOKEN: &str = "TOKENa1b2c3d4e5f6";
    const FAST: Limits = Limits {
        connect: Duration::from_millis(300),
        reply: Duration::from_millis(400),
    };
    const LOCALHOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

    /// One request the mock received.
    #[derive(Debug, Clone)]
    struct Seen {
        /// Path and query.
        target: String,
        cmd: String,
        token: Option<String>,
        body: Value,
    }

    enum Answer {
        Json(Value),
        Raw(u16, &'static str),
        Hang,
    }

    type Handler = dyn Fn(&str, &Value) -> Answer + Send + Sync;

    struct Mock {
        port: u16,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Mock {
        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }

        fn cmds(&self) -> Vec<String> {
            self.seen().into_iter().map(|s| s.cmd).collect()
        }
    }

    fn query_value(target: &str, key: &str) -> Option<String> {
        let query = target.split_once('?')?.1;
        query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == key).then(|| v.to_owned())
        })
    }

    /// A small HTTP/1.1 server answering each request through `handler`,
    /// over TLS when `tls` is given.
    async fn mock(
        tls: Option<Arc<rustls::ServerConfig>>,
        handler: impl Fn(&str, &Value) -> Answer + Send + Sync + 'static,
    ) -> Mock {
        let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
        let record = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let record = record.clone();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    match acceptor {
                        Some(acceptor) => {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                serve(stream, &*handler, &record).await;
                            }
                        }
                        None => serve(stream, &*handler, &record).await,
                    }
                });
            }
        });
        Mock { port, seen }
    }

    async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
        mut stream: S,
        handler: &Handler,
        record: &Mutex<Vec<Seen>>,
    ) {
        let mut buffer = Vec::new();
        let head_end = loop {
            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
        let target = head.split(' ').nth(1).unwrap_or_default().to_owned();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        while buffer.len() < head_end + length {
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            }
        }
        let body: Value =
            serde_json::from_slice(&buffer[head_end..head_end + length]).unwrap_or(Value::Null);
        let cmd = query_value(&target, "cmd").unwrap_or_default();
        record.lock().unwrap().push(Seen {
            token: query_value(&target, "token"),
            target,
            cmd: cmd.clone(),
            body: body.clone(),
        });
        let (status, content_type, text) = match handler(&cmd, &body) {
            Answer::Json(json) => (200, "application/json", json.to_string()),
            Answer::Raw(status, text) => (status, "text/html", text.to_owned()),
            Answer::Hang => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                return;
            }
        };
        let response = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    /// A port with nothing listening.
    async fn closed_port() -> u16 {
        let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        listener.local_addr().unwrap().port()
    }

    fn ok(cmd: &str, value: Value) -> Answer {
        Answer::Json(json!([{ "cmd": cmd, "code": 0, "value": value }]))
    }

    fn error(cmd: &str, rsp_code: i64, detail: &str) -> Answer {
        Answer::Json(json!([{
            "cmd": cmd, "code": 1,
            "error": { "rspCode": rsp_code, "detail": detail },
        }]))
    }

    fn net_port_off() -> Map<String, Value> {
        json!({
            "httpEnable": 1, "httpPort": 80,
            "httpsEnable": 0, "httpsPort": 443,
            "mediaPort": 9000,
            "onvifEnable": 0, "onvifPort": 8000,
            "rtmpEnable": 0, "rtmpPort": 1935,
            "rtspEnable": 0, "rtspPort": 554,
            "someFutureField": { "kept": [1, "two"] },
        })
        .as_object()
        .unwrap()
        .clone()
    }

    /// A camera with the right password `PASSWORD` and the given settings.
    fn camera(net_port: Map<String, Value>) -> impl Fn(&str, &Value) -> Answer + Send + Sync {
        move |cmd, body| match cmd {
            "GetDevInfo" => error(cmd, -6, "please login first"),
            "Login" => {
                let user = &body[0]["param"]["User"];
                if user["userName"] == "admin" && user["password"] == PASSWORD {
                    ok(
                        cmd,
                        json!({ "Token": { "leaseTime": 3600, "name": TOKEN } }),
                    )
                } else {
                    error(cmd, LOGIN_FAILED, "login failed")
                }
            }
            "GetNetPort" => ok(cmd, json!({ "NetPort": net_port.clone() })),
            "SetNetPort" => ok(cmd, json!({ "rspCode": 200 })),
            "Logout" => ok(cmd, json!({ "rspCode": 200 })),
            _ => error(cmd, -9, "not support"),
        }
    }

    fn credentials(password: &str) -> Credentials {
        Credentials {
            username: "admin".into(),
            password: password.into(),
            allow_password_text: false,
        }
    }

    async fn over_http(mock: &Mock) -> Reolink {
        let ports = Ports {
            http: mock.port,
            https: closed_port().await,
        };
        Reolink::connect(LOCALHOST, ports, true, FAST)
            .await
            .unwrap()
    }

    fn self_signed() -> Arc<rustls::ServerConfig> {
        // A test-only certificate, for a name that is not the address used.
        let certified = rcgen::generate_simple_self_signed(vec!["camera.invalid".into()]).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()),
        );
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certified.cert.der().clone()], key)
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn turns_rtsp_and_onvif_on_over_http_when_allowed() {
        let mock = mock(None, camera(net_port_off())).await;
        let mut reolink = over_http(&mock).await;
        assert_eq!(reolink.scheme(), Scheme::Http);
        let budget = AuthBudget::new(2, None);
        reolink
            .login(&credentials(PASSWORD), &budget)
            .await
            .unwrap();
        let read = reolink.net_port().await.unwrap();
        assert_eq!(read, net_port_off());
        let changed = with_rtsp_and_onvif_on(&read).unwrap();
        reolink.set_net_port(&changed).await.unwrap();
        reolink.logout().await;
        assert!(format!("{reolink:?}").contains("token: None"));

        assert_eq!(
            mock.cmds(),
            ["GetDevInfo", "Login", "GetNetPort", "SetNetPort", "Logout"]
        );
        let seen = mock.seen();
        assert!(seen[0]
            .target
            .starts_with("/cgi-bin/api.cgi?cmd=GetDevInfo"));
        assert_eq!(seen[1].token, None);
        assert_eq!(
            seen[1].body[0]["param"]["User"],
            json!({ "Version": "0", "userName": "admin", "password": PASSWORD })
        );
        for request in &seen[2..] {
            assert_eq!(request.token.as_deref(), Some(TOKEN));
        }
        let mut expected = net_port_off();
        expected.insert("rtspEnable".into(), json!(1));
        expected.insert("onvifEnable".into(), json!(1));
        assert_eq!(
            seen[3].body,
            json!([{ "cmd": "SetNetPort", "action": 0, "param": { "NetPort": expected } }])
        );
        let sent = seen[3].body[0]["param"]["NetPort"].as_object().unwrap();
        assert_eq!(sent["rtmpEnable"], 0);
        assert_eq!(sent["httpPort"], 80);
        assert_eq!(sent["mediaPort"], 9000);
        assert_eq!(sent["someFutureField"], json!({ "kept": [1, "two"] }));

        let tally = budget.tally();
        assert!(tally.setup_accepted);
        assert_eq!(tally.sent(), 0);
    }

    #[tokio::test]
    async fn a_refused_login_is_counted_as_refused() {
        let mock = mock(None, camera(net_port_off())).await;
        let mut reolink = over_http(&mock).await;
        let budget = AuthBudget::new(2, None);
        assert_eq!(
            reolink.login(&credentials("wrong"), &budget).await,
            Err(SetupError::Refused)
        );
        let tally = budget.tally();
        assert_eq!((tally.setup_sent, tally.setup_refused), (1, 1));
        assert!(!tally.setup_accepted);
        // Not signed in: nothing more is asked.
        assert_eq!(
            reolink.net_port().await,
            Err(SetupError::Invalid("not signed in".into()))
        );
        assert_eq!(mock.cmds(), ["GetDevInfo", "Login"]);
    }

    #[tokio::test]
    async fn an_earlier_refusal_leaves_one_login_then_holds_back() {
        let mock = mock(None, camera(net_port_off())).await;
        let mut reolink = over_http(&mock).await;
        // ONVIF already refused the password once.
        let budget = AuthBudget::new(2, None);
        let onvif = budget.spend(Service::Onvif, 1).unwrap();
        budget.refused(onvif);

        assert_eq!(
            reolink.login(&credentials("wrong"), &budget).await,
            Err(SetupError::Refused)
        );
        assert_eq!(
            reolink.login(&credentials("wrong"), &budget).await,
            Err(SetupError::HeldBack)
        );
        let logins = mock.cmds().iter().filter(|c| *c == "Login").count();
        assert_eq!(logins, 1);
        let tally = budget.tally();
        assert_eq!((tally.sent(), tally.refused()), (2, 2));
        assert!(tally.held_back);
    }

    #[tokio::test]
    async fn other_login_failures_stay_counted_without_a_refusal() {
        let mock = mock(None, |cmd: &str, _: &Value| match cmd {
            "GetDevInfo" => error(cmd, -6, "please login first"),
            _ => error(cmd, MAX_SESSION, "max session"),
        })
        .await;
        let mut reolink = over_http(&mock).await;
        let budget = AuthBudget::new(2, None);
        let result = reolink.login(&credentials(PASSWORD), &budget).await;
        assert_eq!(
            result,
            Err(SetupError::NoClearAnswer("max session (code -5)".into()))
        );
        let tally = budget.tally();
        assert_eq!((tally.setup_sent, tally.setup_refused), (1, 0));
    }

    #[test]
    fn already_on_needs_no_change() {
        for on in [json!(1), json!(true), json!("1")] {
            let mut net_port = net_port_off();
            net_port.insert("rtspEnable".into(), on.clone());
            net_port.insert("onvifEnable".into(), json!(1));
            assert_eq!(with_rtsp_and_onvif_on(&net_port), None, "{on}");
        }
        // One off: only that one changes; the other keeps its form.
        let mut net_port = net_port_off();
        net_port.insert("rtspEnable".into(), json!(true));
        let changed = with_rtsp_and_onvif_on(&net_port).unwrap();
        assert_eq!(changed["rtspEnable"], json!(true));
        assert_eq!(changed["onvifEnable"], json!(1));
        for off in [json!(0), json!(false), json!("0"), Value::Null] {
            let mut net_port = net_port_off();
            net_port.insert("onvifEnable".into(), json!(1));
            net_port.insert("rtspEnable".into(), off.clone());
            let changed = with_rtsp_and_onvif_on(&net_port).unwrap();
            assert_eq!(changed["rtspEnable"], json!(1), "{off}");
        }
        // A switch the firmware does not list is not added.
        let mut net_port = net_port_off();
        net_port.remove("onvifEnable");
        let changed = with_rtsp_and_onvif_on(&net_port).unwrap();
        assert!(!changed.contains_key("onvifEnable"));
        net_port.insert("rtspEnable".into(), json!(1));
        assert_eq!(with_rtsp_and_onvif_on(&net_port), None);
    }

    #[tokio::test]
    async fn a_web_page_or_a_404_is_not_this_brand() {
        for answer in [
            (200, "<html><body>Router login</body></html>"),
            (404, "Not Found"),
        ] {
            let mock = mock(None, move |_: &str, _: &Value| {
                Answer::Raw(answer.0, answer.1)
            })
            .await;
            let ports = Ports {
                http: mock.port,
                https: closed_port().await,
            };
            let result = Reolink::connect(LOCALHOST, ports, true, FAST).await;
            assert!(
                matches!(result, Err(SetupError::NotThisBrand(_))),
                "{result:?}"
            );
        }
        // JSON, but not the API's.
        let mock = mock(None, |_: &str, _: &Value| Answer::Json(json!({"ok": true}))).await;
        let ports = Ports {
            http: mock.port,
            https: closed_port().await,
        };
        let result = Reolink::connect(LOCALHOST, ports, true, FAST).await;
        assert!(
            matches!(result, Err(SetupError::NotThisBrand(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn nothing_listening_is_unreachable() {
        let ports = Ports {
            http: closed_port().await,
            https: closed_port().await,
        };
        let result = Reolink::connect(LOCALHOST, ports, true, FAST).await;
        assert!(
            matches!(result, Err(SetupError::Unreachable(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn http_only_without_permission_sends_no_password() {
        let mock = mock(None, camera(net_port_off())).await;
        let ports = Ports {
            http: mock.port,
            https: closed_port().await,
        };
        let result = Reolink::connect(LOCALHOST, ports, false, FAST).await;
        assert!(
            matches!(result, Err(SetupError::EncryptionUnavailable)),
            "{result:?}"
        );
        assert_eq!(mock.cmds(), ["GetDevInfo"]);
    }

    #[tokio::test]
    async fn https_is_preferred_and_a_self_signed_certificate_accepted() {
        let https = mock(Some(self_signed()), camera(net_port_off())).await;
        let http = mock(None, camera(net_port_off())).await;
        let ports = Ports {
            http: http.port,
            https: https.port,
        };
        let mut reolink = Reolink::connect(LOCALHOST, ports, false, FAST)
            .await
            .unwrap();
        assert_eq!(reolink.scheme(), Scheme::Https);
        let budget = AuthBudget::new(2, None);
        reolink
            .login(&credentials(PASSWORD), &budget)
            .await
            .unwrap();
        let changed = with_rtsp_and_onvif_on(&reolink.net_port().await.unwrap()).unwrap();
        reolink.set_net_port(&changed).await.unwrap();
        reolink.logout().await;
        assert_eq!(
            https.cmds(),
            ["GetDevInfo", "Login", "GetNetPort", "SetNetPort", "Logout"]
        );
        assert!(http.cmds().is_empty());
        // HTTPS answering something else, HTTP the API: still no password
        // over HTTP unless allowed.
        let other = mock(Some(self_signed()), |_: &str, _: &Value| {
            Answer::Raw(404, "Not Found")
        })
        .await;
        let ports = Ports {
            http: http.port,
            https: other.port,
        };
        let result = Reolink::connect(LOCALHOST, ports, false, FAST).await;
        assert!(
            matches!(result, Err(SetupError::EncryptionUnavailable)),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn replies_that_never_come_end_within_the_limits() {
        let silent = mock(None, |_: &str, _: &Value| Answer::Hang).await;
        let ports = Ports {
            http: silent.port,
            https: silent.port,
        };
        let started = Instant::now();
        let result = Reolink::connect(LOCALHOST, ports, true, FAST).await;
        assert!(
            matches!(result, Err(SetupError::Unreachable(_))),
            "{result:?}"
        );
        // Two probes, each within connect + reply.
        assert!(started.elapsed() < Duration::from_millis(2 * 700 + 1500));

        // The camera stops answering once the password is sent.
        let mock = mock(None, |cmd: &str, _: &Value| match cmd {
            "GetDevInfo" => error(cmd, -6, "please login first"),
            _ => Answer::Hang,
        })
        .await;
        let mut reolink = over_http(&mock).await;
        let budget = AuthBudget::new(2, None);
        let started = Instant::now();
        let result = reolink.login(&credentials(PASSWORD), &budget).await;
        assert_eq!(result, Err(SetupError::NoClearAnswer("timed out".into())));
        assert!(started.elapsed() < Duration::from_millis(700 + 1500));
        assert_eq!(budget.tally().setup_sent, 1);
    }

    #[tokio::test]
    async fn dropping_the_login_stops_it_at_once() {
        let mock = mock(None, |cmd: &str, _: &Value| match cmd {
            "GetDevInfo" => error(cmd, -6, "please login first"),
            _ => Answer::Hang,
        })
        .await;
        let slow = Limits {
            connect: Duration::from_secs(10),
            reply: Duration::from_secs(10),
        };
        let ports = Ports {
            http: mock.port,
            https: closed_port().await,
        };
        let mut reolink = Reolink::connect(LOCALHOST, ports, true, slow)
            .await
            .unwrap();
        let budget = AuthBudget::new(2, None);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let creds = credentials(PASSWORD);
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(SetupError::Cancelled),
            result = reolink.login(&creds, &budget) => result,
        };
        assert_eq!(result, Err(SetupError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(2));
        // The password went out: it stays counted.
        assert_eq!(budget.tally().setup_sent, 1);
    }

    #[tokio::test]
    async fn a_refused_change_is_change_failed() {
        let base = camera(net_port_off());
        let mock = mock(None, move |cmd: &str, body: &Value| match cmd {
            "SetNetPort" => error(cmd, -4, "param error"),
            _ => base(cmd, body),
        })
        .await;
        let mut reolink = over_http(&mock).await;
        let budget = AuthBudget::new(2, None);
        reolink
            .login(&credentials(PASSWORD), &budget)
            .await
            .unwrap();
        let changed = with_rtsp_and_onvif_on(&reolink.net_port().await.unwrap()).unwrap();
        assert_eq!(
            reolink.set_net_port(&changed).await,
            Err(SetupError::ChangeFailed("param error (code -4)".into()))
        );
    }

    #[tokio::test]
    async fn missing_settings_are_unsupported() {
        let base = camera(net_port_off());
        let mock = mock(None, move |cmd: &str, body: &Value| match cmd {
            "GetNetPort" => ok(cmd, json!({ "Other": {} })),
            _ => base(cmd, body),
        })
        .await;
        let mut reolink = over_http(&mock).await;
        let budget = AuthBudget::new(2, None);
        reolink
            .login(&credentials(PASSWORD), &budget)
            .await
            .unwrap();
        assert!(matches!(
            reolink.net_port().await,
            Err(SetupError::Unsupported(_))
        ));
    }

    #[test]
    fn ports_fall_back_to_the_defaults() {
        let read = |value: Value| json!({ "rtspPort": value, "onvifPort": value });
        let cases = [
            (json!(8554), 8554, 8554),
            (json!("10554"), 10554, 10554),
            (json!(0), 554, 8000),
            (json!(65536), 554, 8000),
            (json!(-1), 554, 8000),
            (json!("port"), 554, 8000),
            (json!(null), 554, 8000),
            (json!(true), 554, 8000),
            (json!(1.5), 554, 8000),
        ];
        for (value, rtsp, onvif) in cases {
            let net_port = read(value.clone());
            let net_port = net_port.as_object().unwrap();
            assert_eq!(rtsp_port(net_port), rtsp, "{value}");
            assert_eq!(onvif_port(net_port), onvif, "{value}");
        }
        assert_eq!(rtsp_port(&Map::new()), 554);
        assert_eq!(onvif_port(&Map::new()), 8000);
    }

    #[tokio::test]
    async fn no_secret_reaches_an_error_or_debug_output() {
        // A camera that echoes the password and the token in its errors,
        // then stops answering.
        let mock = mock(None, |cmd: &str, _: &Value| match cmd {
            "GetDevInfo" => error(cmd, -6, "please login first"),
            "Login" => error(cmd, -12, &format!("bad request {PASSWORD}")),
            "GetNetPort" => error(cmd, -1, &format!("no session {TOKEN}")),
            _ => Answer::Hang,
        })
        .await;
        let mut reolink = over_http(&mock).await;
        let budget = AuthBudget::new(10, None);
        let mut errors = Vec::new();
        errors.push(
            reolink
                .login(&credentials(PASSWORD), &budget)
                .await
                .unwrap_err(),
        );
        // Signed in by hand to see the token's errors.
        reolink.token = Some(TOKEN.to_owned());
        let debug = format!("{reolink:?}");
        assert!(!debug.contains(TOKEN), "{debug}");
        assert!(debug.contains(REDACTED), "{debug}");
        errors.push(reolink.net_port().await.unwrap_err());
        errors.push(reolink.set_net_port(&net_port_off()).await.unwrap_err());
        assert_eq!(
            errors[0],
            SetupError::NoClearAnswer("bad request <redacted> (code -12)".into())
        );
        for error in &errors {
            for text in [error.to_string(), format!("{error:?}")] {
                assert!(!text.contains(PASSWORD), "{text}");
                assert!(!text.contains(TOKEN), "{text}");
                assert!(!text.contains("api.cgi"), "{text}");
                assert!(!text.contains("127.0.0.1"), "{text}");
            }
        }
        assert!(format!("{:?}", credentials(PASSWORD))
            .find(PASSWORD)
            .is_none());
    }
}
