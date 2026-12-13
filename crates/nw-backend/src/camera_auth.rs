//! Answering a camera's HTTP-style sign-in challenge (`WWW-Authenticate`),
//! shared by the thumbnail snapshots (HTTP) and the RTSP stream check of
//! camera discovery.
//!
//! A Digest answer never reveals the password. Basic sends it unencrypted,
//! so callers send Basic only where the camera's password setting allows it
//! (see [`password_text_everywhere`] and `onvif.allow_password_text`).

use base64::{engine::general_purpose::STANDARD, Engine as _};
use md5::{Digest as _, Md5};

use crate::discovery::onvif::Credentials;

/// The recorder-wide switch (every camera) that allows sending a password
/// unencrypted over a plain connection, as the ONVIF client does.
pub(crate) const PASSWORD_TEXT_ENV: &str = "NW_ONVIF_PASSWORD_TEXT";

/// Is the recorder-wide `NW_ONVIF_PASSWORD_TEXT=1` switch on?
pub(crate) fn password_text_everywhere() -> bool {
    std::env::var(PASSWORD_TEXT_ENV).is_ok_and(|value| value == "1")
}

/// Where the challenge for `scheme` (lower case) starts in a
/// `WWW-Authenticate` value that may hold several challenges.
pub(crate) fn scheme_at(value: &str, scheme: &str) -> Option<usize> {
    let lower = value.to_ascii_lowercase();
    let leading = lower.len() - lower.trim_start().len();
    lower.match_indices(scheme).map(|(at, _)| at).find(|&at| {
        let before = lower[..at].trim_end();
        let starts = at == leading || before.ends_with(',');
        let after = lower[at + scheme.len()..].chars().next();
        starts && after.is_none_or(char::is_whitespace)
    })
}

/// The value of parameter `name` in a challenge (quoted or not).
fn challenge_field(challenge: &str, name: &str) -> Option<String> {
    let start = challenge.find(&format!("{name}="))? + name.len() + 1;
    let rest = &challenge[start..];
    Some(match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?.to_owned(),
        None => rest.split(',').next()?.trim().to_owned(),
    })
}

/// RFC 7616 Digest (MD5, `qop=auth` or none) for one request.
pub(crate) fn digest_authorization(
    challenge: &str,
    credentials: &Credentials,
    method: &str,
    uri: &str,
) -> Option<String> {
    let field = |name: &str| challenge_field(challenge, name);
    let algorithm = field("algorithm").unwrap_or_else(|| "MD5".into());
    if !algorithm.eq_ignore_ascii_case("MD5") {
        return None;
    }
    let md5 = |text: String| format!("{:x}", Md5::digest(text.as_bytes()));
    let realm = field("realm")?;
    let nonce = field("nonce")?;
    let ha1 = md5(format!(
        "{}:{realm}:{}",
        credentials.username, credentials.password
    ));
    let ha2 = md5(format!("{method}:{uri}"));
    let qop_auth = field("qop").is_some_and(|qop| qop.split(',').any(|q| q.trim() == "auth"));
    let mut header = format!(
        "Digest username=\"{}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\"",
        credentials.username
    );
    if qop_auth {
        let cnonce = uuid::Uuid::new_v4().simple().to_string();
        let response = md5(format!("{ha1}:{nonce}:00000001:{cnonce}:auth:{ha2}"));
        header.push_str(&format!(
            ", qop=auth, nc=00000001, cnonce=\"{cnonce}\", response=\"{response}\""
        ));
    } else {
        header.push_str(&format!(
            ", response=\"{}\"",
            md5(format!("{ha1}:{nonce}:{ha2}"))
        ));
    }
    if let Some(opaque) = field("opaque") {
        header.push_str(&format!(", opaque=\"{opaque}\""));
    }
    Some(header)
}

/// The challenge a camera's 401 offers that this node answers best.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Challenge {
    /// A Digest challenge this node can compute (MD5), from its scheme name on.
    Digest(String),
    /// Basic only (the password would be sent unencrypted).
    Basic,
    /// Nothing this node can answer (another scheme or algorithm, or none).
    Unsupported,
}

/// Digest whenever the camera offers one this node can compute, else Basic
/// when the camera names it, else nothing.
pub(crate) fn pick_challenge(www_authenticate: &[&str]) -> Challenge {
    let digest = www_authenticate.iter().find_map(|value| {
        let challenge = &value[scheme_at(value, "digest")?..];
        let algorithm = challenge_field(challenge, "algorithm").unwrap_or_else(|| "MD5".into());
        let usable = algorithm.eq_ignore_ascii_case("MD5")
            && challenge_field(challenge, "realm").is_some()
            && challenge_field(challenge, "nonce").is_some();
        usable.then(|| challenge.to_owned())
    });
    if let Some(challenge) = digest {
        return Challenge::Digest(challenge);
    }
    if www_authenticate
        .iter()
        .any(|value| scheme_at(value, "basic").is_some())
    {
        Challenge::Basic
    } else {
        Challenge::Unsupported
    }
}

/// Does a Digest challenge say the previous nonce merely expired
/// (`stale=true`), so the same credentials may be tried again?
pub(crate) fn is_stale(challenge: &str) -> bool {
    challenge_field(&challenge.to_ascii_lowercase(), "stale").is_some_and(|v| v == "true")
}

/// The `Authorization` value of HTTP Basic. It carries the password
/// unencrypted: call it only after the camera's password setting allowed it.
pub(crate) fn basic_authorization(credentials: &Credentials) -> String {
    let pair = format!("{}:{}", credentials.username, credentials.password);
    format!("Basic {}", STANDARD.encode(pair.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> Credentials {
        Credentials {
            username: "admin".into(),
            password: "secret".into(),
            allow_password_text: false,
        }
    }

    #[test]
    fn digest_is_preferred_to_basic_in_a_header_with_several_challenges() {
        let picked = pick_challenge(&["Basic realm=\"cam\", Digest realm=\"cam\", nonce=\"n\""]);
        assert_eq!(
            picked,
            Challenge::Digest("Digest realm=\"cam\", nonce=\"n\"".into())
        );
        let picked = pick_challenge(&["Basic realm=\"cam\"", "Digest realm=\"cam\", nonce=\"n\""]);
        assert!(matches!(picked, Challenge::Digest(_)));
        assert_eq!(pick_challenge(&["Basic realm=\"cam\""]), Challenge::Basic);
    }

    #[test]
    fn a_digest_this_node_cannot_compute_is_unsupported() {
        assert_eq!(
            pick_challenge(&["Digest realm=\"cam\", nonce=\"n\", algorithm=SHA-256"]),
            Challenge::Unsupported
        );
        assert_eq!(
            pick_challenge(&[
                "Digest realm=\"cam\", nonce=\"n\", algorithm=SHA-256",
                "Basic realm=\"cam\""
            ]),
            Challenge::Basic
        );
        assert_eq!(pick_challenge(&[]), Challenge::Unsupported);
        assert_eq!(pick_challenge(&["Bearer x"]), Challenge::Unsupported);
        assert_eq!(
            pick_challenge(&["Digest realm=\"cam\""]),
            Challenge::Unsupported
        );
    }

    #[test]
    fn an_rtsp_describe_digest_matches_the_hand_computed_response() {
        let challenge = "Digest realm=\"IP Camera\", nonce=\"abc123\"";
        let uri = "rtsp://192.168.1.64:554/Streaming/Channels/101";
        let header = digest_authorization(challenge, &creds(), "DESCRIBE", uri).unwrap();
        let md5 = |text: &str| format!("{:x}", Md5::digest(text.as_bytes()));
        let ha1 = md5("admin:IP Camera:secret");
        let ha2 = md5(&format!("DESCRIBE:{uri}"));
        let expected = md5(&format!("{ha1}:abc123:{ha2}"));
        assert_eq!(
            header,
            format!(
                "Digest username=\"admin\", realm=\"IP Camera\", nonce=\"abc123\", uri=\"{uri}\", response=\"{expected}\""
            )
        );
        assert!(!header.contains("secret"));
    }

    #[test]
    fn basic_is_the_base64_of_the_user_and_password() {
        assert_eq!(basic_authorization(&creds()), "Basic YWRtaW46c2VjcmV0");
    }

    #[test]
    fn a_stale_nonce_is_recognised() {
        assert!(is_stale("Digest realm=\"c\", nonce=\"n\", stale=true"));
        assert!(is_stale("Digest realm=\"c\", nonce=\"n\", stale=\"TRUE\""));
        assert!(!is_stale("Digest realm=\"c\", nonce=\"n\", stale=false"));
        assert!(!is_stale("Digest realm=\"c\", nonce=\"n\""));
    }
}
