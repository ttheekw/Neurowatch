//! Turning RTSP on for an EZVIZ camera over its local command port (TCP
//! 8000), with the camera's own username and password.
//!
//! The sign-in is a challenge and response: NeuroWatch sends the username
//! and a fresh throwaway RSA-1024 public key, the camera answers with a
//! challenge encrypted to that key and a seed, and NeuroWatch proves the
//! password with two HMAC-MD5 values keyed with the challenge. The password
//! itself never goes over the network. The camera answers with a session;
//! each later command goes over a new connection and carries an auth word
//! derived from the session with 4-round AES-128 (`crypto`). The only command
//! sent is the `servicesSwitch` read and write; only its `rtsp` switch is
//! changed, every other switch (UPnP included) is written back as read.
//!
//! The response frame is the only request derived from the password: it is
//! counted in the sign-in budget shared with ONVIF and RTSP before it is
//! sent, and not sent at all when the budget is spent, so a camera is never
//! asked with a wrong password more than the budget allows. A login sends it
//! at most once and never retries. Every connection and reply has a time
//! limit, replies are capped at 64 KiB, and nothing a camera sends can make
//! this code panic. Nothing here logs; errors and `Debug` output carry no
//! password, challenge, seed, session id or key.
//!
//! A clean-room pure-Rust implementation of the camera's local protocol: no
//! vendor SDK.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::common::{Limits, SetupError};
use super::crypto::{self, RsaKey, AES_BLOCK, MODULUS_BYTES};
use crate::discovery::detect::budget::{AuthBudget, Service};
use crate::discovery::onvif::Credentials;

/// The camera's local command port.
pub(crate) const PORT: u16 = 8000;

/// Frame header: `[total_len, family, auth_word, command_id]`, big-endian.
const HEADER_LEN: usize = 16;
/// The longest reply read.
const MAX_REPLY: usize = 64 * 1024;
/// The longest request sent.
const MAX_REQUEST: usize = 64 * 1024;

const LOGIN_FAMILY: u32 = 0x5a00_0000;
const LOGIN_COMMAND: u32 = 0x0001_0000;
const CONTROL_FAMILY: u32 = 0x6300_0000;
/// An ISAPI request wrapped in a command frame ("STDXML").
const STDXML_COMMAND: u32 = 0x0011_7000;

/// Login body prefix: these 8 bytes, the client's IPv4 address reversed,
/// then [`LOGIN_PREFIX_TAIL`].
const LOGIN_PREFIX_HEAD: [u8; 8] = [0x05, 0x01, 0x3d, 0x4b, 0x00, 0x00, 0x00, 0x01];
const LOGIN_PREFIX_TAIL: [u8; 8] = [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6f, 0x00];
const LOGIN_PREFIX_LEN: usize = LOGIN_PREFIX_HEAD.len() + 4 + LOGIN_PREFIX_TAIL.len();
/// The username field of the first login frame, NUL-padded.
const USERNAME_FIELD: usize = 48;
/// The challenge reply: an RSA ciphertext, then the password seed.
const SEED_LEN: usize = 64;
/// The response frame: the username HMAC zero-padded to this width...
const USER_MAC_FIELD: usize = 32;
/// ...then the password HMAC.
const PASSWORD_MAC_FIELD: usize = 16;
/// The session reply body: the session id, then the NUL-terminated serial.
const SESSION_ID_LEN: usize = 4;
const SERIAL_END: usize = 48;
/// AES rounds of the control auth word (see `crypto::aes128_encrypt`).
const AUTH_WORD_ROUNDS: u8 = 4;

const SERVICES_SWITCH_GET: &str = "GET /ISAPI/EZVIZ/IPC/System/servicesSwitch?format=json\r\n";
const SERVICES_SWITCH_PUT: &str = "PUT /ISAPI/EZVIZ/IPC/System/servicesSwitch?format=json\r\n";

type HmacMd5 = Hmac<md5::Md5>;

/// A signed-in session on one camera.
pub(crate) struct Session {
    /// From the session reply's header (the family slot).
    auth_seed: u32,
    session_id: [u8; SESSION_ID_LEN],
    aes_key: [u8; AES_BLOCK],
    client: Ipv4Addr,
    serial: String,
}

/// Never shows the session id, the seed or the key.
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("serial", &self.serial)
            .field("client", &self.client)
            .field("auth_seed", &"<redacted>")
            .field("session_id", &"<redacted>")
            .field("aes_key", &"<redacted>")
            .finish()
    }
}

impl Session {
    /// The camera's serial number, as it gave it (printable ASCII only).
    pub(crate) fn serial(&self) -> &str {
        &self.serial
    }

    fn session_word(&self) -> u32 {
        u32::from_be_bytes(self.session_id)
    }
}

// ---------------------------------------------------------------------------
// Frames
// ---------------------------------------------------------------------------

fn invalid(why: &str) -> SetupError {
    SetupError::Invalid(why.to_owned())
}

/// One frame: the header, then `body`.
fn frame(family: u32, auth_word: u32, command: u32, body: &[u8]) -> Result<Vec<u8>, SetupError> {
    let total = HEADER_LEN + body.len();
    let total_word = u32::try_from(total)
        .ok()
        .filter(|_| total <= MAX_REQUEST)
        .ok_or_else(|| invalid("the request is too long"))?;
    let mut out = Vec::with_capacity(total);
    for word in [total_word, family, auth_word, command] {
        out.extend_from_slice(&word.to_be_bytes());
    }
    out.extend_from_slice(body);
    Ok(out)
}

fn reversed(ip: Ipv4Addr) -> [u8; 4] {
    let mut octets = ip.octets();
    octets.reverse();
    octets
}

fn login_prefix(client: Ipv4Addr) -> [u8; LOGIN_PREFIX_LEN] {
    let mut prefix = [0u8; LOGIN_PREFIX_LEN];
    let address = reversed(client);
    let parts = LOGIN_PREFIX_HEAD
        .iter()
        .chain(address.iter())
        .chain(LOGIN_PREFIX_TAIL.iter());
    for (b, part) in prefix.iter_mut().zip(parts) {
        *b = *part;
    }
    prefix
}

/// `bytes` zero-padded to `width` (`bytes` is never longer here).
fn padded(bytes: &[u8], width: usize) -> Vec<u8> {
    let mut out = vec![0u8; width];
    for (b, src) in out.iter_mut().zip(bytes) {
        *b = *src;
    }
    out
}

/// The username, NUL-padded; it must leave room for one NUL.
fn username_field(username: &str) -> Result<Vec<u8>, SetupError> {
    let bytes = username.as_bytes();
    if bytes.len() >= USERNAME_FIELD || bytes.contains(&0) {
        return Err(SetupError::Unsupported(format!(
            "usernames longer than {} bytes",
            USERNAME_FIELD - 1
        )));
    }
    Ok(padded(bytes, USERNAME_FIELD))
}

/// The first login frame's body: prefix, username, public key.
fn hello_body(client: Ipv4Addr, username_field: &[u8], public_key_der: &[u8]) -> Vec<u8> {
    let mut body = login_prefix(client).to_vec();
    body.extend_from_slice(username_field);
    body.extend_from_slice(public_key_der);
    body
}

/// The response frame's body: prefix, username HMAC, password HMAC.
fn answer_body(client: Ipv4Addr, user_mac: &[u8; 16], password_mac: &[u8; 16]) -> Vec<u8> {
    let mut body = login_prefix(client).to_vec();
    body.extend_from_slice(&padded(user_mac, USER_MAC_FIELD));
    body.extend_from_slice(&padded(password_mac, PASSWORD_MAC_FIELD));
    body
}

fn hmac_md5(key: &[u8], message: &[u8]) -> Result<[u8; 16], SetupError> {
    let mut mac = <HmacMd5 as Mac>::new_from_slice(key)
        .map_err(|_| invalid("the login challenge could not be used"))?;
    mac.update(message);
    let mut out = [0u8; 16];
    for (b, src) in out.iter_mut().zip(mac.finalize().into_bytes().iter()) {
        *b = *src;
    }
    Ok(out)
}

/// `lowercase_hex(SHA-256(username || seed || password))`.
fn password_digest_hex(username: &str, seed: &[u8], password: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(username.as_bytes());
    hasher.update(seed);
    hasher.update(password.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What the decrypted login challenge gives.
struct Challenge {
    /// The challenge without its trailing NUL bytes.
    hmac_key: Vec<u8>,
    /// The first 16 bytes of the challenge.
    aes_key: [u8; AES_BLOCK],
}

impl Challenge {
    fn from_plain(plain: &[u8]) -> Result<Self, SetupError> {
        let aes_key: [u8; AES_BLOCK] = plain
            .get(..AES_BLOCK)
            .and_then(|k| k.try_into().ok())
            .ok_or_else(|| invalid("the login challenge is too short"))?;
        let end = plain.iter().rposition(|&b| b != 0).map_or(0, |at| at + 1);
        let hmac_key = plain.get(..end).unwrap_or_default().to_vec();
        Ok(Self { hmac_key, aes_key })
    }

    /// (username HMAC, password HMAC) for the response frame.
    fn macs(
        &self,
        username: &str,
        seed: &[u8],
        password: &str,
    ) -> Result<([u8; 16], [u8; 16]), SetupError> {
        let user = hmac_md5(&self.hmac_key, username.as_bytes())?;
        let digest = password_digest_hex(username, seed, password);
        let pass = hmac_md5(&self.hmac_key, digest.as_bytes())?;
        Ok((user, pass))
    }
}

/// The zeroed block whose 4-round AES gives the auth word: bytes 0..4 hold
/// `auth_seed + 2·command` (wrapping), little-endian.
fn auth_block(auth_seed: u32, command: u32) -> [u8; AES_BLOCK] {
    let mut block = [0u8; AES_BLOCK];
    let value = auth_seed.wrapping_add(2u32.wrapping_mul(command));
    for (b, src) in block.iter_mut().zip(value.to_le_bytes()) {
        *b = src;
    }
    block
}

/// The four little-endian words of a block XORed together.
fn fold_words(block: &[u8; AES_BLOCK]) -> u32 {
    block
        .as_chunks::<4>()
        .0
        .iter()
        .fold(0, |acc, word| acc ^ u32::from_le_bytes(*word))
}

/// The auth word of a control frame for `command`.
fn auth_word(
    aes_key: &[u8; AES_BLOCK],
    auth_seed: u32,
    session_word: u32,
    command: u32,
) -> Result<u32, SetupError> {
    let block = auth_block(auth_seed, command);
    let encrypted = crypto::aes128_encrypt(aes_key, &block, AUTH_WORD_ROUNDS)
        .ok_or_else(|| invalid("the auth word could not be made"))?;
    Ok(fold_words(&encrypted).wrapping_add(session_word))
}

/// A control frame's body: client address reversed, session id, 8 zero
/// bytes, then the command's own part.
fn control_body(session: &Session, tail: &[u8]) -> Vec<u8> {
    let mut body = reversed(session.client).to_vec();
    body.extend_from_slice(&session.session_id);
    body.extend_from_slice(&[0u8; 8]);
    body.extend_from_slice(tail);
    body
}

/// The STDXML part: 8 zero bytes, `12 + payload.len()`, the request line's
/// length, 4 flag bytes, then the request line and its JSON body.
fn stdxml_tail(request_line: &str, json: Option<&Value>) -> Result<Vec<u8>, SetupError> {
    let mut payload = request_line.as_bytes().to_vec();
    if let Some(json) = json {
        let body =
            serde_json::to_vec(json).map_err(|_| invalid("the settings could not be written"))?;
        payload.extend_from_slice(&body);
    }
    let too_long = || invalid("the request is too long");
    let total = u32::try_from(12 + payload.len()).map_err(|_| too_long())?;
    let request_len = u32::try_from(request_line.len()).map_err(|_| too_long())?;
    let mut tail = vec![0u8; 8];
    tail.extend_from_slice(&total.to_be_bytes());
    tail.extend_from_slice(&request_len.to_be_bytes());
    tail.extend_from_slice(&[0u8; 4]);
    tail.extend_from_slice(&payload);
    Ok(tail)
}

/// The first JSON object in a reply body.
fn first_json(body: &[u8]) -> Option<Value> {
    let start = body.iter().position(|&b| b == b'{')?;
    serde_json::Deserializer::from_slice(body.get(start..)?)
        .into_iter::<Value>()
        .next()?
        .ok()
}

/// Printable ASCII up to the first NUL.
fn sanitize_serial(field: &[u8]) -> String {
    field
        .iter()
        .take_while(|&&b| b != 0)
        .filter(|b| b.is_ascii_graphic())
        .map(|&b| char::from(b))
        .collect()
}

// ---------------------------------------------------------------------------
// Wire
// ---------------------------------------------------------------------------

/// Why a reply could not be read. Carries no reply bytes.
#[derive(Debug)]
enum Wire {
    Timeout,
    Closed,
    Io(std::io::ErrorKind),
    TooShort(u32),
    TooLong(u32),
}

impl std::fmt::Display for Wire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Wire::Timeout => f.write_str("no answer in time"),
            Wire::Closed => f.write_str("the connection closed"),
            Wire::Io(kind) => write!(f, "{kind}"),
            Wire::TooShort(len) => write!(f, "a frame of {len} bytes is shorter than its header"),
            Wire::TooLong(len) => write!(f, "a frame of {len} bytes is longer than allowed"),
        }
    }
}

impl From<std::io::Error> for Wire {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::UnexpectedEof => Wire::Closed,
            kind => Wire::Io(kind),
        }
    }
}

/// A reply frame: its header's word 1 (the family slot) and its body.
struct Reply {
    word1: u32,
    body: Vec<u8>,
}

async fn connect(addr: SocketAddr, limits: Limits) -> Result<TcpStream, SetupError> {
    match timeout(limits.connect, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        Ok(Err(error)) => Err(SetupError::Unreachable(error.kind().to_string())),
        Err(_) => Err(SetupError::Unreachable(format!(
            "no connection to port {} in time",
            addr.port()
        ))),
    }
}

/// This side's IPv4 address on `stream`.
fn client_ipv4(stream: &TcpStream) -> Result<Ipv4Addr, SetupError> {
    let local = stream
        .local_addr()
        .map_err(|e| SetupError::Unreachable(e.kind().to_string()))?;
    match local.ip() {
        IpAddr::V4(ip) => Ok(ip),
        IpAddr::V6(ip) => ip.to_ipv4_mapped().ok_or_else(|| {
            SetupError::Unreachable("the command port is reached over IPv4 only".into())
        }),
    }
}

async fn read_frame(stream: &mut TcpStream) -> Result<Reply, Wire> {
    let mut head = [0u8; HEADER_LEN];
    stream.read_exact(&mut head).await?;
    let word = |at: usize| {
        head.get(at..at + 4)
            .and_then(|w| w.try_into().ok())
            .map_or(0, u32::from_be_bytes)
    };
    let total_word = word(0);
    let word1 = word(4);
    let total = usize::try_from(total_word).map_err(|_| Wire::TooLong(total_word))?;
    if total < HEADER_LEN {
        return Err(Wire::TooShort(total_word));
    }
    if total > MAX_REPLY {
        return Err(Wire::TooLong(total_word));
    }
    let mut body = vec![0u8; total - HEADER_LEN];
    stream.read_exact(&mut body).await?;
    Ok(Reply { word1, body })
}

/// Send `request`, then read one reply, both within `limits.reply`.
async fn exchange(stream: &mut TcpStream, request: &[u8], limits: Limits) -> Result<Reply, Wire> {
    let round_trip = async {
        stream.write_all(request).await?;
        read_frame(stream).await
    };
    timeout(limits.reply, round_trip)
        .await
        .map_err(|_| Wire::Timeout)?
}

// ---------------------------------------------------------------------------
// Login
// ---------------------------------------------------------------------------

/// What the session reply says.
enum SessionReply {
    Accepted {
        auth_seed: u32,
        session_id: [u8; SESSION_ID_LEN],
        serial: String,
    },
    Refused,
}

fn parse_session_reply(reply: &Reply) -> Option<SessionReply> {
    let session_id: [u8; SESSION_ID_LEN] = reply.body.get(..SESSION_ID_LEN)?.try_into().ok()?;
    if session_id == [0; SESSION_ID_LEN] {
        return Some(SessionReply::Refused);
    }
    let serial_field = reply
        .body
        .get(SESSION_ID_LEN..reply.body.len().min(SERIAL_END))
        .unwrap_or_default();
    Some(SessionReply::Accepted {
        auth_seed: reply.word1,
        session_id,
        serial: sanitize_serial(serial_field),
    })
}

/// Sign in to the camera at `addr` (normally port [`PORT`]).
///
/// The response frame, the only request derived from the password, is
/// counted in `budget` before it is sent and not sent when the budget is
/// spent ([`SetupError::HeldBack`]). It is sent at most once.
pub(crate) async fn login(
    addr: SocketAddr,
    credentials: &Credentials,
    budget: &AuthBudget,
    limits: Limits,
) -> Result<Session, SetupError> {
    let username = username_field(&credentials.username)?;
    let key = tokio::task::spawn_blocking(RsaKey::generate)
        .await
        .map_err(|_| invalid("the sign-in key could not be made"))??;

    let mut stream = connect(addr, limits).await?;
    let client = client_ipv4(&stream)?;
    let hello = frame(
        LOGIN_FAMILY,
        0,
        LOGIN_COMMAND,
        &hello_body(client, &username, &key.public_key_der()),
    )?;
    let reply = exchange(&mut stream, &hello, limits)
        .await
        .map_err(|e| SetupError::NotThisBrand(format!("no login challenge: {e}")))?;
    let not_a_challenge =
        || SetupError::NotThisBrand("the answer is not an EZVIZ login challenge".into());
    let ciphertext = reply
        .body
        .get(..MODULUS_BYTES)
        .ok_or_else(not_a_challenge)?;
    let seed = reply
        .body
        .get(MODULUS_BYTES..MODULUS_BYTES + SEED_LEN)
        .ok_or_else(not_a_challenge)?;
    let challenge = Challenge::from_plain(&key.decrypt(ciphertext)?)?;
    drop(key);
    let (user_mac, password_mac) =
        challenge.macs(&credentials.username, seed, &credentials.password)?;
    let answer = frame(
        LOGIN_FAMILY,
        0,
        LOGIN_COMMAND,
        &answer_body(client, &user_mac, &password_mac),
    )?;

    // From here on the password counts.
    let Some(spend) = budget.spend(Service::Setup, u32::MAX) else {
        return Err(SetupError::HeldBack);
    };
    let reply = exchange(&mut stream, &answer, limits)
        .await
        .map_err(|e| SetupError::NoClearAnswer(e.to_string()))?;
    match parse_session_reply(&reply) {
        Some(SessionReply::Accepted {
            auth_seed,
            session_id,
            serial,
        }) => {
            budget.accepted(spend);
            Ok(Session {
                auth_seed,
                session_id,
                aes_key: challenge.aes_key,
                client,
                serial,
            })
        }
        Some(SessionReply::Refused) => {
            budget.refused(spend);
            Err(SetupError::Refused)
        }
        None => Err(SetupError::NoClearAnswer(
            "the answer to the sign-in could not be read".into(),
        )),
    }
}

// ---------------------------------------------------------------------------
// servicesSwitch
// ---------------------------------------------------------------------------

/// One STDXML request over a new connection; the reply's JSON.
async fn stdxml(
    addr: SocketAddr,
    session: &Session,
    request_line: &str,
    json: Option<&Value>,
    limits: Limits,
) -> Result<Value, SetupError> {
    let tail = stdxml_tail(request_line, json)?;
    let auth = auth_word(
        &session.aes_key,
        session.auth_seed,
        session.session_word(),
        STDXML_COMMAND,
    )?;
    let request = frame(
        CONTROL_FAMILY,
        auth,
        STDXML_COMMAND,
        &control_body(session, &tail),
    )?;
    let mut stream = connect(addr, limits).await?;
    let reply = match exchange(&mut stream, &request, limits).await {
        Ok(reply) => reply,
        Err(e @ (Wire::TooShort(_) | Wire::TooLong(_))) => {
            return Err(SetupError::Invalid(e.to_string()))
        }
        Err(e) => return Err(SetupError::Unreachable(e.to_string())),
    };
    first_json(&reply.body).ok_or_else(|| invalid("the answer holds no JSON"))
}

/// Read the camera's service switches (`GET .../servicesSwitch`).
pub(crate) async fn services_switch(
    addr: SocketAddr,
    session: &Session,
    limits: Limits,
) -> Result<Value, SetupError> {
    stdxml(addr, session, SERVICES_SWITCH_GET, None, limits).await
}

/// Write the camera's service switches (`PUT .../servicesSwitch`); the
/// reply's JSON (see [`put_accepted`]).
pub(crate) async fn set_services_switch(
    addr: SocketAddr,
    session: &Session,
    body: &Value,
    limits: Limits,
) -> Result<Value, SetupError> {
    stdxml(addr, session, SERVICES_SWITCH_PUT, Some(body), limits).await
}

/// A switch value that means on: `1`, `true` or `"1"`.
fn switch_is_on(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(on)) => *on,
        Some(Value::Number(n)) => n.as_u64() == Some(1) || n.as_f64() == Some(1.0),
        Some(Value::String(s)) => s.trim() == "1",
        _ => false,
    }
}

/// Whether `servicesSwitch.rtsp` is on in a `servicesSwitch` reply.
pub(crate) fn rtsp_is_on(current: &Value) -> bool {
    switch_is_on(current.get("servicesSwitch").and_then(|s| s.get("rtsp")))
}

/// The PUT body that turns RTSP on: the `servicesSwitch` reply as read,
/// with only `servicesSwitch.rtsp` set to on; every other field (`hiksdk`,
/// `web`, `upnp`, unknown ones, and anything beside `servicesSwitch`) stays
/// exactly as read. `Ok(None)` when RTSP is already on;
/// [`SetupError::Unsupported`] when the reply has no `servicesSwitch` object.
///
/// The new value keeps the old one's JSON type: `true` for a boolean,
/// `"1"` for a string, else the number 1.
pub(crate) fn with_rtsp_on(current: &Value) -> Result<Option<Value>, SetupError> {
    let switches = current
        .get("servicesSwitch")
        .and_then(Value::as_object)
        .ok_or_else(|| SetupError::Unsupported("no servicesSwitch settings".into()))?;
    let rtsp = switches.get("rtsp");
    if switch_is_on(rtsp) {
        return Ok(None);
    }
    let on = match rtsp {
        Some(Value::Bool(_)) => Value::Bool(true),
        Some(Value::String(_)) => Value::String("1".into()),
        _ => Value::from(1),
    };
    let mut next = current.clone();
    if let Some(Value::Object(switches)) = next.get_mut("servicesSwitch") {
        switches.insert("rtsp".into(), on);
    }
    Ok(Some(next))
}

/// The PUT reply says it worked (`statusCode == 1`, number or numeric string).
pub(crate) fn put_accepted(reply: &Value) -> bool {
    match reply.get("statusCode") {
        Some(Value::Number(n)) => n.as_u64() == Some(1) || n.as_f64() == Some(1.0),
        Some(Value::String(s)) => s.trim().parse::<u64>() == Ok(1),
        _ => false,
    }
}

#[cfg(test)]
// The mock camera is shared with the setup job's tests.
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::net::TcpListener;

    pub(crate) const PASSWORD: &str = "Zebra-Quartz-9172!";
    const USERNAME: &str = "admin";

    fn limits() -> Limits {
        Limits {
            connect: Duration::from_secs(3),
            reply: Duration::from_secs(5),
        }
    }

    fn short_limits() -> Limits {
        Limits {
            connect: Duration::from_millis(500),
            reply: Duration::from_millis(300),
        }
    }

    fn credentials(username: &str) -> Credentials {
        Credentials {
            username: username.into(),
            password: PASSWORD.into(),
            allow_password_text: false,
        }
    }

    fn assert_no_secrets(text: &str) {
        assert!(!text.contains(PASSWORD), "{text}");
    }

    // -- frames --------------------------------------------------------------

    #[test]
    fn frame_headers_are_big_endian_with_the_total_length() {
        let out = frame(0x5a00_0000, 0x0102_0304, 0x0001_0000, &[0xaa, 0xbb]).unwrap();
        assert_eq!(
            out,
            [0, 0, 0, 18, 0x5a, 0, 0, 0, 1, 2, 3, 4, 0, 1, 0, 0, 0xaa, 0xbb]
        );
        assert!(frame(1, 0, 1, &vec![0; MAX_REQUEST]).is_err());
    }

    #[test]
    fn the_login_prefix_and_username_are_byte_exact() {
        let client = Ipv4Addr::new(192, 168, 1, 10);
        assert_eq!(
            login_prefix(client),
            [0x05, 0x01, 0x3d, 0x4b, 0, 0, 0, 1, 10, 1, 168, 192, 0, 0, 0, 0, 0, 0, 0x6f, 0]
        );
        let field = username_field("admin").unwrap();
        assert_eq!(field.len(), 48);
        assert_eq!(&field[..5], b"admin");
        assert!(field[5..].iter().all(|&b| b == 0));
        assert!(username_field(&"a".repeat(47)).is_ok());
        assert!(matches!(
            username_field(&"a".repeat(48)),
            Err(SetupError::Unsupported(_))
        ));
        assert!(username_field("ad\0min").is_err());

        let der = [0x30u8; 140];
        let body = hello_body(client, &field, &der);
        assert_eq!(body.len(), 20 + 48 + 140);
        let whole = frame(LOGIN_FAMILY, 0, LOGIN_COMMAND, &body).unwrap();
        assert_eq!(
            &whole[..16],
            &[0, 0, 0, 224, 0x5a, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]
        );

        let answer = answer_body(client, &[1; 16], &[2; 16]);
        assert_eq!(answer.len(), 20 + 32 + 16);
        assert_eq!(&answer[..20], &login_prefix(client));
        assert_eq!(&answer[20..36], &[1; 16]);
        assert_eq!(&answer[36..52], &[0; 16]);
        assert_eq!(&answer[52..], &[2; 16]);
    }

    #[test]
    fn the_stdxml_tail_carries_lengths_and_the_payload() {
        let tail = stdxml_tail(SERVICES_SWITCH_GET, None).unwrap();
        let line = SERVICES_SWITCH_GET.as_bytes();
        assert_eq!(&tail[..8], &[0; 8]);
        assert_eq!(&tail[8..12], &(12 + line.len() as u32).to_be_bytes());
        assert_eq!(&tail[12..16], &(line.len() as u32).to_be_bytes());
        assert_eq!(&tail[16..20], &[0; 4]);
        assert_eq!(&tail[20..], line);

        let body = json!({"servicesSwitch": {"rtsp": 1}});
        let tail = stdxml_tail(SERVICES_SWITCH_PUT, Some(&body)).unwrap();
        let json_bytes = serde_json::to_vec(&body).unwrap();
        let payload = [SERVICES_SWITCH_PUT.as_bytes(), &json_bytes].concat();
        assert_eq!(&tail[8..12], &(12 + payload.len() as u32).to_be_bytes());
        assert_eq!(
            &tail[12..16],
            &(SERVICES_SWITCH_PUT.len() as u32).to_be_bytes()
        );
        assert_eq!(&tail[20..], &payload[..]);

        let session = test_session();
        let body = control_body(&session, &[9, 9]);
        assert_eq!(
            body,
            [
                &reversed(session.client)[..],
                &session.session_id,
                &[0; 8],
                &[9, 9]
            ]
            .concat()
        );
    }

    #[test]
    fn the_first_json_object_is_found_in_a_reply() {
        let body = b"\x00\x01binary{\"a\":{\"b\":1}} trailing {\"c\":2}";
        assert_eq!(first_json(body), Some(json!({"a": {"b": 1}})));
        assert_eq!(first_json(b"no json here"), None);
        assert_eq!(first_json(b"{\"unterminated\": "), None);
        assert_eq!(first_json(b""), None);
    }

    #[test]
    fn serials_are_printable_ascii_up_to_the_first_nul() {
        assert_eq!(sanitize_serial(b"C1234567\0junk"), "C1234567");
        assert_eq!(sanitize_serial(b"A\x1b[31mB\xff\n"), "A[31mB");
        assert_eq!(sanitize_serial(b""), "");
    }

    // -- auth word -------------------------------------------------------------

    #[test]
    fn the_auth_word_wraps_and_folds_little_endian_words() {
        // auth_seed + 2·command wraps around.
        let block = auth_block(0xffff_ffff, 0x8000_0001);
        assert_eq!(block, [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let block = auth_block(0x0102_0304, 0);
        assert_eq!(&block[..4], &[4, 3, 2, 1]);
        // XOR of the four little-endian words.
        let block = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0x80];
        assert_eq!(fold_words(&block), 0x8001_0101);
        // The session id is added (wrapping) last.
        let key = [7u8; 16];
        let base = auth_word(&key, 5, 0, STDXML_COMMAND).unwrap();
        assert_eq!(
            auth_word(&key, 5, 0xffff_ffff, STDXML_COMMAND).unwrap(),
            base.wrapping_sub(1)
        );
        let encrypted = crypto::aes128_encrypt(&key, &auth_block(5, STDXML_COMMAND), 4).unwrap();
        assert_eq!(base, fold_words(&encrypted));
    }

    #[test]
    fn the_auth_word_matches_a_known_answer() {
        let key: [u8; 16] = std::array::from_fn(|i| i as u8);
        let word = auth_word(&key, 0x1234_5678, 0xdead_beef, STDXML_COMMAND).unwrap();
        assert_eq!(word, KNOWN_AUTH_WORD, "{word:#010x}");
    }

    /// Computed with an independent AES model reduced to 4 rounds.
    const KNOWN_AUTH_WORD: u32 = 0x757d_d5d5;

    // -- the mock camera ---------------------------------------------------------

    fn test_session() -> Session {
        Session {
            auth_seed: 0x0a0b_0c0d,
            session_id: [0x11, 0x22, 0x33, 0x44],
            aes_key: *b"0123456789abcdef",
            client: Ipv4Addr::LOCALHOST,
            serial: "C12345678".into(),
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum Answer {
        Accept,
        Refuse,
        CloseAfterPassword,
        GarbageAfterPassword,
    }

    pub(crate) struct Camera {
        username: String,
        password: String,
        /// With trailing NULs, longer than the AES key.
        challenge: Vec<u8>,
        seed: [u8; 64],
        auth_seed: u32,
        session_id: [u8; 4],
        serial: &'static str,
        answer: Answer,
        pub(crate) switches: Mutex<Value>,
        pub(crate) puts: Mutex<Vec<Value>>,
        hellos: AtomicUsize,
        pub(crate) password_frames: AtomicUsize,
        good_macs: AtomicUsize,
        control_ok: AtomicUsize,
        control_bad: AtomicUsize,
    }

    impl Camera {
        pub(crate) fn new(answer: Answer) -> Arc<Self> {
            Arc::new(Self {
                username: USERNAME.into(),
                password: PASSWORD.into(),
                challenge: b"K3y-0f-16-bytes!tail\0\0\0".to_vec(),
                seed: std::array::from_fn(|i| (i as u8).wrapping_mul(37)),
                auth_seed: 0x5eed_0001,
                session_id: [0x00, 0x00, 0x7a, 0x01],
                serial: "C98765432",
                answer,
                switches: Mutex::new(json!({
                    "servicesSwitch": {
                        "hiksdk": 1,
                        "web": 1,
                        "rtsp": 0,
                        "upnp": 0,
                        "futureSwitch": {"a": [1, 2]}
                    }
                })),
                puts: Mutex::new(Vec::new()),
                hellos: AtomicUsize::new(0),
                password_frames: AtomicUsize::new(0),
                good_macs: AtomicUsize::new(0),
                control_ok: AtomicUsize::new(0),
                control_bad: AtomicUsize::new(0),
            })
        }

        fn hmac_key(&self) -> Vec<u8> {
            let mut key = self.challenge.clone();
            while key.last() == Some(&0) {
                key.pop();
            }
            key
        }

        fn aes_key(&self) -> [u8; 16] {
            self.challenge[..16].try_into().unwrap()
        }
    }

    pub(crate) async fn serve(camera: Arc<Camera>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let camera = camera.clone();
                tokio::spawn(async move {
                    let _ = handle(stream, camera).await;
                });
            }
        });
        addr
    }

    async fn mock_read_frame(stream: &mut TcpStream) -> Option<([u32; 4], Vec<u8>)> {
        let mut head = [0u8; 16];
        stream.read_exact(&mut head).await.ok()?;
        let words: [u32; 4] =
            std::array::from_fn(|i| u32::from_be_bytes(head[i * 4..i * 4 + 4].try_into().unwrap()));
        let mut body = vec![0u8; words[0] as usize - 16];
        stream.read_exact(&mut body).await.ok()?;
        Some((words, body))
    }

    fn mock_frame(words: [u32; 3], body: &[u8]) -> Vec<u8> {
        let mut out = ((16 + body.len()) as u32).to_be_bytes().to_vec();
        for word in words {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(body);
        out
    }

    fn mac(key: &[u8], message: &[u8]) -> Vec<u8> {
        let mut mac = <HmacMd5 as Mac>::new_from_slice(key).unwrap();
        mac.update(message);
        mac.finalize().into_bytes().to_vec()
    }

    async fn handle(mut stream: TcpStream, camera: Arc<Camera>) -> Option<()> {
        let IpAddr::V4(peer) = stream.peer_addr().ok()?.ip() else {
            return None;
        };
        let (words, body) = mock_read_frame(&mut stream).await?;
        match words[1] {
            LOGIN_FAMILY => mock_login(stream, camera, peer, words, body).await,
            CONTROL_FAMILY => mock_control(stream, camera, peer, words, body).await,
            _ => None,
        }
    }

    async fn mock_login(
        mut stream: TcpStream,
        camera: Arc<Camera>,
        peer: Ipv4Addr,
        words: [u32; 4],
        body: Vec<u8>,
    ) -> Option<()> {
        camera.hellos.fetch_add(1, Ordering::SeqCst);
        let mut prefix = vec![0x05, 0x01, 0x3d, 0x4b, 0, 0, 0, 1];
        prefix.extend(peer.octets().iter().rev());
        prefix.extend([0, 0, 0, 0, 0, 0, 0x6f, 0]);
        assert_eq!(words[2..], [0, LOGIN_COMMAND]);
        assert_eq!(body.len(), 20 + 48 + 140);
        assert_eq!(body[..20], prefix[..]);
        let name = &body[20..68];
        assert_eq!(&name[..camera.username.len()], camera.username.as_bytes());
        assert!(name[camera.username.len()..].iter().all(|&b| b == 0));
        let der = &body[68..];
        let (_, e) = crypto::parse_public_key_der(der).unwrap();
        assert_eq!(e, 65_537);
        let ciphertext = crypto::encrypt_to_public_key_der(der, &camera.challenge).unwrap();
        let reply = [&ciphertext[..], &camera.seed].concat();
        stream
            .write_all(&mock_frame([LOGIN_FAMILY, 0, LOGIN_COMMAND], &reply))
            .await
            .ok()?;

        let (words, body) = mock_read_frame(&mut stream).await?;
        camera.password_frames.fetch_add(1, Ordering::SeqCst);
        assert_eq!(words[1..], [LOGIN_FAMILY, 0, LOGIN_COMMAND]);
        let key = camera.hmac_key();
        let user_mac = mac(&key, camera.username.as_bytes());
        let hex: String = Sha256::digest(
            [
                camera.username.as_bytes(),
                &camera.seed,
                camera.password.as_bytes(),
            ]
            .concat(),
        )
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
        let password_mac = mac(&key, hex.as_bytes());
        let expected = [&prefix[..], &user_mac, &[0; 16], &password_mac].concat();
        let good = body == expected;
        if good {
            camera.good_macs.fetch_add(1, Ordering::SeqCst);
        }
        match camera.answer {
            Answer::CloseAfterPassword => return None,
            Answer::GarbageAfterPassword => {
                stream.write_all(b"\x00\x00\x00\x12garbage!!").await.ok()?;
                return None;
            }
            Answer::Accept | Answer::Refuse => {}
        }
        let session_id = if good && camera.answer == Answer::Accept {
            camera.session_id
        } else {
            [0; 4]
        };
        let mut serial = camera.serial.as_bytes().to_vec();
        serial.resize(44, 0);
        let reply = [&session_id[..], &serial].concat();
        stream
            .write_all(&mock_frame([camera.auth_seed, 0, LOGIN_COMMAND], &reply))
            .await
            .ok()?;
        Some(())
    }

    fn expected_auth_word(camera: &Camera, command: u32) -> u32 {
        let mut block = [0u8; 16];
        block[..4].copy_from_slice(
            &camera
                .auth_seed
                .wrapping_add(command.wrapping_mul(2))
                .to_le_bytes(),
        );
        let out = crypto::aes128_encrypt(&camera.aes_key(), &block, 4).unwrap();
        let folded = out
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .fold(0, |a, w| a ^ w);
        folded.wrapping_add(u32::from_be_bytes(camera.session_id))
    }

    async fn mock_control(
        mut stream: TcpStream,
        camera: Arc<Camera>,
        peer: Ipv4Addr,
        words: [u32; 4],
        body: Vec<u8>,
    ) -> Option<()> {
        let mut ok = words[3] == STDXML_COMMAND
            && words[2] == expected_auth_word(&camera, words[3])
            && body[..4] == peer.octets().iter().rev().copied().collect::<Vec<_>>()[..]
            && body[4..8] == camera.session_id
            && body[8..24] == [0; 16]
            && body[32..36] == [0; 4];
        let total = u32::from_be_bytes(body[24..28].try_into().unwrap()) as usize;
        let request_len = u32::from_be_bytes(body[28..32].try_into().unwrap()) as usize;
        let payload = &body[36..];
        ok &= total == 12 + payload.len();
        let (line, json_body) = payload.split_at(request_len);
        let reply = if !ok {
            camera.control_bad.fetch_add(1, Ordering::SeqCst);
            json!({"statusCode": 4, "statusString": "Invalid Operation"})
        } else if line == SERVICES_SWITCH_GET.as_bytes() && json_body.is_empty() {
            camera.control_ok.fetch_add(1, Ordering::SeqCst);
            camera.switches.lock().unwrap().clone()
        } else if line == SERVICES_SWITCH_PUT.as_bytes() {
            camera.control_ok.fetch_add(1, Ordering::SeqCst);
            let value: Value = serde_json::from_slice(json_body).unwrap();
            camera.puts.lock().unwrap().push(value.clone());
            *camera.switches.lock().unwrap() = value;
            json!({"statusCode": 1, "statusString": "OK", "subStatusCode": "ok"})
        } else {
            camera.control_bad.fetch_add(1, Ordering::SeqCst);
            json!({"statusCode": 4})
        };
        let mut out = vec![0x01, 0x02, 0x00, 0x00, 0x7a];
        out.extend_from_slice(&serde_json::to_vec(&reply).unwrap());
        out.push(0);
        stream
            .write_all(&mock_frame([CONTROL_FAMILY, 0, STDXML_COMMAND], &out))
            .await
            .ok()?;
        Some(())
    }

    // -- login -----------------------------------------------------------------

    #[tokio::test]
    async fn login_answers_the_challenge_and_returns_a_session() {
        let camera = Camera::new(Answer::Accept);
        let addr = serve(camera.clone()).await;
        let budget = AuthBudget::new(2, None);
        let session = login(addr, &credentials(USERNAME), &budget, limits())
            .await
            .unwrap();
        assert_eq!(camera.good_macs.load(Ordering::SeqCst), 1);
        assert_eq!(session.serial(), "C98765432");
        assert_eq!(session.auth_seed, camera.auth_seed);
        assert_eq!(session.session_id, camera.session_id);
        assert_eq!(&session.aes_key, b"K3y-0f-16-bytes!");
        assert_eq!(session.client, Ipv4Addr::LOCALHOST);
        assert_eq!(budget.tally().sent(), 0);
        assert!(budget.is_accepted(Service::Setup));
        let shown = format!("{session:?}");
        assert_no_secrets(&shown);
        assert!(!shown.contains("K3y"), "{shown}");
        assert!(
            !shown.contains(&format!("{:?}", camera.session_id)),
            "{shown}"
        );
        assert!(!shown.contains(&camera.auth_seed.to_string()), "{shown}");
    }

    #[tokio::test]
    async fn a_refused_login_is_counted_and_the_next_one_held_back() {
        let camera = Camera::new(Answer::Refuse);
        let addr = serve(camera.clone()).await;
        let budget = AuthBudget::new(2, None);
        let error = login(addr, &credentials(USERNAME), &budget, limits())
            .await
            .unwrap_err();
        assert_eq!(error, SetupError::Refused);
        assert_no_secrets(&format!("{error:?} {error}"));
        let tally = budget.tally();
        assert_eq!((tally.sent(), tally.refused()), (1, 1));
        assert_eq!(tally.setup_refused, 1);
        assert!(!budget.is_accepted(Service::Setup));

        // One ONVIF refusal plus one at the local sign-in: a 2-try budget is
        // spent, and the next login sends no password frame.
        let camera = Camera::new(Answer::Refuse);
        let addr = serve(camera.clone()).await;
        let budget = AuthBudget::new(2, None);
        let onvif = budget.spend(Service::Onvif, 1).unwrap();
        budget.refused(onvif);
        let first = login(addr, &credentials(USERNAME), &budget, limits()).await;
        assert_eq!(first.unwrap_err(), SetupError::Refused);
        let second = login(addr, &credentials(USERNAME), &budget, limits()).await;
        assert_eq!(second.unwrap_err(), SetupError::HeldBack);
        assert_eq!(camera.password_frames.load(Ordering::SeqCst), 1);
        let tally = budget.tally();
        assert_eq!((tally.sent(), tally.refused()), (2, 2));
        assert!(tally.held_back);
    }

    #[tokio::test]
    async fn a_spent_budget_sends_no_password_frame() {
        let camera = Camera::new(Answer::Accept);
        let addr = serve(camera.clone()).await;
        let budget = AuthBudget::new(2, None);
        for _ in 0..2 {
            let spend = budget.spend(Service::Onvif, 2).unwrap();
            budget.refused(spend);
        }
        let error = login(addr, &credentials(USERNAME), &budget, limits())
            .await
            .unwrap_err();
        assert_eq!(error, SetupError::HeldBack);
        // Give the mock a moment to see anything that might have been sent.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(camera.password_frames.load(Ordering::SeqCst), 0);
        assert_eq!(budget.tally().sent(), 2);
        assert!(budget.tally().held_back);
    }

    #[tokio::test]
    async fn no_answer_after_the_password_is_counted_but_not_refused() {
        for answer in [Answer::CloseAfterPassword, Answer::GarbageAfterPassword] {
            let camera = Camera::new(answer);
            let addr = serve(camera.clone()).await;
            let budget = AuthBudget::new(2, None);
            let error = login(addr, &credentials(USERNAME), &budget, short_limits())
                .await
                .unwrap_err();
            assert!(
                matches!(error, SetupError::NoClearAnswer(_)),
                "{answer:?}: {error:?}"
            );
            assert_no_secrets(&format!("{error:?} {error}"));
            assert_eq!(camera.password_frames.load(Ordering::SeqCst), 1);
            let tally = budget.tally();
            assert_eq!((tally.sent(), tally.refused()), (1, 0), "{answer:?}");
            assert!(!budget.is_accepted(Service::Setup));
        }
    }

    #[tokio::test]
    async fn a_wrong_password_gives_wrong_macs() {
        let camera = Camera::new(Answer::Accept);
        let addr = serve(camera.clone()).await;
        let budget = AuthBudget::new(2, None);
        let mut wrong = credentials(USERNAME);
        wrong.password = "not-the-password".into();
        let error = login(addr, &wrong, &budget, limits()).await.unwrap_err();
        assert_eq!(error, SetupError::Refused);
        assert_eq!(camera.good_macs.load(Ordering::SeqCst), 0);
        assert_eq!(camera.password_frames.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_too_long_username_sends_nothing() {
        let camera = Camera::new(Answer::Accept);
        let addr = serve(camera.clone()).await;
        let budget = AuthBudget::new(2, None);
        let error = login(addr, &credentials(&"u".repeat(48)), &budget, limits())
            .await
            .unwrap_err();
        assert!(matches!(error, SetupError::Unsupported(_)), "{error:?}");
        assert_eq!(camera.hellos.load(Ordering::SeqCst), 0);
        assert_eq!(budget.tally().sent(), 0);
    }

    /// Accepts one connection, reads what the client sends first, answers
    /// `reply`, then hangs up (or keeps the connection open, silent).
    async fn one_shot(reply: Vec<u8>, hang: bool) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(&reply).await;
            if hang {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        addr
    }

    #[tokio::test]
    async fn garbage_before_the_password_counts_nothing() {
        let truncated = {
            let mut frame = mock_frame([LOGIN_FAMILY, 0, LOGIN_COMMAND], &[7; 192]);
            frame.truncate(50);
            frame
        };
        let cases: Vec<(&str, Vec<u8>, bool)> = vec![
            (
                "oversized",
                [&0x7fff_ffffu32.to_be_bytes()[..], &[0; 12]].concat(),
                true,
            ),
            (
                "shorter than a header",
                [&8u32.to_be_bytes()[..], &[0; 12]].concat(),
                true,
            ),
            ("truncated", truncated, false),
            ("http", b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec(), false),
            (
                "short body",
                mock_frame([LOGIN_FAMILY, 0, LOGIN_COMMAND], &[7; 100]),
                true,
            ),
            ("nothing", Vec::new(), false),
            ("silent", Vec::new(), true),
        ];
        for (name, reply, hang) in cases {
            let addr = one_shot(reply, hang).await;
            let budget = AuthBudget::new(2, None);
            let started = Instant::now();
            let error = login(addr, &credentials(USERNAME), &budget, short_limits())
                .await
                .unwrap_err();
            assert!(
                matches!(error, SetupError::NotThisBrand(_)),
                "{name}: {error:?}"
            );
            assert!(started.elapsed() < Duration::from_secs(10), "{name}");
            assert_no_secrets(&format!("{error:?}"));
            assert_eq!(budget.tally().sent(), 0, "{name}");
            assert!(!budget.tally().held_back, "{name}");
        }

        // A well-formed frame whose ciphertext does not decrypt.
        let reply = mock_frame([LOGIN_FAMILY, 0, LOGIN_COMMAND], &[0xff; 192]);
        let addr = one_shot(reply, true).await;
        let budget = AuthBudget::new(2, None);
        let error = login(addr, &credentials(USERNAME), &budget, short_limits())
            .await
            .unwrap_err();
        assert!(matches!(error, SetupError::Invalid(_)), "{error:?}");
        assert_eq!(budget.tally().sent(), 0);
    }

    #[tokio::test]
    async fn a_closed_port_is_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let budget = AuthBudget::new(2, None);
        let error = login(addr, &credentials(USERNAME), &budget, short_limits())
            .await
            .unwrap_err();
        assert!(matches!(error, SetupError::Unreachable(_)), "{error:?}");
        assert_eq!(budget.tally().sent(), 0);
        let error = services_switch(addr, &test_session(), short_limits())
            .await
            .unwrap_err();
        assert!(matches!(error, SetupError::Unreachable(_)), "{error:?}");
    }

    #[test]
    fn the_futures_can_be_sent_between_threads() {
        fn assert_send<T: Send>(_: &T) {}
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, PORT));
        let budget = AuthBudget::new(2, None);
        let creds = credentials(USERNAME);
        let session = test_session();
        let body = json!({});
        assert_send(&login(addr, &creds, &budget, limits()));
        assert_send(&services_switch(addr, &session, limits()));
        assert_send(&set_services_switch(addr, &session, &body, limits()));
    }

    #[tokio::test]
    async fn a_silent_port_times_out_within_the_limits() {
        let addr = one_shot(Vec::new(), true).await;
        let limits = short_limits();
        let started = Instant::now();
        let error = services_switch(addr, &test_session(), limits)
            .await
            .unwrap_err();
        let took = started.elapsed();
        assert!(matches!(error, SetupError::Unreachable(_)), "{error:?}");
        assert!(took >= limits.reply, "{took:?}");
        assert!(took < limits.reply * 2 + limits.connect, "{took:?}");
    }

    // -- servicesSwitch --------------------------------------------------------

    #[tokio::test]
    async fn rtsp_is_switched_on_and_nothing_else_changes() {
        let camera = Camera::new(Answer::Accept);
        let addr = serve(camera.clone()).await;
        let budget = AuthBudget::new(2, None);
        let session = login(addr, &credentials(USERNAME), &budget, limits())
            .await
            .unwrap();
        let current = services_switch(addr, &session, limits()).await.unwrap();
        assert!(!rtsp_is_on(&current));
        let next = with_rtsp_on(&current).unwrap().expect("a change");
        let reply = set_services_switch(addr, &session, &next, limits())
            .await
            .unwrap();
        assert!(put_accepted(&reply), "{reply}");
        let puts = camera.puts.lock().unwrap().clone();
        assert_eq!(
            puts,
            vec![json!({
                "servicesSwitch": {
                    "hiksdk": 1,
                    "web": 1,
                    "rtsp": 1,
                    "upnp": 0,
                    "futureSwitch": {"a": [1, 2]}
                }
            })]
        );
        let again = services_switch(addr, &session, limits()).await.unwrap();
        assert!(rtsp_is_on(&again));
        assert_eq!(with_rtsp_on(&again).unwrap(), None);
        assert_eq!(camera.control_ok.load(Ordering::SeqCst), 3);
        assert_eq!(camera.control_bad.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_wrong_auth_word_is_noticed_by_the_camera() {
        let camera = Camera::new(Answer::Accept);
        let addr = serve(camera.clone()).await;
        let mut session = test_session();
        session.session_id = camera.session_id;
        session.auth_seed = camera.auth_seed.wrapping_add(1);
        session.aes_key = camera.aes_key();
        let reply = services_switch(addr, &session, limits()).await.unwrap();
        assert_eq!(camera.control_bad.load(Ordering::SeqCst), 1);
        assert!(matches!(
            with_rtsp_on(&reply),
            Err(SetupError::Unsupported(_))
        ));
    }

    #[tokio::test]
    async fn garbage_control_replies_are_errors() {
        let cases: Vec<(&str, Vec<u8>, bool)> = vec![
            (
                "no json",
                mock_frame([CONTROL_FAMILY, 0, STDXML_COMMAND], b"\x00\x01 none"),
                true,
            ),
            (
                "cut json",
                mock_frame(
                    [CONTROL_FAMILY, 0, STDXML_COMMAND],
                    b"{\"servicesSwitch\": {",
                ),
                true,
            ),
            (
                "oversized",
                [&0x0010_0000u32.to_be_bytes()[..], &[0; 12]].concat(),
                true,
            ),
            (
                "shorter than a header",
                [&3u32.to_be_bytes()[..], &[0; 12]].concat(),
                true,
            ),
        ];
        for (name, reply, hang) in cases {
            let addr = one_shot(reply, hang).await;
            let error = services_switch(addr, &test_session(), short_limits())
                .await
                .unwrap_err();
            assert!(matches!(error, SetupError::Invalid(_)), "{name}: {error:?}");
        }
        let addr = one_shot(Vec::new(), false).await;
        let error = services_switch(addr, &test_session(), short_limits())
            .await
            .unwrap_err();
        assert!(matches!(error, SetupError::Unreachable(_)), "{error:?}");
    }

    #[test]
    fn rtsp_on_keeps_every_other_switch_and_its_type() {
        let current = json!({"servicesSwitch": {"rtsp": false, "upnp": false, "x": "y"}});
        assert_eq!(
            with_rtsp_on(&current).unwrap(),
            Some(json!({"servicesSwitch": {"rtsp": true, "upnp": false, "x": "y"}}))
        );
        let current = json!({"servicesSwitch": {"rtsp": "0", "upnp": "0"}});
        assert_eq!(
            with_rtsp_on(&current).unwrap(),
            Some(json!({"servicesSwitch": {"rtsp": "1", "upnp": "0"}}))
        );
        let current = json!({"servicesSwitch": {"upnp": 1}});
        assert_eq!(
            with_rtsp_on(&current).unwrap(),
            Some(json!({"servicesSwitch": {"rtsp": 1, "upnp": 1}}))
        );
        for on in [json!(1), json!(true), json!("1")] {
            let current = json!({"servicesSwitch": {"rtsp": on, "upnp": 0}});
            assert!(rtsp_is_on(&current));
            assert_eq!(with_rtsp_on(&current).unwrap(), None);
        }
        for off in [json!(0), json!(false), json!("0"), json!(null), json!(2)] {
            assert!(!rtsp_is_on(&json!({"servicesSwitch": {"rtsp": off}})));
        }
        for unsupported in [
            json!({}),
            json!({"servicesSwitch": 1}),
            json!([1]),
            json!(null),
        ] {
            assert!(matches!(
                with_rtsp_on(&unsupported),
                Err(SetupError::Unsupported(_))
            ));
            assert!(!rtsp_is_on(&unsupported));
        }
    }

    #[test]
    fn put_accepted_reads_the_status_code() {
        assert!(put_accepted(
            &json!({"statusCode": 1, "statusString": "OK"})
        ));
        assert!(put_accepted(&json!({"statusCode": "1"})));
        assert!(put_accepted(&json!({"statusCode": 1.0})));
        assert!(!put_accepted(&json!({"statusCode": 4})));
        assert!(!put_accepted(&json!({"statusCode": "4"})));
        assert!(!put_accepted(&json!({"statusCode": "ok"})));
        assert!(!put_accepted(&json!({"statusString": "OK"})));
        assert!(!put_accepted(&json!(1)));
    }
}
