//! Hikvision's web interface for a camera without a password.
//!
//! `GET /SDK/activateStatus` says whether it has one. `POST
//! /ISAPI/Security/challenge` takes a throwaway RSA-1024 public key (base64
//! of the modulus in lower-case hex) and answers with a random AES-128 key
//! as 32 hex characters, encrypted to it (PKCS#1 v1.5, base64 of hex). `PUT
//! /ISAPI/System/activate` takes the password: AES-128-ECB over the first 16
//! of those characters and the password padded with zeros, as base64 of
//! lower-case hex. None of them asks for a sign-in.

use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use zeroize::Zeroizing;

use super::{shown, Reason, Seen, Sent};
use crate::discovery::sadp;
use crate::discovery::setup::crypto::{aes128_encrypt, RsaKey, AES_BLOCK, MODULUS_BYTES};

/// Largest answer read.
const MAX_BODY: usize = 64 * 1024;
/// What comes before the modulus in the DER of an RSA-1024 public key.
const DER_PREFIX: [u8; 7] = [0x30, 0x81, 0x89, 0x02, 0x81, 0x81, 0x00];
/// The full rounds of AES-128.
const ROUNDS: u8 = 10;

pub(super) fn question() -> Vec<u8> {
    sadp::inquiry(&sadp::new_uuid()).into_bytes()
}

pub(super) fn read(bytes: &[u8]) -> Option<(Ipv4Addr, Seen)> {
    let device = sadp::parse_reply(bytes)?;
    Some((
        device.address?,
        Seen {
            mac: device.mac,
            set: device.activated,
            http_port: device.http_port,
            shared: false,
        },
    ))
}

/// The text of the first element named `name`, whatever its namespace.
pub(super) fn element(body: &str, name: &str) -> Option<String> {
    let document = roxmltree::Document::parse(body.trim_start_matches('\u{feff}')).ok()?;
    let found = document
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == name)?;
    Some(found.text().unwrap_or_default().trim().to_owned())
}

/// The name of the outermost element.
pub(super) fn root(body: &str) -> Option<String> {
    let document = roxmltree::Document::parse(body.trim_start_matches('\u{feff}')).ok()?;
    Some(document.root_element().tag_name().name().to_owned())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(super) fn unhex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// `<PublicKey>` with the key's modulus.
fn public_key(key: &RsaKey) -> Option<String> {
    let der = key.public_key_der();
    let modulus = der.strip_prefix(&DER_PREFIX)?.get(..MODULUS_BYTES)?;
    Some(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><PublicKey><key>{}</key></PublicKey>"#,
        STANDARD.encode(hex(modulus))
    ))
}

/// The password as the camera takes it; `random` is the 32 characters of its
/// challenge.
pub(super) fn encrypted(random: &str, password: &str) -> Option<String> {
    // Some firmware puts more in front: the last 32 characters count.
    let random = random.get(random.len().checked_sub(2 * AES_BLOCK)?..)?;
    let key = Zeroizing::new(<[u8; AES_BLOCK]>::try_from(unhex(random)?).ok()?);
    let check: [u8; AES_BLOCK] = random.as_bytes().get(..AES_BLOCK)?.try_into().ok()?;
    blocks(&key, &check, password).map(|b| STANDARD.encode(hex(&b)))
}

/// `check`, then the password padded with zeros, each a block of AES-128.
pub(super) fn blocks(
    key: &[u8; AES_BLOCK],
    check: &[u8; AES_BLOCK],
    password: &str,
) -> Option<Vec<u8>> {
    let mut padded = Zeroizing::new([0u8; AES_BLOCK]);
    padded
        .get_mut(..password.len())?
        .copy_from_slice(password.as_bytes());
    let mut out = aes128_encrypt(key, check, ROUNDS)?.to_vec();
    out.extend_from_slice(&aes128_encrypt(key, &padded, ROUNDS)?);
    Some(out)
}

/// One camera's web interface.
pub(super) struct Web {
    http: reqwest::Client,
    base: String,
}

impl Web {
    /// Where the camera says it has no password: its web port, else HTTPS.
    pub(super) async fn find(
        ip: Ipv4Addr,
        (plain, secure): (u16, u16),
        wait: Duration,
    ) -> Result<Self, Reason> {
        // Its certificate is its own; this client talks to nothing else.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(wait)
            .timeout(wait)
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true)
            .build()
            .map_err(|_| Reason::NoAnswer)?;
        for base in [
            format!("http://{ip}:{plain}"),
            format!("https://{ip}:{secure}"),
        ] {
            let web = Self {
                http: http.clone(),
                base,
            };
            let request = web.http.get(web.url("/SDK/activateStatus"));
            let Some((true, body)) = web.exchange(request).await else {
                continue;
            };
            match element(&body, "Activated").as_deref() {
                Some("false") => return Ok(web),
                Some("true") => return Err(Reason::AlreadySet),
                _ => {}
            }
        }
        Err(Reason::NoWebInterface)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Whether the status was a success, and the body. `None`: no answer.
    async fn exchange(&self, request: reqwest::RequestBuilder) -> Option<(bool, String)> {
        let mut response = request.send().await.ok()?;
        let good = response.status().is_success();
        let mut body = Vec::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            if body.len() + chunk.len() > MAX_BODY {
                break;
            }
            body.extend_from_slice(&chunk);
        }
        Some((good, String::from_utf8_lossy(&body).into_owned()))
    }

    /// The activation request for `password`: asks for a challenge, which
    /// changes nothing.
    pub(super) async fn request(&self, password: &str) -> Result<String, Reason> {
        let key = tokio::task::spawn_blocking(RsaKey::generate)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(Reason::OtherEncryption)?;
        let body = public_key(&key).ok_or(Reason::OtherEncryption)?;
        let request = self
            .http
            .post(self.url("/ISAPI/Security/challenge"))
            .header(reqwest::header::CONTENT_TYPE, "application/xml")
            .body(body);
        let (_, answer) = self.exchange(request).await.ok_or(Reason::NoAnswer)?;
        let random = element(&answer, "key")
            .and_then(|k| STANDARD.decode(k).ok())
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|h| unhex(&h))
            .and_then(|c| key.decrypt(&c).ok())
            .and_then(|plain| String::from_utf8(plain).ok())
            .map(Zeroizing::new)
            .ok_or(Reason::OtherEncryption)?;
        let password = encrypted(random.trim(), password).ok_or(Reason::OtherEncryption)?;
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><ActivateInfo><password>{password}</password></ActivateInfo>"#
        ))
    }

    /// Send it, once.
    pub(super) async fn send(&self, body: String, password: &str) -> Sent {
        let request = self
            .http
            .put(self.url("/ISAPI/System/activate"))
            .header(reqwest::header::CONTENT_TYPE, "application/xml")
            .body(body);
        let Some((good, answer)) = self.exchange(request).await else {
            return Sent::Unclear;
        };
        let code = element(&answer, "statusCode");
        match (good, code.as_deref()) {
            (_, Some("1")) | (true, None) => Sent::Accepted,
            // 7: done, the camera restarts.
            (true, Some("7")) => Sent::Accepted,
            (_, Some(_)) => {
                let words = element(&answer, "subStatusCode")
                    .filter(|w| !w.is_empty())
                    .or_else(|| element(&answer, "statusString"))
                    .unwrap_or_default();
                Sent::Refused(shown(&words, password))
            }
            (false, None) => Sent::Unclear,
        }
    }
}
