//! Online activation: an activation key exchanged for a signed token.
//!
//! `POST <portal>/v1/licenses/activate` with
//! `{ key, machine_id, install_label, os, arch, app_version }`; the answer
//! carries the token (`{ "license_token": "NW1-..." }`, or `"token"` from
//! older portals), which is then verified like a pasted one. The request
//! runs on its own task with [`ACTIVATION_TIMEOUT`] as a hard limit, and
//! never holds the recorder's state: cameras, recording and live view carry
//! on whatever the network does.

use std::time::Duration;

use serde_json::{json, Value};

/// The whole activation (connect, send, answer) takes at most this long.
pub const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(15);

/// The path of the activation endpoint, under the portal's address.
pub const ACTIVATE_PATH: &str = "/v1/licenses/activate";

/// The default license portal.
pub const DEFAULT_PORTAL_URL: &str = crate::cloud::link::NEUROWATCH_CLOUD;

/// Largest answer read.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// Longest activation key accepted.
const MAX_KEY_LEN: usize = 256;

/// Longest install label the portal accepts.
const MAX_LABEL_LEN: usize = 64;

/// The install label sent when the host name leaves nothing usable.
const FALLBACK_LABEL: &str = "NeuroWatch";

/// What is sent to activate.
#[derive(Debug, Clone)]
pub struct Request {
    pub key: String,
    pub machine_id: String,
    pub portal_url: String,
}

/// The activation endpoint of `portal_url`: HTTPS, or plain HTTP to this
/// computer only (a local test portal).
pub fn endpoint(portal_url: &str) -> Result<url::Url, String> {
    endpoint_at(portal_url, ACTIVATE_PATH)
}

/// [`endpoint`] for another path of the license portal.
fn endpoint_at(portal_url: &str, path: &str) -> Result<url::Url, String> {
    let base = url::Url::parse(portal_url.trim())
        .map_err(|_| "The license portal address is not valid.".to_owned())?;
    let local = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if base.scheme() != "https" && !(base.scheme() == "http" && local) {
        return Err("The license portal address must start with https://.".into());
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err("The license portal address must not carry a user name or password.".into());
    }
    let mut url = base;
    let path = format!("{}{path}", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Check an activation key as typed: trimmed, not empty, printable, short.
pub fn clean_key(key: &str) -> Result<String, String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("Enter an activation key.".into());
    }
    if key.len() > MAX_KEY_LEN || key.chars().any(|c| c.is_control()) {
        return Err("The activation key is not valid.".into());
    }
    Ok(key.to_owned())
}

/// The request body.
pub fn body(key: &str, machine_id: &str) -> Value {
    json!({
        "key": key,
        "machine_id": machine_id,
        "install_label": this_install_label(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "app_version": env!("CARGO_PKG_VERSION"),
    })
}

/// This computer's install label.
pub(super) fn this_install_label() -> String {
    install_label(&hostname())
}

/// `raw` (the host name) as an install label the portal accepts: only
/// characters of `[A-Za-z0-9 ._()'#&+,-]`, trimmed, at most
/// [`MAX_LABEL_LEN`] characters, and [`FALLBACK_LABEL`] if nothing is left.
fn install_label(raw: &str) -> String {
    let kept: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || " ._()'#&+,-".contains(*c))
        .collect();
    let label: String = kept.trim().chars().take(MAX_LABEL_LEN).collect();
    let label = label.trim_end();
    if label.is_empty() {
        FALLBACK_LABEL.to_owned()
    } else {
        label.to_owned()
    }
}

fn hostname() -> String {
    for name in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(name) {
            if !value.trim().is_empty() {
                return value.trim().to_owned();
            }
        }
    }
    #[cfg(unix)]
    {
        if let Ok(text) = std::fs::read_to_string("/etc/hostname") {
            if !text.trim().is_empty() {
                return text.trim().to_owned();
            }
        }
    }
    String::new()
}

/// Ask the portal for a token, on a task of its own, within `timeout`.
/// Returns the token text (not yet verified) or a message for the user.
pub async fn fetch_token(request: Request, timeout: Duration) -> Result<String, String> {
    let asked = body(&request.key, &request.machine_id);
    let answer = ask(request.portal_url, ACTIVATE_PATH, asked, timeout).await?;
    token_of(&answer).ok_or_else(|| "The license portal's answer carries no license.".into())
}

/// Post `asked` to `path` of the portal, on a task of its own, within
/// `timeout`; its successful answer, or a message for the user.
pub(super) async fn ask(
    portal_url: String,
    path: &'static str,
    asked: Value,
    timeout: Duration,
) -> Result<Value, String> {
    let task =
        tokio::spawn(async move {
            tokio::time::timeout(timeout, post(&portal_url, path, &asked))
                .await
                .unwrap_or_else(|_| {
                    Err("The license portal did not answer in time. Check the internet connection, \
                     or activate offline."
                    .into())
                })
        });
    task.await
        .unwrap_or_else(|_| Err("The activation stopped unexpectedly.".into()))
}

async fn post(portal_url: &str, path: &str, asked: &Value) -> Result<Value, String> {
    let url = endpoint_at(portal_url, path)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .user_agent(concat!("NeuroWatch/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("The activation could not start ({error})."))?;
    let response = client.post(url).json(asked).send().await.map_err(|error| {
        tracing::info!(%error, "License activation: the portal could not be reached");
        "The license portal could not be reached. Check the internet connection, or \
             activate offline."
            .to_owned()
    })?;
    let status = response.status();
    let mut bytes = Vec::new();
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "The license portal's answer was cut off.".to_owned())?
    {
        if bytes.len() + chunk.len() > MAX_ANSWER_BYTES {
            return Err("The license portal's answer is too large.".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !status.is_success() {
        let message = answer
            .get("error")
            .and_then(|error| error.get("message").or(Some(error)))
            .and_then(Value::as_str)
            .or_else(|| answer.get("message").and_then(Value::as_str))
            .map(|text| text.chars().take(300).collect::<String>());
        tracing::info!(
            status = status.as_u16(),
            "License activation refused by the portal"
        );
        return Err(match message {
            Some(text) => format!("The activation was refused: {text}"),
            None => format!("The activation was refused (HTTP {}).", status.as_u16()),
        });
    }
    Ok(answer)
}

/// The token in a successful answer: `license_token`, or `token` from older
/// portals.
fn token_of(answer: &Value) -> Option<String> {
    ["license_token", "token"]
        .iter()
        .find_map(|name| answer.get(name).and_then(Value::as_str))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[test]
    fn the_endpoint_is_https_or_local_http_only() {
        assert_eq!(
            endpoint("https://neurowatch.app").unwrap().as_str(),
            "https://neurowatch.app/v1/licenses/activate"
        );
        assert_eq!(
            endpoint("https://example.test/base/?x=1#y")
                .unwrap()
                .as_str(),
            "https://example.test/base/v1/licenses/activate"
        );
        assert!(endpoint("http://127.0.0.1:9/").is_ok());
        assert!(endpoint("http://example.test").is_err());
        assert!(endpoint("ftp://example.test").is_err());
        assert!(endpoint("https://user:pw@example.test").is_err());
        assert!(endpoint("not a url").is_err());
    }

    #[test]
    fn keys_are_trimmed_and_checked() {
        assert_eq!(clean_key("  ABCD-1234 \n").unwrap(), "ABCD-1234");
        assert!(clean_key("   ").is_err());
        assert!(clean_key("a\u{0}b").is_err());
        assert!(clean_key(&"x".repeat(MAX_KEY_LEN + 1)).is_err());
    }

    #[test]
    fn the_body_names_the_key_the_machine_and_this_version() {
        let body = body("KEY", "AAAA-BBBB-CCCC-DDDD");
        assert_eq!(body["key"], "KEY");
        assert_eq!(body["machine_id"], "AAAA-BBBB-CCCC-DDDD");
        assert_eq!(body["os"], std::env::consts::OS);
        assert_eq!(body["app_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["arch"], std::env::consts::ARCH);
        let label = body["install_label"].as_str().unwrap();
        assert!(!label.is_empty() && label.len() <= MAX_LABEL_LEN, "{label}");
        assert!(body.get("hostname").is_none(), "{body}");
    }

    #[test]
    fn install_labels_keep_only_what_the_portal_accepts() {
        assert_eq!(install_label("front-desk.local"), "front-desk.local");
        assert_eq!(
            install_label("  Bob's PC (#2) & co+1, v_3  "),
            "Bob's PC (#2) & co+1, v_3"
        );
        assert_eq!(install_label("caméra/1\t\u{0}<x>é"), "camra1x");
        let long = install_label(&format!("{} tail", "a".repeat(70)));
        assert_eq!(long, "a".repeat(MAX_LABEL_LEN));
        assert_eq!(
            install_label(&format!("{} b", "a".repeat(63))),
            "a".repeat(63)
        );
        assert_eq!(install_label(""), FALLBACK_LABEL);
        assert_eq!(install_label("   "), FALLBACK_LABEL);
        assert_eq!(install_label("ñ!@$%^*"), FALLBACK_LABEL);
    }

    #[test]
    fn the_token_is_read_from_license_token_or_token() {
        let both = json!({"license_token": "NW1-new", "token": "NW1-old"});
        assert_eq!(token_of(&both).as_deref(), Some("NW1-new"));
        assert_eq!(
            token_of(&json!({"token": "NW1-old"})).as_deref(),
            Some("NW1-old")
        );
        assert_eq!(token_of(&json!({"license_token": 5})), None);
        assert_eq!(token_of(&json!({"ok": true})), None);
    }

    /// A one-request HTTP server on 127.0.0.1 answering `status` and `body`
    /// (after `delay`); returns its address and the request it received.
    async fn portal(
        status: u16,
        body: &'static str,
        delay: Duration,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 16 * 1024];
            let mut read = 0;
            loop {
                let n = socket.read(&mut request[read..]).await.unwrap();
                read += n;
                let text = String::from_utf8_lossy(&request[..read]).to_string();
                if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if rest.len() >= length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            tokio::time::sleep(delay).await;
            let answer = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(answer.as_bytes()).await;
            String::from_utf8_lossy(&request[..read]).to_string()
        });
        (address, task)
    }

    fn request(portal_url: String) -> Request {
        Request {
            key: "KEY-1".into(),
            machine_id: "AAAA-BBBB-CCCC-DDDD".into(),
            portal_url,
        }
    }

    #[tokio::test]
    async fn a_token_is_fetched_from_the_portal() {
        let (address, received) = portal(
            200,
            r#"{"license_token":"NW1-abc.def","license_id":"L-1"}"#,
            Duration::ZERO,
        )
        .await;
        let token = fetch_token(request(address), Duration::from_secs(5)).await;
        assert_eq!(token.unwrap(), "NW1-abc.def");
        let sent = received.await.unwrap();
        assert!(sent.starts_with("POST /v1/licenses/activate "), "{sent}");
        assert!(sent.contains("\"key\":\"KEY-1\""), "{sent}");
        assert!(
            sent.contains("\"machine_id\":\"AAAA-BBBB-CCCC-DDDD\""),
            "{sent}"
        );
        assert!(sent.contains("\"app_version\""), "{sent}");
        assert!(sent.contains("\"install_label\""), "{sent}");
        assert!(!sent.contains("\"hostname\""), "{sent}");
    }

    #[tokio::test]
    async fn a_token_is_fetched_from_an_older_portals_answer() {
        let (address, _) = portal(200, r#"{"token":"NW1-old.sig"}"#, Duration::ZERO).await;
        let token = fetch_token(request(address), Duration::from_secs(5)).await;
        assert_eq!(token.unwrap(), "NW1-old.sig");
    }

    #[tokio::test]
    async fn a_refusal_is_reported_with_the_portals_message() {
        let (address, _) = portal(
            403,
            r#"{"error":{"message":"This key is already in use."}}"#,
            Duration::ZERO,
        )
        .await;
        let error = fetch_token(request(address), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(error.contains("already in use"), "{error}");
    }

    #[tokio::test]
    async fn an_answer_without_a_token_is_an_error() {
        let (address, _) = portal(200, r#"{"ok":true}"#, Duration::ZERO).await;
        let error = fetch_token(request(address), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(error.contains("no license"), "{error}");
    }

    #[tokio::test]
    async fn a_portal_that_does_not_answer_in_time_is_given_up_on() {
        let (address, _) = portal(200, r#"{"token":"x"}"#, Duration::from_secs(30)).await;
        let started = std::time::Instant::now();
        let error = fetch_token(request(address), Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(error.contains("in time"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn an_unreachable_portal_is_an_error_not_a_hang() {
        // Nothing listens on this port of this computer.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let error = fetch_token(request(address), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(error.contains("could not be reached"), "{error}");
    }
}
