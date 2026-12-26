//! What never reaches the audit log: passwords, tokens, keys and other
//! secrets, by field name or by where a field is, and logins inside
//! addresses. Values and texts are also kept short.

use serde_json::{Map, Value};

use super::REDACTED;

/// Longest value or target kept, in characters.
pub const MAX_VALUE_CHARS: usize = 200;
/// Longest `details` JSON text kept, in bytes.
pub const MAX_DETAILS_BYTES: usize = 4096;

/// Parts of a field name that mark a secret. Over-redaction (a name that
/// merely contains "key") is the safe side.
const SECRET_WORDS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "key",
    "credential",
    "auth",
];

/// Fields that are secret where they are (dotted paths, no array indexes):
/// camera, broker and restreaming logins, webhook addresses (which carry
/// tokens), and plugin settings (opaque; they may hold a plugin's secrets).
const SECRET_PATHS: &[&str] = &[
    "cameras.username",
    "mqtt.username",
    "restream.access.username",
    "restream.streams.access.username",
    "alerts.channels.url",
    "plugins.bindings.config",
];

/// Whether a field called `key` holds a secret.
pub fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    SECRET_WORDS.iter().any(|word| key.contains(word))
}

/// Whether the field at `path` (dotted, like `mqtt.password`) holds a secret.
pub fn is_secret_path(path: &str) -> bool {
    let last = path.rsplit('.').next().unwrap_or(path);
    is_secret_key(last) || SECRET_PATHS.contains(&path)
}

/// `value`, found at `path`, as it may be written to the audit log: secrets
/// replaced by `[redacted]` (an empty or missing one stays as it is, so
/// "none" and "set" can still be told apart), logins removed from
/// addresses, and long texts shortened.
pub fn redact_value(path: &str, value: &Value) -> Value {
    if is_secret_path(path) && !is_blank(value) {
        return Value::String(REDACTED.into());
    }
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), redact_value(&join(path, key), value)))
                .collect::<Map<String, Value>>(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| redact_value(path, v)).collect()),
        Value::String(text) => Value::String(clip(&scrub_text(text), MAX_VALUE_CHARS)),
        other => other.clone(),
    }
}

fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        _ => false,
    }
}

/// `path` and `key` as one dotted path.
pub fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

/// Free text (an error message, a name) without logins or credential
/// parameters (`?apikey=…`) in addresses, `password=`-like values, or
/// control characters.
pub fn scrub_text(text: &str) -> String {
    let text = if text.contains("://") {
        text.split(' ')
            .map(|word| {
                if word.contains("://") {
                    crate::camera_credentials::redact_url(word)
                } else {
                    word.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        text.to_owned()
    };
    crate::logging::sanitize_gstreamer_text(&text)
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

/// `text` cut to at most `max` characters, marked with `…` when cut.
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Details kept within [`MAX_DETAILS_BYTES`] of JSON: larger ones become
/// their JSON text, cut short.
pub fn limit_details(details: Value) -> Value {
    let text = details.to_string();
    if text.len() <= MAX_DETAILS_BYTES {
        return details;
    }
    let mut end = MAX_DETAILS_BYTES.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Value::String(format!("{}…", text.get(..end).unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secret_keys_known_fields_and_url_logins_are_redacted() {
        for key in [
            "password",
            "password_b64",
            "secret",
            "token",
            "bot_token",
            "api_key",
            "public_key",
            "credential",
            "Authorization",
            "passwd",
        ] {
            assert!(is_secret_key(key), "{key}");
        }
        for key in [
            "name",
            "url",
            "retention_days",
            "segment_minutes",
            "username",
        ] {
            assert!(!is_secret_key(key), "{key}");
        }
        assert!(is_secret_path("mqtt.password"));
        assert!(is_secret_path("mqtt.username"));
        assert!(is_secret_path("cameras.username"));
        assert!(is_secret_path("alerts.channels.url"));
        assert!(is_secret_path("plugins.bindings.config"));
        assert!(is_secret_path("restream.access.username"));
        assert!(is_secret_path("restream.access.password_ha1"));
        assert!(!is_secret_path("mqtt.host"));
        assert!(!is_secret_path("restream.access.require_login"));
        assert!(!is_secret_path("restream.port"));

        let camera = json!({
            "name": "Gate",
            "url": "rtsp://admin:cam-secret@192.0.2.5:554/live?password=qs-secret&channel=1",
            "sub_url": "rtsp://192.0.2.5/sub?apikey=key-secret&Auth=auth-secret&pass=p-secret",
            "username": "admin",
            "password_b64": "Y2FtLXNlY3JldA==",
            "streams": [{"id": "main", "url": "rtsp://u:stream-secret@192.0.2.5/1"}],
            "onvif": {"device_url": "http://admin:onvif-secret@192.0.2.5/onvif"},
        });
        let shown = redact_value("cameras", &camera);
        let text = shown.to_string();
        for secret in [
            "cam-secret",
            "Y2FtLXNlY3JldA==",
            "stream-secret",
            "onvif-secret",
            "qs-secret",
            "key-secret",
            "auth-secret",
            "p-secret",
            "admin",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert_eq!(shown["username"], REDACTED);
        assert_eq!(shown["password_b64"], REDACTED);
        assert!(shown["url"]
            .as_str()
            .unwrap()
            .starts_with("rtsp://192.0.2.5:554/live"));
        assert!(shown["url"].as_str().unwrap().ends_with("&channel=1"));
        assert_eq!(shown["name"], "Gate");

        let channels = json!([
            {"kind": "webhook", "url": "https://hooks.example/abc123", "secret": "hook-secret"},
            {"kind": "telegram", "bot_token": "123:tg-secret", "chat_id": "42"},
            {"kind": "ntfy", "topic": "gate", "token": "ntfy-secret"},
        ]);
        let text = redact_value("alerts.channels", &channels).to_string();
        for secret in ["abc123", "hook-secret", "tg-secret", "ntfy-secret"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert!(text.contains("\"chat_id\":\"42\""));
        // An empty secret says "none", not "[redacted]".
        assert_eq!(redact_value("mqtt.password", &json!("")), json!(""));
    }

    #[test]
    fn free_text_loses_logins_secret_fields_and_control_characters() {
        let text = scrub_text("could not open rtsp://u:pw-secret@cam/1 token=tk-secret\nnext");
        assert!(
            !text.contains("pw-secret") && !text.contains("tk-secret"),
            "{text}"
        );
        assert!(!text.contains('\n'));
        assert!(text.contains("rtsp://cam/1"));
    }

    #[test]
    fn long_values_and_details_are_cut_short() {
        let long = "x".repeat(500);
        let shown = redact_value("site_name", &json!(long));
        assert_eq!(shown.as_str().unwrap().chars().count(), MAX_VALUE_CHARS);
        assert!(shown.as_str().unwrap().ends_with('…'));
        let big = json!({"list": vec!["é".repeat(10); 1000]});
        let limited = limit_details(big);
        let text = limited.as_str().unwrap();
        assert!(text.len() <= MAX_DETAILS_BYTES && text.ends_with('…'));
        let small = json!({"old": 1, "new": 2});
        assert_eq!(limit_details(small.clone()), small);
    }
}
