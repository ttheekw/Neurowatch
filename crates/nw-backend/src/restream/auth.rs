//! The optional restreaming login: HTTP Basic and Digest (MD5, RFC 2617 /
//! RFC 7616, with or without `qop=auth`) checked against the stored HA1
//! ([`super::config::password_ha1`]); the plain password is never stored.
//!
//! Digest nonces are random, remembered for [`NONCE_LIFETIME`] and capped in
//! number; an answer to a forgotten or expired nonce that is otherwise right
//! gets a new challenge with `stale=true`, so the client answers again
//! without asking its user. Comparisons of secrets take the same time
//! whatever they hold. Nothing here logs.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use md5::{Digest as _, Md5};

use super::config::{password_ha1, RestreamAccess, REALM};

/// How long a Digest nonce is accepted after it was handed out.
pub const NONCE_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// Most nonces remembered at once; the oldest go first.
const MAX_NONCES: usize = 1024;
/// Longest `Authorization` value read.
const MAX_AUTHORIZATION: usize = 2048;

/// Whether a request may go ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    /// Answer 401 with [`Authenticator::challenge`]; `stale`: the answer was
    /// right for a nonce no longer valid.
    Challenge {
        stale: bool,
    },
}

/// Checks requests against one login; shared by every connection of a
/// server.
pub struct Authenticator {
    nonces: Mutex<HashMap<String, Instant>>,
    lifetime: Duration,
}

impl Default for Authenticator {
    fn default() -> Self {
        Self::new()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

fn md5_hex(text: &str) -> String {
    format!("{:x}", Md5::digest(text.as_bytes()))
}

/// Whether `a` and `b` are equal, in a time that depends only on their
/// lengths.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let longest = a.len().max(b.len());
    let mut differ = u8::from(a.len() != b.len());
    for at in 0..longest {
        let x = a.get(at).copied().unwrap_or(0);
        let y = b.get(at).copied().unwrap_or(0);
        differ |= x ^ y;
    }
    differ == 0
}

/// The text after `scheme ` (case-insensitive) at the start of `value`.
fn after_scheme<'a>(value: &'a str, scheme: &str) -> Option<&'a str> {
    let head = value.get(..scheme.len())?;
    let rest = value.get(scheme.len()..)?;
    (head.eq_ignore_ascii_case(scheme) && rest.starts_with([' ', '\t'])).then(|| rest.trim())
}

/// The `name=value` / `name="value"` pairs of a Digest answer (names lower
/// case). `None` for one that cannot be read.
fn digest_fields(text: &str) -> Option<HashMap<String, String>> {
    let mut fields = HashMap::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace() || *c == ',').is_some() {}
        if chars.peek().is_none() {
            return Some(fields);
        }
        let mut name = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && *c != ',' && !c.is_whitespace()) {
            name.push(c.to_ascii_lowercase());
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.next() != Some('=') || name.is_empty() {
            return None;
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let mut value = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => value.push(chars.next()?),
                    c => value.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != ',' && !c.is_whitespace()) {
                value.push(c);
            }
        }
        if fields.len() >= 16 {
            return None;
        }
        fields.insert(name, value);
    }
}

impl Authenticator {
    pub fn new() -> Self {
        Self {
            nonces: Mutex::new(HashMap::new()),
            lifetime: NONCE_LIFETIME,
        }
    }

    /// With nonces valid for `lifetime` (tests).
    #[cfg(test)]
    pub fn with_lifetime(lifetime: Duration) -> Self {
        Self {
            nonces: Mutex::new(HashMap::new()),
            lifetime,
        }
    }

    /// A new nonce, remembered.
    fn issue(&self) -> String {
        let mut bytes = [0u8; 16];
        if getrandom::getrandom(&mut bytes).is_err() {
            // No system randomness (never seen): still unique, from the
            // clock and a counter.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let digest = Md5::digest(format!("{now}:{count}").as_bytes());
            for (byte, from) in bytes.iter_mut().zip(digest.iter()) {
                *byte = *from;
            }
        }
        let nonce: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let now = Instant::now();
        let mut nonces = lock(&self.nonces);
        let lifetime = self.lifetime;
        nonces.retain(|_, issued| now.duration_since(*issued) < lifetime);
        while nonces.len() >= MAX_NONCES {
            let Some(oldest) = nonces
                .iter()
                .min_by_key(|(_, issued)| **issued)
                .map(|(nonce, _)| nonce.clone())
            else {
                break;
            };
            nonces.remove(&oldest);
        }
        nonces.insert(nonce.clone(), now);
        nonce
    }

    fn fresh(&self, nonce: &str) -> bool {
        lock(&self.nonces)
            .get(nonce)
            .is_some_and(|issued| issued.elapsed() < self.lifetime)
    }

    /// The `WWW-Authenticate` values of a 401: Digest (a new nonce) first,
    /// then Basic.
    pub fn challenge(&self, stale: bool) -> [String; 2] {
        let nonce = self.issue();
        let stale = if stale { ", stale=TRUE" } else { "" };
        [
            format!("Digest realm=\"{REALM}\", nonce=\"{nonce}\", algorithm=MD5{stale}"),
            format!("Basic realm=\"{REALM}\""),
        ]
    }

    /// Whether a request for `method` with `authorization` (its header, if
    /// any) may go ahead under `access`.
    pub fn check(
        &self,
        access: &RestreamAccess,
        method: &str,
        authorization: Option<&str>,
    ) -> Verdict {
        if !access.require_login {
            return Verdict::Allowed;
        }
        let denied = Verdict::Challenge { stale: false };
        let Some(value) = authorization
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= MAX_AUTHORIZATION)
        else {
            return denied;
        };
        if access.username.is_empty() || access.password_ha1.is_empty() {
            return denied;
        }
        if let Some(encoded) = after_scheme(value, "Basic") {
            return if self.basic_ok(access, encoded) {
                Verdict::Allowed
            } else {
                denied
            };
        }
        if let Some(rest) = after_scheme(value, "Digest") {
            return self.digest(access, method, rest);
        }
        denied
    }

    fn basic_ok(&self, access: &RestreamAccess, encoded: &str) -> bool {
        let Ok(decoded) = STANDARD.decode(encoded.trim()) else {
            return false;
        };
        let Ok(pair) = String::from_utf8(decoded) else {
            return false;
        };
        let Some((username, password)) = pair.split_once(':') else {
            return false;
        };
        let name_ok = constant_time_eq(username.as_bytes(), access.username.as_bytes());
        let ha1_ok = constant_time_eq(
            password_ha1(username, password).as_bytes(),
            access.password_ha1.as_bytes(),
        );
        name_ok & ha1_ok
    }

    fn digest(&self, access: &RestreamAccess, method: &str, text: &str) -> Verdict {
        let denied = Verdict::Challenge { stale: false };
        let Some(fields) = digest_fields(text) else {
            return denied;
        };
        let field = |name: &str| fields.get(name).map(String::as_str);
        let (Some(username), Some(realm), Some(nonce), Some(uri), Some(response)) = (
            field("username"),
            field("realm"),
            field("nonce"),
            field("uri"),
            field("response"),
        ) else {
            return denied;
        };
        if field("algorithm").is_some_and(|algorithm| !algorithm.eq_ignore_ascii_case("MD5"))
            || realm != REALM
        {
            return denied;
        }
        let ha2 = md5_hex(&format!("{method}:{uri}"));
        let ha1 = access.password_ha1.as_str();
        let expected = match field("qop") {
            None => md5_hex(&format!("{ha1}:{nonce}:{ha2}")),
            Some(qop) if qop.eq_ignore_ascii_case("auth") => {
                let (Some(nc), Some(cnonce)) = (field("nc"), field("cnonce")) else {
                    return denied;
                };
                md5_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"))
            }
            Some(_) => return denied,
        };
        let name_ok = constant_time_eq(username.as_bytes(), access.username.as_bytes());
        let response_ok = constant_time_eq(
            response.to_ascii_lowercase().as_bytes(),
            expected.as_bytes(),
        );
        if !(name_ok & response_ok) {
            return denied;
        }
        if self.fresh(nonce) {
            Verdict::Allowed
        } else {
            Verdict::Challenge { stale: true }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera_auth;
    use crate::discovery::onvif::Credentials;

    fn access(username: &str, password: &str) -> RestreamAccess {
        RestreamAccess {
            require_login: true,
            username: username.into(),
            password_ha1: password_ha1(username, password),
        }
    }

    fn nonce_of(challenge: &str) -> String {
        let fields = digest_fields(after_scheme(challenge, "Digest").unwrap()).unwrap();
        fields["nonce"].clone()
    }

    fn answer(auth: &Authenticator, user: &str, password: &str, method: &str) -> String {
        let [digest, _] = auth.challenge(false);
        camera_auth::digest_authorization(
            &digest,
            &Credentials {
                username: user.into(),
                password: password.into(),
                allow_password_text: false,
            },
            method,
            "rtsp://192.168.1.20:8554/views/smart",
        )
        .unwrap()
    }

    #[test]
    fn the_rfc_2617_example_response_is_accepted() {
        // RFC 2617 section 3.5, with the request method and uri of its
        // example and its realm in the stored HA1's place.
        let ha1 = md5_hex("Mufasa:testrealm@host.com:Circle Of Life");
        assert_eq!(ha1, "939e7578ed9e3c518a452acee763bce9");
        let nonce = "dcd98b7102dd2f0e8b11d0f600bfb0c093";
        let ha2 = md5_hex("GET:/dir/index.html");
        let response = md5_hex(&format!("{ha1}:{nonce}:00000001:0a4f113b:auth:{ha2}"));
        assert_eq!(response, "6629fae49393a05397450978507c4ef1");
        // The same formula through the verifier, in the NeuroWatch realm.
        let auth = Authenticator::new();
        let nonce = nonce_of(&auth.challenge(false)[0]);
        let access = access("Mufasa", "Circle Of Life");
        let ha2 = md5_hex("GET:/dir/index.html");
        let response = md5_hex(&format!(
            "{}:{nonce}:00000001:0a4f113b:auth:{ha2}",
            access.password_ha1
        ));
        let header = format!(
            "Digest username=\"Mufasa\", realm=\"NeuroWatch\", nonce=\"{nonce}\", \
             uri=\"/dir/index.html\", qop=auth, nc=00000001, cnonce=\"0a4f113b\", \
             response=\"{response}\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""
        );
        assert_eq!(auth.check(&access, "GET", Some(&header)), Verdict::Allowed);
    }

    #[test]
    fn a_digest_answer_from_the_camera_client_is_accepted_and_a_wrong_one_refused() {
        let auth = Authenticator::new();
        let access = access("tv", "s3cret");
        let right = answer(&auth, "tv", "s3cret", "DESCRIBE");
        assert_eq!(
            auth.check(&access, "DESCRIBE", Some(&right)),
            Verdict::Allowed
        );
        // The same answer for another method is not.
        assert_eq!(
            auth.check(&access, "SETUP", Some(&right)),
            Verdict::Challenge { stale: false }
        );
        let wrong = answer(&auth, "tv", "guess", "DESCRIBE");
        assert_eq!(
            auth.check(&access, "DESCRIBE", Some(&wrong)),
            Verdict::Challenge { stale: false }
        );
        let other_user = answer(&auth, "kitchen", "s3cret", "DESCRIBE");
        assert_eq!(
            auth.check(&access, "DESCRIBE", Some(&other_user)),
            Verdict::Challenge { stale: false }
        );
        assert_eq!(
            auth.check(&access, "DESCRIBE", None),
            Verdict::Challenge { stale: false }
        );
    }

    #[test]
    fn an_expired_or_unknown_nonce_is_stale() {
        let auth = Authenticator::with_lifetime(Duration::from_millis(30));
        let access = access("tv", "s3cret");
        let right = answer(&auth, "tv", "s3cret", "PLAY");
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            auth.check(&access, "PLAY", Some(&right)),
            Verdict::Challenge { stale: true }
        );
        // A nonce this server never gave.
        let other = Authenticator::new();
        let foreign = answer(&other, "tv", "s3cret", "PLAY");
        assert_eq!(
            Authenticator::new().check(&access, "PLAY", Some(&foreign)),
            Verdict::Challenge { stale: true }
        );
        let [digest, basic] = auth.challenge(true);
        assert!(digest.ends_with("stale=TRUE"), "{digest}");
        assert!(camera_auth::is_stale(&digest));
        assert_eq!(basic, "Basic realm=\"NeuroWatch\"");
    }

    #[test]
    fn basic_is_checked_against_the_stored_ha1() {
        let auth = Authenticator::new();
        let access = access("tv", "s3cret");
        let basic = |pair: &str| format!("Basic {}", STANDARD.encode(pair));
        assert_eq!(
            auth.check(&access, "DESCRIBE", Some(&basic("tv:s3cret"))),
            Verdict::Allowed
        );
        assert_eq!(
            auth.check(&access, "DESCRIBE", Some(&basic("tv:s3cret:x"))),
            Verdict::Challenge { stale: false }
        );
        for bad in ["tv:wrong", "TV:s3cret", "tv", ""] {
            assert_eq!(
                auth.check(&access, "DESCRIBE", Some(&basic(bad))),
                Verdict::Challenge { stale: false },
                "{bad}"
            );
        }
        assert_eq!(
            auth.check(&access, "DESCRIBE", Some("Basic !!!not-base64")),
            Verdict::Challenge { stale: false }
        );
    }

    #[test]
    fn with_the_login_off_everything_is_allowed() {
        let auth = Authenticator::new();
        let open = RestreamAccess::default();
        assert_eq!(auth.check(&open, "DESCRIBE", None), Verdict::Allowed);
        assert_eq!(
            auth.check(&open, "DESCRIBE", Some("Digest garbage")),
            Verdict::Allowed
        );
        // On, but nothing stored (refused by the settings check): nobody.
        let broken = RestreamAccess {
            require_login: true,
            ..RestreamAccess::default()
        };
        let basic = format!("Basic {}", STANDARD.encode(":"));
        assert_eq!(
            auth.check(&broken, "DESCRIBE", Some(&basic)),
            Verdict::Challenge { stale: false }
        );
    }

    #[test]
    fn headers_that_would_break_slicing_or_parsing_are_refused() {
        let auth = Authenticator::new();
        let access = access("tv", "s3cret");
        for header in [
            "Dige",
            "Digestö",
            "ÖÖÖÖÖÖÖÖ",
            "Digest ",
            "Digest username",
            "Digest username=\"tv",
            "Digest username=\"tv\\",
            "Digest =x",
            "Digest username=tv, realm=NeuroWatch, nonce=x, uri=/, response=0, algorithm=SHA-256",
            "Digest username=tv, realm=Other, nonce=x, uri=/, response=0",
            "Digest username=tv, realm=NeuroWatch, nonce=x, uri=/, response=0, qop=auth-int",
            "Basic",
            "Basic ö",
            "Bearer abc",
        ] {
            assert_eq!(
                auth.check(&access, "DESCRIBE", Some(header)),
                Verdict::Challenge { stale: false },
                "{header}"
            );
        }
        let long = format!("Digest {}", "a=b, ".repeat(1000));
        assert_eq!(
            auth.check(&access, "DESCRIBE", Some(&long)),
            Verdict::Challenge { stale: false }
        );
    }

    #[test]
    fn nonces_are_unique_and_bounded() {
        let auth = Authenticator::new();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..(MAX_NONCES + 10) {
            assert!(seen.insert(auth.issue()));
        }
        assert!(lock(&auth.nonces).len() <= MAX_NONCES);
    }

    #[test]
    fn constant_time_compare_compares() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }
}
