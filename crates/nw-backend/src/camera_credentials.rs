//! Camera responses hide stored passwords, including URL userinfo. Preserve
//! the exact rest of each URL so a portal edit can safely round-trip it.
//!
//! The same holds for local clients (the desktop, `neurowatch` commands):
//! `camera.list`, `camera.add`, `camera.update` and `camera.discovery.add`
//! answer `has_password` instead of the password, and an edit that leaves the
//! password out keeps it. Checking a saved camera again (`camera.test`,
//! `camera.discovery.detect`, `camera.discovery.profiles`) names it by
//! `camera_id`; its saved login is used only for the address it was saved for.

use std::ops::Range;

use nw_core::camera::CameraConfig;
use serde_json::Value;

/// The authority's raw userinfo, including its final `@`. Looking at the
/// authority only preserves paths, queries, IPv6 and percent escapes, and
/// also strips credentials from incomplete URLs instead of echoing them.
fn userinfo(url: &str) -> Option<Range<usize>> {
    let start = url.find("://")? + 3;
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |index| start + index);
    let at = url[start..end].rfind('@')? + start;
    Some(start..at + 1)
}

pub(crate) fn without_userinfo(url: &str) -> String {
    let Some(range) = userinfo(url) else {
        return url.to_owned();
    };
    format!("{}{}", &url[..range.start], &url[range.end..])
}

/// Every address a camera's settings name (`url`, `sub_url`, stream and ONVIF
/// addresses: any `url` or `*_url` field), as lower-case `host[:port]`
/// without userinfo. Local paths and devices have no host and are left out.
pub(crate) fn hosts(camera: &Value) -> std::collections::BTreeSet<String> {
    fn visit(value: &Value, found: &mut std::collections::BTreeSet<String>) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if let (true, Value::String(url)) =
                        (key == "url" || key.ends_with("_url"), value)
                    {
                        if let Some(host) = authority(url) {
                            found.insert(host);
                        }
                    } else {
                        visit(value, found);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| visit(item, found)),
            _ => {}
        }
    }
    let mut found = std::collections::BTreeSet::new();
    visit(camera, &mut found);
    found
}

/// Lower-case `host[:port]` without userinfo; a scheme's own port is left
/// out, so `rtsp://cam:554/` and `rtsp://cam/` (as cameras and their ONVIF
/// answers write the same address) are one address.
fn authority(url: &str) -> Option<String> {
    let scheme_end = url.find("://")?;
    let start = scheme_end + 3;
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |index| start + index);
    let authority = &url[start..end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .to_ascii_lowercase();
    let default_port = match url[..scheme_end].to_ascii_lowercase().as_str() {
        "rtsp" => Some(":554"),
        "rtsps" => Some(":322"),
        "http" => Some(":80"),
        "https" => Some(":443"),
        "rtmp" => Some(":1935"),
        _ => None,
    };
    let host = match default_port.and_then(|port| host.strip_suffix(port)) {
        Some(bare) if !bare.is_empty() => bare.to_owned(),
        _ => host,
    };
    (!host.is_empty()).then_some(host)
}

/// The host of `host[:port]` (an IPv6 address without its brackets).
fn host_name(authority: &str) -> &str {
    if let Some(bracketed) = authority.strip_prefix('[') {
        return bracketed.split(']').next().unwrap_or(bracketed);
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    }
}

/// Whether applying `changes` to `current` sends the camera's stored
/// username and password to an address they were not entered for: a host
/// not among the camera's addresses before, with no credentials supplied
/// alongside. A remote editor must not be able to point a camera at a host
/// of theirs and receive its password (security review 2026-11-20, finding 6).
pub(crate) fn moves_stored_credentials(current: &Value, merged: &Value, changes: &Value) -> bool {
    let stored = ["username", "password_b64"].iter().any(|key| {
        current
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    });
    // Entered again means a password typed for the new address. A key that is
    // only present (`"password": ""`, `"username": "admin"`, a null, a field
    // the camera does not have) kept the stored password, which then went to
    // the new host (vulnerability checklist R2). A camera stored with a user
    // name and no password needs only its user name again.
    let nonempty = |key: &str| {
        changes
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    };
    let stored_password = current
        .get("password_b64")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty());
    let supplied = nonempty("password_b64") || (!stored_password && nonempty("username"));
    stored && !supplied && !hosts(merged).is_subset(&hosts(current))
}

/// Leave the portal's editable username, but never return a password or
/// URL userinfo. Return whether any password was stored. Local non-admin
/// callers also remove the username field; the portal exposes only this flag.
pub(crate) fn redact_passwords(camera: &mut Value) -> bool {
    fn visit(value: &mut Value) -> bool {
        match value {
            Value::Object(fields) => {
                let mut has_password = fields
                    .remove("password_b64")
                    .and_then(|value| value.as_str().map(|text| !text.is_empty()))
                    .unwrap_or(false);
                for value in fields.values_mut() {
                    has_password |= visit(value);
                }
                has_password
            }
            Value::Array(items) => {
                let mut has_password = false;
                for item in items {
                    has_password |= visit(item);
                }
                has_password
            }
            Value::String(url) => {
                let Some(range) = userinfo(url) else {
                    return false;
                };
                let has_password = url[range.start..range.end - 1]
                    .split_once(':')
                    .is_some_and(|(_, password)| !password.is_empty());
                *url = without_userinfo(url);
                has_password
            }
            _ => false,
        }
    }
    visit(camera)
}

/// A camera as a client sees it: no password or URL userinfo, and
/// `has_password` saying whether one is saved.
pub(crate) fn redact_camera(camera: &mut Value) {
    let has_password = redact_passwords(camera);
    if let Some(fields) = camera.as_object_mut() {
        fields.insert("has_password".into(), has_password.into());
    }
}

/// Hide saved passwords in the answer to a local request (every local
/// caller, administrators included): the methods that answer with saved
/// cameras. Other answers are left as they are.
pub(crate) fn redact_reply(method: &str, result: &mut Value) {
    match method {
        "camera.list" => {
            if let Some(cameras) = result.as_array_mut() {
                cameras.iter_mut().for_each(redact_camera);
            }
        }
        "camera.add" | "camera.update" | "camera.discovery.add" => redact_camera(result),
        _ => {}
    }
}

fn nonempty(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// A local `camera.update` (`request`) of `stored`, deserialized as `camera`:
/// clients never see the saved password, so
///
/// * a request without `username` keeps the saved one;
/// * a username cleared clears the password too;
/// * otherwise a password left out (or empty) keeps the saved one;
/// * unless a new password or no username is given, a stream URL that comes
///   back without the login saved in it (an older camera's
///   `rtsp://user:password@…`) gets it back, but only for the same address
///   it was saved for.
///
/// Whether the result sends the saved password to another host is for
/// [`moves_stored_credentials`] to say.
pub(crate) fn keep_stored_login(camera: &mut CameraConfig, stored: &CameraConfig, request: &Value) {
    if request.get("username").is_none() {
        camera.username.clone_from(&stored.username);
    }
    let new_password = nonempty(request.get("password_b64").and_then(Value::as_str));
    let cleared = nonempty(stored.username.as_deref()) && !nonempty(camera.username.as_deref());
    if cleared {
        camera.password_b64 = None;
        return;
    }
    if !new_password {
        camera.password_b64.clone_from(&stored.password_b64);
        restore_url_logins(camera, stored);
    }
}

/// Put a stored URL login back into each of `camera`'s stream URLs that
/// comes back without one, for the same `host[:port]`: the field's own
/// stored URL first, then the main, grid and listed streams.
fn restore_url_logins(camera: &mut CameraConfig, stored: &CameraConfig) {
    let saved: Vec<&str> = std::iter::once(stored.url.as_str())
        .chain(stored.sub_url.as_deref())
        .chain(stored.streams.iter().map(|stream| stream.url.as_str()))
        .collect();
    restore_url_login(&mut camera.url, Some(&stored.url), &saved);
    if let Some(sub_url) = camera.sub_url.as_mut() {
        restore_url_login(sub_url, stored.sub_url.as_deref(), &saved);
    }
    for stream in &mut camera.streams {
        let own = stored
            .streams
            .iter()
            .find(|old| old.id == stream.id)
            .map(|old| old.url.as_str());
        restore_url_login(&mut stream.url, own, &saved);
    }
}

fn restore_url_login(url: &mut String, own: Option<&str>, saved: &[&str]) {
    if userinfo(url).is_some() {
        return;
    }
    let Some(address) = authority(url) else {
        return;
    };
    let login = own
        .into_iter()
        .chain(saved.iter().copied())
        .filter(|old| authority(old).as_deref() == Some(address.as_str()))
        .find_map(|old| userinfo(old).map(|range| &old[range]));
    if let (Some(login), Some(start)) = (login, url.find("://")) {
        url.insert_str(start + 3, login);
    }
}

/// Why a saved camera's login may not go to an address it was not saved for.
pub(crate) const NOT_THE_SAVED_ADDRESS: &str =
    "This is not the camera's saved address: enter the camera's password to use it here.";

fn has_saved_password(camera: &CameraConfig) -> bool {
    nonempty(camera.password_b64.as_deref())
        || redact_passwords(&mut serde_json::to_value(camera).unwrap_or(Value::Null))
}

/// `camera.test` of `url` for the saved camera `stored`, with no password
/// given: the URL, username and `password_b64` to connect with, as saving
/// the camera with this URL and `username` would store them. Refused when
/// the saved password would go to an address the camera was not saved with.
pub(crate) fn login_for_test(
    stored: &CameraConfig,
    url: &str,
    username: Option<&str>,
) -> Result<(String, Option<String>, Option<String>), String> {
    let username = username.filter(|name| !name.is_empty()).map(str::to_owned);
    if userinfo(url).is_some() {
        // A login typed into the URL is the one to test.
        return Ok((url.to_owned(), username, None));
    }
    let mut probe = stored.clone();
    probe.url = url.to_owned();
    probe.username = username;
    let request = serde_json::json!({ "username": probe.username });
    keep_stored_login(&mut probe, stored, &request);
    let current = serde_json::to_value(stored).map_err(|e| e.to_string())?;
    if nonempty(probe.password_b64.as_deref())
        && moves_stored_credentials(&current, &serde_json::json!({ "url": url }), &request)
    {
        return Err(NOT_THE_SAVED_ADDRESS.into());
    }
    Ok((probe.url, probe.username, probe.password_b64))
}

/// The saved camera `stored`'s login for asking the device at `host` (an
/// address typed or found, no port) for its streams, with `username` as
/// typed: the saved password with it (else the login saved in the camera's
/// URL). `None` when there is none to use. Refused when a saved password
/// exists and `host` is none of the camera's addresses.
pub(crate) fn login_for_device(
    stored: &CameraConfig,
    host: &str,
    username: Option<&str>,
) -> Result<Option<(String, String)>, String> {
    let current = serde_json::to_value(stored).map_err(|e| e.to_string())?;
    let known = hosts(&current)
        .iter()
        .any(|address| host_name(address) == host.trim().to_ascii_lowercase());
    if !known {
        return if has_saved_password(stored) {
            Err(NOT_THE_SAVED_ADDRESS.into())
        } else {
            Ok(None)
        };
    }
    let mut probe = stored.clone();
    probe.username = username.filter(|name| !name.is_empty()).map(str::to_owned);
    let request = serde_json::json!({ "username": probe.username });
    keep_stored_login(&mut probe, stored, &request);
    Ok(crate::onvif_events::credentials(&probe).map(|login| (login.username, login.password)))
}

/// A redacted URL submitted unchanged means "keep the stored credentials".
/// New URLs and explicitly supplied userinfo win. Streams match by id so
/// reordering them cannot transfer one stream's credentials to another.
pub(crate) fn preserve_url_credentials(current: &Value, changes: &mut Value) {
    match (current, changes) {
        (Value::String(old), Value::String(new)) => {
            if userinfo(old).is_some() && *new == without_userinfo(old) {
                *new = old.clone();
            }
        }
        (Value::Object(old), Value::Object(new)) => {
            for (key, value) in new {
                if let Some(stored) = old.get(key) {
                    preserve_url_credentials(stored, value);
                }
            }
        }
        (Value::Array(old), Value::Array(new)) => {
            for (index, value) in new.iter_mut().enumerate() {
                let stored = match value.get("id") {
                    Some(id) => old.iter().find(|item| item.get("id") == Some(id)),
                    None => old.get(index),
                };
                if let Some(stored) = stored {
                    preserve_url_credentials(stored, value);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn security_redaction_preserves_noncredential_url_bytes_and_handles_incomplete_urls() {
        for (original, redacted) in [
            (
                "rtsp://u:p%40ss@[::1]:8554/live?x=a@b#part",
                "rtsp://[::1]:8554/live?x=a@b#part",
            ),
            ("http://user:secret@", "http://"),
            ("rtsp://user@camera/live", "rtsp://camera/live"),
            ("file:///tmp/a@b.mp4", "file:///tmp/a@b.mp4"),
            ("/dev/video0", "/dev/video0"),
        ] {
            assert_eq!(without_userinfo(original), redacted);
        }
        let usb = crate::pipeline::capture::tests::mf_address();
        assert_eq!(without_userinfo(&usb), usb);
        let mut camera = json!({"url":"rtsp://u:p@cam/main"});
        assert!(redact_passwords(&mut camera));
        let mut camera = json!({"url":"rtsp://u@cam/main"});
        assert!(!redact_passwords(&mut camera));
    }

    #[test]
    fn an_address_is_the_same_with_or_without_its_schemes_own_port() {
        let one = |url: &str| hosts(&json!({ "url": url }));
        assert_eq!(one("rtsp://CAM:554/a"), one("rtsp://cam/b"));
        assert_eq!(one("http://cam:80/onvif"), one("http://cam/onvif"));
        assert_eq!(one("rtsp://[::1]:554/a"), one("rtsp://[::1]/a"));
        assert_ne!(one("rtsp://cam:8554/a"), one("rtsp://cam/a"));
        assert_ne!(one("rtsp://cam:5554/a"), one("rtsp://cam/a"));
        assert_ne!(one("http://cam:554/a"), one("http://cam/a"));
        assert_eq!(host_name("[fe80::1]:80"), "fe80::1");
        assert_eq!(host_name("cam:8000"), "cam");
        assert_eq!(host_name("cam"), "cam");
    }

    #[test]
    fn local_replies_say_whether_a_password_is_saved_and_nothing_more() {
        let camera = json!({"id": "a", "username": "admin", "password_b64": "c2VjcmV0",
                            "url": "rtsp://u:p@cam/main"});
        for method in ["camera.add", "camera.update", "camera.discovery.add"] {
            let mut reply = camera.clone();
            redact_reply(method, &mut reply);
            assert_eq!(
                reply,
                json!({"id": "a", "username": "admin", "has_password": true, "url": "rtsp://cam/main"})
            );
        }
        let mut listed = json!([camera, {"id": "b", "password_b64": null, "url": "/dev/video0"}]);
        redact_reply("camera.list", &mut listed);
        assert_eq!(listed[0]["has_password"], true);
        assert_eq!(
            listed[1],
            json!({"id": "b", "has_password": false, "url": "/dev/video0"})
        );
        let mut other = json!({"password_b64": "x"});
        redact_reply("camera.status_all", &mut other);
        assert_eq!(other, json!({"password_b64": "x"}));
    }

    #[test]
    fn security_a_saved_login_is_offered_for_the_cameras_own_addresses_only() {
        let mut camera = CameraConfig::new("Gate", "rtsp://10.0.0.5:554/main");
        camera.username = Some("admin".into());
        camera.password_b64 = Some("c2VjcmV0".into());
        camera.onvif = Some(nw_core::camera::OnvifEndpoint {
            device_url: "http://10.0.0.5:8000/onvif/device_service".into(),
            events_url: None,
            ptz_url: None,
            allow_password_text: false,
        });
        assert_eq!(
            login_for_device(&camera, "10.0.0.5", Some("admin")),
            Ok(Some(("admin".into(), "secret".into())))
        );
        assert_eq!(
            login_for_device(&camera, "10.0.0.6", Some("admin")),
            Err(NOT_THE_SAVED_ADDRESS.into())
        );
        // The username cleared: no saved password goes with it.
        assert_eq!(login_for_device(&camera, "10.0.0.5", None), Ok(None));
        assert_eq!(
            login_for_test(&camera, "rtsp://10.0.0.5/sub", Some("admin")),
            Ok((
                "rtsp://10.0.0.5/sub".into(),
                Some("admin".into()),
                Some("c2VjcmV0".into())
            ))
        );
        assert_eq!(
            login_for_test(&camera, "rtsp://10.0.0.6/sub", Some("admin")),
            Err(NOT_THE_SAVED_ADDRESS.into())
        );
        // A login typed into the URL is tested as it is, anywhere.
        assert_eq!(
            login_for_test(&camera, "rtsp://u:p@10.0.0.6/sub", None),
            Ok(("rtsp://u:p@10.0.0.6/sub".into(), None, None))
        );

        // An older camera with its login in the URL.
        let legacy = CameraConfig::new("Old", "rtsp://admin:p%40ss@10.0.0.7/main");
        assert_eq!(
            login_for_device(&legacy, "10.0.0.7", None),
            Ok(Some(("admin".into(), "p@ss".into())))
        );
        assert_eq!(
            login_for_device(&legacy, "10.0.0.8", None),
            Err(NOT_THE_SAVED_ADDRESS.into())
        );
        assert_eq!(
            login_for_test(&legacy, "rtsp://10.0.0.7/sub", None),
            Ok(("rtsp://admin:p%40ss@10.0.0.7/sub".into(), None, None))
        );
        assert_eq!(
            login_for_test(&legacy, "rtsp://10.0.0.8/sub", None),
            Ok(("rtsp://10.0.0.8/sub".into(), None, None))
        );
        // A camera without a login is checked anywhere, with none.
        let open = CameraConfig::new("Open", "rtsp://10.0.0.9/main");
        assert_eq!(login_for_device(&open, "10.0.0.10", None), Ok(None));
    }

    #[test]
    fn security_stream_credentials_survive_reordering_but_do_not_override_new_urls() {
        let stored = json!({"streams":[
            {"id":"a","url":"rtsp://a:first@cam/a"},
            {"id":"b","url":"rtsp://b:second@cam/b"}
        ]});
        let mut reordered = json!({"streams":[
            {"id":"b","url":"rtsp://cam/b"}, {"id":"a","url":"rtsp://cam/a"}
        ]});
        preserve_url_credentials(&stored, &mut reordered);
        assert_eq!(reordered["streams"][0]["url"], stored["streams"][1]["url"]);
        assert_eq!(reordered["streams"][1]["url"], stored["streams"][0]["url"]);
        let mut changed = json!({"streams":[
            {"id":"a","url":"rtsp://new:new-password@cam/a"},
            {"id":"b","url":"rtsp://different-camera/b"}
        ]});
        let expected = changed.clone();
        preserve_url_credentials(&stored, &mut changed);
        assert_eq!(changed, expected);
    }
}
