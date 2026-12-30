//! Hikvision's discovery protocol for a camera without a password, as its
//! SADP tool does it. Works without a web page (EZVIZ) and for a camera
//! whose address is on another network: requests go to the group, for one
//! MAC address.
//!
//! `exchangecode` carries a throwaway RSA-1024 public key (base64 DER); the
//! camera answers with 32 random bytes encrypted to it (PKCS#1 v1.5).
//! `activate` carries the password: AES-128-ECB, keyed with the first 16 of
//! those bytes, over the same 16 bytes and the password padded with zeros.
//! Checked against what SADP 3.1.3.2 sends:
//! `tests::the_password_is_encrypted_as_hikvisions_own_tool_does`.

use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use zeroize::Zeroizing;

use super::{hikvision, shown, Link, Reason, Sent};
use crate::discovery::sadp;
use crate::discovery::setup::crypto::{RsaKey, AES_BLOCK};

/// The password under the camera's random bytes.
pub(super) fn encrypted(random: &[u8], password: &str) -> Option<String> {
    let key: [u8; AES_BLOCK] = random.get(..AES_BLOCK)?.try_into().ok()?;
    let key = Zeroizing::new(key);
    hikvision::blocks(&key, &key, password).map(|b| STANDARD.encode(b))
}

fn probe(uuid: &str, mac: &str, types: &str, rest: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Probe><Uuid>{uuid}</Uuid><MAC>{}</MAC><Types>{types}</Types>{rest}</Probe>"#,
        sadp::wire_mac(mac)
    )
}

/// The camera's answer to one request: whether it is a yes, and its text.
struct Answer {
    good: bool,
    word: String,
    code: Option<String>,
}

/// The answer of `mac` to request `uuid`; anything else is `None`.
fn answer(bytes: &[u8], uuid: &str, mac: &str, types: &str) -> Option<Answer> {
    let text = std::str::from_utf8(bytes).ok()?;
    if hikvision::root(text)? != "ProbeMatch" {
        return None;
    }
    let field = |name: &str| hikvision::element(text, name);
    let same = field("Uuid")?.eq_ignore_ascii_case(uuid)
        && field("Types")?.eq_ignore_ascii_case(types)
        && field("MAC").is_none_or(|m| sadp::wire_mac(&m) == sadp::wire_mac(mac));
    let word = field("Result").unwrap_or_default();
    same.then(|| Answer {
        good: word.eq_ignore_ascii_case("success"),
        word,
        code: field("Code"),
    })
}

/// One camera that gave its random bytes.
pub(super) struct Device {
    link: Link,
    mac: String,
    random: Zeroizing<Vec<u8>>,
    wait: Duration,
}

impl Device {
    /// Ask the camera for its code; changes nothing on it.
    pub(super) async fn ask(link: Link, mac: &str, wait: Duration) -> Result<Self, Reason> {
        let key = tokio::task::spawn_blocking(RsaKey::generate)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(Reason::OtherEncryption)?;
        let public = format!("<Code>{}</Code>", STANDARD.encode(key.public_key_der()));
        let code = tokio::time::timeout(wait, async {
            loop {
                // A new request each time: only the answer to the last one
                // counts, for a camera may make a new code for each.
                let uuid = sadp::new_uuid();
                link.send(probe(&uuid, mac, "exchangecode", &public).as_bytes())
                    .await;
                let heard = link.hear(|b| answer(b, &uuid, mac, "exchangecode"));
                if let Ok(answer) = tokio::time::timeout(wait / 3, heard).await {
                    return answer;
                }
            }
        })
        .await
        .map_err(|_| Reason::NoAnswer)?;
        let random = code
            .code
            .filter(|_| code.good)
            .and_then(|c| STANDARD.decode(c).ok())
            .and_then(|c| key.decrypt(&c).ok())
            .map(Zeroizing::new)
            // Another length would be another rule.
            .filter(|r| r.len() == 2 * AES_BLOCK)
            .ok_or(Reason::OtherEncryption)?;
        Ok(Self {
            link,
            mac: mac.to_owned(),
            random,
            wait,
        })
    }

    pub(super) fn request(&self, password: &str) -> Result<String, Reason> {
        encrypted(&self.random, password).ok_or(Reason::OtherEncryption)
    }

    /// Send it, once.
    pub(super) async fn send(&self, password: &str) -> Sent {
        let uuid = sadp::new_uuid();
        let body = format!("<Password>{password}</Password>");
        self.link
            .send(probe(&uuid, &self.mac, "activate", &body).as_bytes())
            .await;
        let heard = self.link.hear(|b| answer(b, &uuid, &self.mac, "activate"));
        match tokio::time::timeout(self.wait, heard).await {
            Ok(answer) if answer.good => Sent::Accepted,
            Ok(answer) if !answer.word.is_empty() => Sent::Refused(shown(&answer.word, "\0")),
            _ => Sent::Unclear,
        }
    }
}
