//! Sending one alert to one channel. Errors are short and never carry a
//! request URL (a Telegram URL holds the bot token).

use serde_json::json;

use super::config::ChannelTarget;
use super::Alert;
use nw_core::json::ValueExt;

/// Why a request failed, without its URL.
fn describe(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "timed out".into()
    } else if error.is_connect() {
        "could not connect".into()
    } else if let Some(status) = error.status() {
        format!("HTTP {}", status.as_u16())
    } else if error.is_builder() {
        "invalid address".into()
    } else {
        "request failed".into()
    }
}

async fn check(response: reqwest::Response) -> Result<(), String> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    // Telegram and ntfy explain refusals in their JSON; keep it short.
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    let reason = body
        .at("description")
        .as_str()
        .or_else(|| body.at("error").as_str())
        .map(|text| {
            text.chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect::<String>()
        });
    Err(match reason {
        Some(reason) => format!("HTTP {}: {reason}", status.as_u16()),
        None => format!("HTTP {}", status.as_u16()),
    })
}

/// HTTP headers carry ASCII only; ntfy reads `Title`/`Message` from them when
/// the body is a picture.
fn header_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() {
                c
            } else {
                ' '
            }
        })
        .take(200)
        .collect()
}

fn multipart(boundary: &str, fields: &[(&str, &str)], file: (&str, &str, &str, &[u8])) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    let (name, filename, mime, bytes) = file;
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// A webhook's `events`: each event of the review item an alert is about
/// (none for an alert about one event).
pub(super) fn review_events(alert: &Alert) -> Option<serde_json::Value> {
    if alert.together.is_empty() {
        return None;
    }
    let events: Vec<_> = alert
        .together
        .iter()
        .map(|event| {
            json!({
                "id": event.id,
                "kind": event.kind.as_str(),
                "label": super::review::event_label(event),
                "start_ms": event.start_ms,
                "detail": event.detail,
            })
        })
        .collect();
    Some(json!(events))
}

async fn deliver_payload(
    client: &reqwest::Client,
    target: &ChannelTarget,
    alert: &Alert,
    picture: Option<&[u8]>,
    clip: Option<&[u8]>,
) -> Result<(), String> {
    match target {
        // The desktop app shows these (`alerts.desktop`); nothing is sent.
        ChannelTarget::Desktop => Ok(()),
        ChannelTarget::Webhook { url, secret } => {
            let mut body = json!({
                "title": alert.title,
                "message": alert.message,
                "rule": alert.rule_name,
                "test": alert.test,
                "event": {
                    "id": alert.event.id,
                    "kind": alert.event.kind.as_str(),
                    "camera_id": alert.event.camera_id,
                    "camera_name": alert.camera_name,
                    "start_ms": alert.event.start_ms,
                    "detail": alert.event.detail,
                },
            });
            if !alert.cameras.is_empty() {
                body.set("cameras", json!(alert.cameras));
            }
            if let Some(events) = review_events(alert) {
                body.set("events", events);
            }
            if let Some(picture) = picture {
                use base64::Engine as _;
                body.set(
                    "picture_jpeg_b64",
                    json!(base64::engine::general_purpose::STANDARD.encode(picture)),
                );
            }
            if let Some(clip) = clip {
                use base64::Engine as _;
                body.set(
                    "clip_mp4_b64",
                    json!(base64::engine::general_purpose::STANDARD.encode(clip)),
                );
            }
            let mut request = client.post(url.trim()).json(&body);
            if clip.is_some() {
                request = request.timeout(std::time::Duration::from_secs(60));
            }
            if !secret.is_empty() {
                request = request.header("X-NeuroWatch-Token", secret.as_str());
            }
            check(request.send().await.map_err(|e| describe(&e))?).await
        }
        ChannelTarget::Ntfy {
            server,
            topic,
            token,
        } => {
            let base = server.trim().trim_end_matches('/');
            let request = match picture {
                Some(picture) => client
                    .put(format!("{base}/{topic}"))
                    .header("Title", header_text(&alert.title))
                    .header("Message", header_text(&alert.message))
                    .header("Filename", "event.jpg")
                    .header("Tags", "rotating_light")
                    .body(picture.to_vec()),
                None => client.post(base).json(&json!({
                    "topic": topic,
                    "title": alert.title,
                    "message": alert.message,
                    "tags": ["rotating_light"],
                })),
            };
            let request = if token.is_empty() {
                request
            } else {
                request.bearer_auth(token)
            };
            check(request.send().await.map_err(|e| describe(&e))?).await
        }
        ChannelTarget::Telegram { bot_token, chat_id } => {
            let text = format!("{}\n{}", alert.title, alert.message);
            let api = format!("https://api.telegram.org/bot{bot_token}");
            let request = match picture {
                Some(picture) => {
                    let boundary = format!("neurowatch{}", uuid::Uuid::new_v4().simple());
                    let caption: String = text.chars().take(1000).collect();
                    client
                        .post(format!("{api}/sendPhoto"))
                        .header(
                            "Content-Type",
                            format!("multipart/form-data; boundary={boundary}"),
                        )
                        .body(multipart(
                            &boundary,
                            &[("chat_id", chat_id), ("caption", &caption)],
                            ("photo", "event.jpg", "image/jpeg", picture),
                        ))
                }
                None => client
                    .post(format!("{api}/sendMessage"))
                    .json(&json!({"chat_id": chat_id, "text": text})),
            };
            check(request.send().await.map_err(|e| describe(&e))?).await
        }
    }
}

/// Conservative upload limits in bytes. ntfy.sh allows 15 MB per file and
/// Telegram's hosted Bot API accepts 50 MB (leave room for multipart framing).
/// Bound webhook JSON separately, since base64 increases its size.
fn clip_limit(target: &ChannelTarget) -> u64 {
    match target {
        ChannelTarget::Desktop => 0,
        ChannelTarget::Ntfy { .. } => 15_000_000,
        ChannelTarget::Telegram { .. } => 49_000_000,
        ChannelTarget::Webhook { .. } => 8_000_000,
    }
}

async fn read_clip(target: &ChannelTarget, path: &str) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;
    let limit = clip_limit(target);
    let file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    if len == 0 || len > limit {
        return None;
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(limit + 1).read_to_end(&mut bytes).await.ok()?;
    (bytes.len() as u64 <= limit && !bytes.is_empty()).then_some(bytes)
}

/// The existing picture delivery remains the fallback if a clip is unavailable.
/// Webhooks receive one JSON object; ntfy and Telegram receive a second
/// attachment, after the normal alert has succeeded.
pub async fn deliver_with_clip(
    client: &reqwest::Client,
    target: &ChannelTarget,
    alert: &Alert,
    picture: Option<&[u8]>,
) -> Result<(), String> {
    let clip = match alert.clip_path.as_deref() {
        Some(path) => read_clip(target, path).await,
        None => None,
    };
    if let Some(bytes) = clip.as_deref() {
        if matches!(target, ChannelTarget::Webhook { .. }) {
            if deliver_payload(client, target, alert, picture, Some(bytes))
                .await
                .is_ok()
            {
                return Ok(());
            }
            tracing::debug!("Alert webhook clip refused; retrying without the clip");
        } else {
            deliver_payload(client, target, alert, picture, None).await?;
            if matches!(target, ChannelTarget::Telegram { .. }) {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            if deliver_attachment(client, target, alert, bytes)
                .await
                .is_err()
            {
                tracing::debug!("Alert clip could not be sent");
            }
            return Ok(());
        }
    }
    deliver_payload(client, target, alert, picture, None).await
}

async fn deliver_attachment(
    client: &reqwest::Client,
    target: &ChannelTarget,
    alert: &Alert,
    clip: &[u8],
) -> Result<(), String> {
    let title = format!("{} — event clip", alert.title);
    let request = match target {
        ChannelTarget::Ntfy {
            server,
            topic,
            token,
        } => {
            let base = server.trim().trim_end_matches('/');
            let request = client
                .put(format!("{base}/{topic}"))
                .header("Title", header_text(&title))
                .header("Message", header_text(&alert.message))
                .header("Filename", "event.mp4")
                .header("Content-Type", "video/mp4")
                .header("Tags", "rotating_light")
                .body(clip.to_vec());
            if token.is_empty() {
                request
            } else {
                request.bearer_auth(token)
            }
        }
        ChannelTarget::Telegram { bot_token, chat_id } => {
            let boundary = format!("neurowatch{}", uuid::Uuid::new_v4().simple());
            let caption: String = format!("{title}\n{}", alert.message)
                .chars()
                .take(1000)
                .collect();
            // MP4 exports may contain H.265. A document works with either codec.
            client
                .post(format!(
                    "https://api.telegram.org/bot{bot_token}/sendDocument"
                ))
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(multipart(
                    &boundary,
                    &[("chat_id", chat_id), ("caption", &caption)],
                    ("document", "event.mp4", "video/mp4", clip),
                ))
        }
        _ => return Ok(()),
    };
    check(
        request
            .timeout(std::time::Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| describe(&e))?,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn capture_requests(
        responses: Vec<u16>,
    ) -> (String, tokio::task::JoinHandle<Vec<Vec<u8>>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for status in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let n = socket.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buffer[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&request[..end]);
                        let length: usize = header
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length: ")
                                    .map(|value| value.parse().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                requests.push(request);
                socket.write_all(format!("HTTP/1.1 {status} Result\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            }
            requests
        });
        (url, task)
    }

    fn clip_alert(path: &std::path::Path) -> Alert {
        let event = super::super::tests::event(nw_core::event::EventKind::Motion, Some("cam"));
        let mut alert = super::super::alert_for(&event, Some("Gate"), None);
        alert.clip_path = Some(path.to_string_lossy().into_owned());
        alert
    }

    #[tokio::test]
    async fn webhook_sends_picture_and_clip_and_retries_picture_on_refusal() {
        let path = std::env::temp_dir().join(format!("alert-{}.mp4", uuid::Uuid::new_v4()));
        for (oversized, responses) in [
            (false, vec![204]),
            (false, vec![413, 204]),
            (true, vec![204]),
        ] {
            if oversized {
                tokio::fs::File::create(&path)
                    .await
                    .unwrap()
                    .set_len(8_000_001)
                    .await
                    .unwrap();
            } else {
                tokio::fs::write(&path, b"clip").await.unwrap();
            }
            let refused = responses.len() > 1;
            let alert = clip_alert(&path);
            let (url, server) = capture_requests(responses).await;
            let target = ChannelTarget::Webhook {
                url,
                secret: "secret".into(),
            };
            let client = reqwest::Client::new();
            deliver_with_clip(&client, &target, &alert, Some(b"picture"))
                .await
                .unwrap();
            let requests = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
            let body = |request: &[u8]| -> serde_json::Value {
                let text = std::str::from_utf8(request).unwrap();
                serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap()
            };
            assert_eq!(body(&requests[0])["picture_jpeg_b64"], "cGljdHVyZQ==");
            if oversized {
                assert!(body(&requests[0]).get("clip_mp4_b64").is_none());
            } else {
                assert_eq!(body(&requests[0])["clip_mp4_b64"], "Y2xpcA==");
            }
            if refused {
                assert_eq!(body(&requests[1])["picture_jpeg_b64"], "cGljdHVyZQ==");
                assert!(body(&requests[1]).get("clip_mp4_b64").is_none());
            }
        }
        tokio::fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn ntfy_keeps_picture_when_clip_is_too_large_or_refused() {
        let path = std::env::temp_dir().join(format!("alert-{}.mp4", uuid::Uuid::new_v4()));
        for (oversized, clip_status) in [(true, 204), (false, 204), (false, 413)] {
            let file = tokio::fs::File::create(&path).await.unwrap();
            if oversized {
                file.set_len(15_000_001).await.unwrap();
            } else {
                tokio::fs::write(&path, b"clip").await.unwrap();
            }
            drop(file);
            let (server, requests) = capture_requests(if oversized {
                vec![204]
            } else {
                vec![204, clip_status]
            })
            .await;
            let target = ChannelTarget::Ntfy {
                server,
                topic: "gate".into(),
                token: "".into(),
            };
            let client = reqwest::Client::new();
            deliver_with_clip(&client, &target, &clip_alert(&path), Some(b"picture"))
                .await
                .unwrap();
            let requests = tokio::time::timeout(std::time::Duration::from_secs(5), requests)
                .await
                .unwrap()
                .unwrap();
            let first = String::from_utf8_lossy(&requests[0]).to_ascii_lowercase();
            assert!(first.contains("filename: event.jpg"));
            assert!(first.ends_with("picture"));
            if !oversized {
                let second = String::from_utf8_lossy(&requests[1]).to_ascii_lowercase();
                assert!(second.contains("filename: event.mp4"));
                assert!(second.ends_with("clip"));
            }
        }
        let telegram = ChannelTarget::Telegram {
            bot_token: "token".into(),
            chat_id: "chat".into(),
        };
        tokio::fs::File::create(&path)
            .await
            .unwrap()
            .set_len(49_000_001)
            .await
            .unwrap();
        assert!(read_clip(&telegram, path.to_str().unwrap()).await.is_none());
        assert!(read_clip(&ChannelTarget::Desktop, path.to_str().unwrap())
            .await
            .is_none());
        tokio::fs::remove_file(path).await.unwrap();
    }

    #[test]
    fn headers_stay_ascii_and_multipart_frames_the_photo() {
        assert_eq!(header_text("Motion · Gate\n"), "Motion   Gate ");
        let body = multipart(
            "b",
            &[("chat_id", "-1")],
            ("photo", "e.jpg", "image/jpeg", b"\xff\xd8"),
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text
            .starts_with("--b\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n-1\r\n"));
        assert!(text.contains("filename=\"e.jpg\"\r\nContent-Type: image/jpeg"));
        assert!(text.ends_with("\r\n--b--\r\n"));
    }
}
