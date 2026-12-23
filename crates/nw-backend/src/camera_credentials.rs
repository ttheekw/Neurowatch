//! Camera responses hide stored passwords, including URL userinfo and the
//! values of credential parameters in a camera address's query or fragment
//! (`?password=…`, `&token=…`, which become [`HIDDEN_VALUE`]). Preserve the
//! exact rest of each URL so a portal edit can safely round-trip it.
//!
//! The same holds for local clients (the desktop, `neurowatch` commands):
//! `camera.list`, `camera.add`, `camera.update` and `camera.discovery.add`
//! answer `has_password` instead of the password, and an edit that leaves the
//! password out keeps it. An address sent back with [`HIDDEN_VALUE`] where a
//! parameter's value was keeps the stored value, for the same address only.
//! Checking a saved camera again (`camera.test`, `camera.discovery.detect`,
//! `camera.discovery.profiles`) names it by `camera_id`; its saved login is
//! used only for the address it was saved for.
//!
//! Only answers change: the saved settings, and what recording and live view
//! use, keep every address as it was entered.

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

/// What a credential parameter's value becomes in an answer. Plain letters,
/// so no client or URL parser re-encodes it on its way back.
pub(crate) const HIDDEN_VALUE: &str = "REDACTED";

/// Why an address sent back with [`HIDDEN_VALUE`] cannot be saved or tested.
pub(crate) const HIDDEN_VALUE_NOT_SAVED: &str =
    "The camera address still contains REDACTED where a hidden password or token was, \
     and none is saved for this address: type the value in its place.";

/// The query and fragment of a network address (one with a host), whose
/// `name=value` pairs may carry credentials. Local paths, `file:` URLs and
/// USB camera addresses (whose device paths hold `?`, `#` and `&`) have none.
fn parameter_parts(url: &str) -> Vec<Range<usize>> {
    let Some((scheme, _)) = url.split_once("://") else {
        return Vec::new();
    };
    if scheme.eq_ignore_ascii_case("file")
        || !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    {
        return Vec::new();
    }
    if authority(url).is_none() {
        return Vec::new();
    }
    let start = scheme.len() + 3;
    let Some(after_authority) = url[start..]
        .find(['/', '?', '#'])
        .map(|index| start + index)
    else {
        return Vec::new();
    };
    let fragment = url[after_authority..]
        .find('#')
        .map(|index| after_authority + index);
    let path_end = fragment.unwrap_or(url.len());
    let mut parts = Vec::new();
    if let Some(query) = url[after_authority..path_end].find('?') {
        parts.push(after_authority + query + 1..path_end);
    }
    if let Some(fragment) = fragment {
        parts.push(fragment + 1..url.len());
    }
    parts
}

/// A parameter name as it is matched: percent escapes decoded, ASCII lower
/// case, `-` and `_` left out (so `API-Key`, `api_key` and `apikey` match).
fn parameter_name(raw: &str) -> String {
    let mut decoded = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let escaped = match tail.get(..2) {
            Some(hex) if byte == b'%' && hex.iter().all(u8::is_ascii_hexdigit) => {
                std::str::from_utf8(hex)
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            }
            _ => None,
        };
        match escaped {
            Some(value) => {
                decoded.push(value);
                rest = tail.get(2..).unwrap_or_default();
            }
            None => {
                decoded.push(byte);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&decoded)
        .chars()
        .filter(|c| !matches!(c, '-' | '_'))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whether a parameter called `name` ([`parameter_name`]) carries a
/// password, token or key. Short words must match whole (`pass`, not
/// `bypass`); longer ones may end a name (`admin_password`, `access_token`,
/// `X-Api-Key`, `client_secret`). Hiding one too many is the safe side: an
/// edit sent back unchanged keeps it.
fn is_secret_parameter(name: &str) -> bool {
    const WHOLE: &[&str] = &["pass", "auth", "key", "sig"];
    const ENDINGS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "passcode",
        "pwd",
        "token",
        "secret",
        "apikey",
        "authkey",
        "secretkey",
        "privatekey",
        "authorization",
        "signature",
    ];
    WHOLE.contains(&name) || ENDINGS.iter().any(|ending| name.ends_with(ending))
}

/// Each credential parameter of `url`'s query and fragment, in order: its
/// matched name and the byte range of its value (maybe empty). A part is a
/// list of `name=value` pairs split at `&` or `;`.
fn secret_parameters(url: &str) -> Vec<(String, Range<usize>)> {
    let mut found = Vec::new();
    for part in parameter_parts(url) {
        let mut at = part.start;
        for pair in url[part.clone()].split(['&', ';']) {
            if let Some((name, value)) = pair.split_once('=') {
                let name = parameter_name(name);
                if is_secret_parameter(&name) {
                    let value_start = at + pair.len() - value.len();
                    found.push((name, value_start..at + pair.len()));
                }
            }
            at += pair.len() + 1;
        }
    }
    found
}

/// `url` with each credential parameter's value replaced by
/// [`HIDDEN_VALUE`], every other byte as it was; and whether any of those
/// values was not empty.
fn hide_secret_parameters(url: &str) -> (String, bool) {
    let mut hidden = url.to_owned();
    let mut any = false;
    for (_, value) in secret_parameters(url).into_iter().rev() {
        if !value.is_empty() {
            any = true;
            hidden.replace_range(value, HIDDEN_VALUE);
        }
    }
    (hidden, any)
}

/// A camera address as a client sees it: no userinfo, and no credential
/// parameter values. For text that is not one camera address (an error
/// message, the audit log), the same, word by word.
pub(crate) fn redact_url(url: &str) -> String {
    hide_secret_parameters(&without_userinfo(url)).0
}

/// Whether the field `key` of a camera's settings holds an address
/// (`url`, `sub_url`, a stream's `url`, the ONVIF `device_url`, …).
fn is_url_field(key: &str) -> bool {
    key == "url" || key.ends_with("_url")
}

/// `text` as an answer shows it, and whether a password was hidden from it:
/// userinfo is removed from any text; an address field (`url_field`) also
/// has its credential parameters hidden.
fn redact_text(text: &str, url_field: bool) -> (String, bool) {
    let userinfo_password = userinfo(text).is_some_and(|range| {
        text[range.start..range.end - 1]
            .split_once(':')
            .is_some_and(|(_, password)| !password.is_empty())
    });
    let text = without_userinfo(text);
    if !url_field {
        return (text, userinfo_password);
    }
    let (text, parameter) = hide_secret_parameters(&text);
    (text, userinfo_password || parameter)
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
/// of theirs and receive its password. Credential parameters in an address
/// (`?password=…`) need no check here: their hidden values are put back
/// only for the same `host[:port]` ([`keep_stored_login`]).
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
    // the new host. A camera stored with a user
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

/// Leave the portal's editable username, but never return a password, URL
/// userinfo or the value of a credential parameter in an address. Return
/// whether any password was stored: in the login fields, in an address's
/// userinfo, or as a credential parameter's value (each is a saved secret a
/// client keeps by sending the answer back). Local non-admin callers also
/// remove the username field; the portal exposes only this flag.
pub(crate) fn redact_passwords(camera: &mut Value) -> bool {
    redact_secrets(camera, true)
}

/// [`redact_passwords`], hiding credential parameters only if `parameters`.
fn redact_secrets(camera: &mut Value, parameters: bool) -> bool {
    fn visit(value: &mut Value, parameters: bool, url_field: bool) -> bool {
        match value {
            Value::Object(fields) => {
                let mut has_password = fields
                    .remove("password_b64")
                    .and_then(|value| value.as_str().map(|text| !text.is_empty()))
                    .unwrap_or(false);
                for (key, value) in fields.iter_mut() {
                    has_password |= visit(value, parameters, is_url_field(key));
                }
                has_password
            }
            Value::Array(items) => {
                let mut has_password = false;
                for item in items {
                    has_password |= visit(item, parameters, false);
                }
                has_password
            }
            Value::String(text) => {
                let (redacted, has_password) = redact_text(text, parameters && url_field);
                *text = redacted;
                has_password
            }
            _ => false,
        }
    }
    visit(camera, parameters, false)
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
///   it was saved for;
/// * whatever the login fields say, an address whose credential parameter
///   comes back as [`HIDDEN_VALUE`] gets the saved value back, from the same
///   address only ([`restore_secret_parameters`]); a value typed in its
///   place, or the parameter removed, wins. Err when there is none to put
///   back.
///
/// Whether the result sends the saved password to another host is for
/// [`moves_stored_credentials`] to say.
pub(crate) fn keep_stored_login(
    camera: &mut CameraConfig,
    stored: &CameraConfig,
    request: &Value,
) -> Result<(), String> {
    restore_secret_parameters(camera, stored)?;
    if request.get("username").is_none() {
        camera.username.clone_from(&stored.username);
    }
    let new_password = nonempty(request.get("password_b64").and_then(Value::as_str));
    let cleared = nonempty(stored.username.as_deref()) && !nonempty(camera.username.as_deref());
    if cleared {
        camera.password_b64 = None;
        return Ok(());
    }
    if !new_password {
        camera.password_b64.clone_from(&stored.password_b64);
        restore_url_logins(camera, stored);
    }
    Ok(())
}

/// Every address saved for `camera`: its main, grid and listed streams and
/// its ONVIF services.
fn saved_addresses(camera: &CameraConfig) -> Vec<&str> {
    let onvif = camera.onvif.iter().flat_map(|onvif| {
        std::iter::once(onvif.device_url.as_str())
            .chain(onvif.events_url.as_deref())
            .chain(onvif.ptz_url.as_deref())
    });
    std::iter::once(camera.url.as_str())
        .chain(camera.sub_url.as_deref())
        .chain(camera.streams.iter().map(|stream| stream.url.as_str()))
        .chain(onvif)
        .collect()
}

/// A new address has no stored credential values to put back.
pub(crate) fn validate_new_address(url: &str) -> Result<(), String> {
    if secret_parameters(url)
        .iter()
        .any(|(_, value)| &url[value.clone()] == HIDDEN_VALUE)
    {
        return Err(HIDDEN_VALUE_NOT_SAVED.into());
    }
    Ok(())
}

/// Check every address before saving a new camera.
pub(crate) fn validate_new_camera(camera: &CameraConfig) -> Result<(), String> {
    saved_addresses(camera)
        .into_iter()
        .try_for_each(validate_new_address)
}

/// Put the saved value back into each of `camera`'s addresses whose
/// credential parameter came back as [`HIDDEN_VALUE`]: the field's own
/// stored address first, then any stored address of the same
/// `host[:port]`. Never one from another host.
fn restore_secret_parameters(
    camera: &mut CameraConfig,
    stored: &CameraConfig,
) -> Result<(), String> {
    let saved = saved_addresses(stored);
    restore_secret_parameter(&mut camera.url, Some(&stored.url), &saved)?;
    if let Some(sub_url) = camera.sub_url.as_mut() {
        restore_secret_parameter(sub_url, stored.sub_url.as_deref(), &saved)?;
    }
    for stream in &mut camera.streams {
        let own = stored
            .streams
            .iter()
            .find(|old| old.id == stream.id)
            .map(|old| old.url.as_str());
        restore_secret_parameter(&mut stream.url, own, &saved)?;
    }
    if let Some(onvif) = camera.onvif.as_mut() {
        let old = stored.onvif.as_ref();
        restore_secret_parameter(
            &mut onvif.device_url,
            old.map(|old| old.device_url.as_str()),
            &saved,
        )?;
        if let Some(url) = onvif.events_url.as_mut() {
            restore_secret_parameter(url, old.and_then(|old| old.events_url.as_deref()), &saved)?;
        }
        if let Some(url) = onvif.ptz_url.as_mut() {
            restore_secret_parameter(url, old.and_then(|old| old.ptz_url.as_deref()), &saved)?;
        }
    }
    Ok(())
}

/// [`restore_secret_parameters`] for one address `url`. The n-th parameter
/// of a name gets the n-th value of that name from the first stored
/// address (of the same `host[:port]`) that has one.
fn restore_secret_parameter(
    url: &mut String,
    own: Option<&str>,
    saved: &[&str],
) -> Result<(), String> {
    let parameters = secret_parameters(url);
    if !parameters
        .iter()
        .any(|(_, value)| &url[value.clone()] == HIDDEN_VALUE)
    {
        return Ok(());
    }
    let address = authority(url);
    let candidates = own
        .into_iter()
        .chain(saved.iter().copied())
        .filter(|old| address.is_some() && authority(old) == address)
        .map(|old| (old, secret_parameters(old)))
        .collect::<Vec<_>>();
    let mut restored = url.clone();
    for (index, (name, value)) in parameters.iter().enumerate().rev() {
        if &url[value.clone()] != HIDDEN_VALUE {
            continue;
        }
        let nth = parameters
            .iter()
            .take(index)
            .filter(|(other, _)| other == name)
            .count();
        let saved_value = candidates.iter().find_map(|(old, parameters)| {
            parameters
                .iter()
                .filter(|(other, _)| other == name)
                .nth(nth)
                .map(|(_, range)| &old[range.clone()])
        });
        match saved_value {
            Some(saved_value) => restored.replace_range(value.clone(), saved_value),
            None => return Err(HIDDEN_VALUE_NOT_SAVED.into()),
        }
    }
    *url = restored;
    Ok(())
}

/// `url` as `camera.test` of the saved camera `stored` connects to it: each
/// credential parameter sent back as [`HIDDEN_VALUE`] with its saved value,
/// for an address of the camera only.
pub(crate) fn url_for_test(stored: &CameraConfig, url: &str) -> Result<String, String> {
    let mut url = url.to_owned();
    restore_secret_parameter(&mut url, None, &saved_addresses(stored))?;
    Ok(url)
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

/// Whether asking a device for its streams could send a saved password:
/// one in the login fields or in an address's userinfo. Credential
/// parameters are left out: they are never sent to ask a device, so a
/// camera whose only secret is one may be checked at another address.
fn has_saved_password(camera: &CameraConfig) -> bool {
    nonempty(camera.password_b64.as_deref())
        || redact_secrets(
            &mut serde_json::to_value(camera).unwrap_or(Value::Null),
            false,
        )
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
    let url = url_for_test(stored, url)?;
    if userinfo(&url).is_some() {
        // A login typed into the URL is the one to test.
        return Ok((url, username, None));
    }
    let mut probe = stored.clone();
    probe.url.clone_from(&url);
    probe.username = username;
    let request = serde_json::json!({ "username": probe.username });
    keep_stored_login(&mut probe, stored, &request)?;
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
    keep_stored_login(&mut probe, stored, &request)?;
    Ok(crate::onvif_events::credentials(&probe).map(|login| (login.username, login.password)))
}

/// A redacted URL submitted unchanged (as [`redact_passwords`] answered it:
/// without userinfo, credential parameters as [`HIDDEN_VALUE`]) means "keep
/// the stored credentials". New URLs and explicitly supplied userinfo or
/// parameter values win; a changed address of the same host keeps hidden
/// parameter values through [`keep_stored_login`]. Streams match by id so
/// reordering them cannot transfer one stream's credentials to another.
pub(crate) fn preserve_url_credentials(current: &Value, changes: &mut Value) {
    fn visit(current: &Value, changes: &mut Value, url_field: bool) {
        match (current, changes) {
            (Value::String(old), Value::String(new)) => {
                if *new != *old && *new == redact_text(old, url_field).0 {
                    *new = old.clone();
                }
            }
            (Value::Object(old), Value::Object(new)) => {
                for (key, value) in new {
                    if let Some(stored) = old.get(key) {
                        visit(stored, value, is_url_field(key));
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
                        visit(stored, value, false);
                    }
                }
            }
            _ => {}
        }
    }
    visit(current, changes, false);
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
    fn security_credential_parameters_are_hidden_and_every_other_byte_kept() {
        for (original, redacted) in [
            (
                "rtsp://cam/live?channel=1&subtype=0&password=pw&stream=main",
                "rtsp://cam/live?channel=1&subtype=0&password=REDACTED&stream=main",
            ),
            (
                "rtsp://u:p@cam:554/a?pwd=x%26y&pass=p&passwd=q",
                "rtsp://cam:554/a?pwd=REDACTED&pass=REDACTED&passwd=REDACTED",
            ),
            (
                "http://cam?token=t&auth=a&apikey=k&api_key=k&secret=s&access_token=t",
                "http://cam?token=REDACTED&auth=REDACTED&apikey=REDACTED&api_key=REDACTED\
                 &secret=REDACTED&access_token=REDACTED",
            ),
            // Any case, `-` or `_`, percent escapes and a longer name ending
            // in a credential word.
            (
                "https://[fe80::1]:8443/s?Password=a&API-KEY=b&pass%77ord=c&%50WD=d\
                 &X-Auth-Token=e&client_secret=f&adminPwd=g",
                "https://[fe80::1]:8443/s?Password=REDACTED&API-KEY=REDACTED\
                 &pass%77ord=REDACTED&%50WD=REDACTED&X-Auth-Token=REDACTED\
                 &client_secret=REDACTED&adminPwd=REDACTED",
            ),
            // A fragment's parameters too; a value may hold `=`, `?` or `@`.
            (
                "http://cam/a?x=1#access_token=a=b?c@d&state=1",
                "http://cam/a?x=1#access_token=REDACTED&state=1",
            ),
            (
                "rtsp://cam/a?channel=1;token=a%3Bb&&token=c;flag;#pwd=d;state=1&auth=e",
                "rtsp://cam/a?channel=1;token=REDACTED&&token=REDACTED;flag;#pwd=REDACTED;state=1&auth=REDACTED",
            ),
            // Nothing to hide: empty values, names alone, other parameters.
            (
                "rtsp://cam/a?password=&token&bypass=1&keyframe=2&passive=3&user=admin",
                "rtsp://cam/a?password=&token&bypass=1&keyframe=2&passive=3&user=admin",
            ),
            (
                "rtsp://cam/password=x/token=y",
                "rtsp://cam/password=x/token=y",
            ),
            // No host: local files and devices are left as they are.
            (
                "file:///tmp/a?password=x.mp4",
                "file:///tmp/a?password=x.mp4",
            ),
            ("/srv/clip?token=x.mp4", "/srv/clip?token=x.mp4"),
            ("/dev/video0", "/dev/video0"),
        ] {
            assert_eq!(redact_url(original), redacted, "{original}");
        }
        let usb = crate::pipeline::capture::tests::mf_address();
        assert_eq!(redact_url(&usb), usb);
        let mut camera = json!({"url": usb.clone(), "streams": [{"id": "1", "url": usb.clone()}]});
        assert!(!redact_passwords(&mut camera));
        assert_eq!(camera["url"], usb);
        assert_eq!(camera["streams"][0]["url"], usb);
    }

    #[test]
    fn a_credential_parameter_is_a_saved_password_in_every_address_field() {
        let mut camera = json!({
            "url": "rtsp://cam/main?channel=1&token=main-secret",
            "sub_url": "rtsp://cam/sub?channel=1&subtype=1",
            "streams": [{"id": "s", "url": "rtsp://cam/s?pwd=stream-secret"}],
            "onvif": {"device_url": "http://cam/onvif/device_service?auth=onvif-secret",
                      "events_url": null},
            "notes": "rtsp://u:note-login@cam/x?token=typed-note",
        });
        assert!(redact_passwords(&mut camera));
        assert!(!camera.to_string().contains("-secret"), "{camera}");
        assert!(!camera.to_string().contains("note-login"), "{camera}");
        assert_eq!(camera["url"], "rtsp://cam/main?channel=1&token=REDACTED");
        assert_eq!(camera["sub_url"], "rtsp://cam/sub?channel=1&subtype=1");
        assert_eq!(camera["streams"][0]["url"], "rtsp://cam/s?pwd=REDACTED");
        assert_eq!(
            camera["onvif"]["device_url"],
            "http://cam/onvif/device_service?auth=REDACTED"
        );
        // Text that is not an address field loses a login, nothing more.
        assert_eq!(camera["notes"], "rtsp://cam/x?token=typed-note");

        let has = |camera: Value| {
            let mut camera = camera;
            redact_passwords(&mut camera)
        };
        assert!(has(json!({"url": "rtsp://cam/a?password=x"})));
        assert!(has(json!({"streams": [{"url": "rtsp://cam/a?apikey=x"}]})));
        assert!(!has(json!({"url": "rtsp://cam/a?password=&channel=1"})));
        assert!(!has(json!({"url": "rtsp://cam/a?channel=1&subtype=0"})));
        assert!(!has(json!({"notes": "http://cam/?token=x"})));
        // As local answers say it.
        let mut reply = json!({"id": "q", "url": "rtsp://cam/a?token=t"});
        redact_reply("camera.update", &mut reply);
        assert_eq!(
            reply,
            json!({"id": "q", "url": "rtsp://cam/a?token=REDACTED", "has_password": true})
        );
    }

    fn query_camera() -> CameraConfig {
        let mut camera = CameraConfig::new(
            "Gate",
            "rtsp://cam:554/main?channel=1;token=t1&token=t2#token=t3;state=1",
        );
        camera.sub_url = Some("rtsp://cam/sub?channel=1&subtype=1&pwd=s%26b".into());
        camera.streams = vec![
            nw_core::camera::CameraStream {
                id: "a".into(),
                name: "A".into(),
                url: "rtsp://cam/a?password=first".into(),
                width: None,
                height: None,
            },
            nw_core::camera::CameraStream {
                id: "b".into(),
                name: "B".into(),
                url: "rtsp://cam/b?password=second".into(),
                width: None,
                height: None,
            },
        ];
        camera
    }

    /// `camera` as a client gets it back.
    fn as_answered(camera: &CameraConfig) -> CameraConfig {
        let mut value = serde_json::to_value(camera).unwrap();
        redact_camera(&mut value);
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn security_hidden_parameters_keep_their_saved_values_for_the_same_address_only() {
        let stored = query_camera();
        let shown = as_answered(&stored);
        assert_eq!(
            shown.url,
            "rtsp://cam:554/main?channel=1;token=REDACTED&token=REDACTED#token=REDACTED;state=1"
        );
        let keep = |mut camera: CameraConfig, request: Value| {
            keep_stored_login(&mut camera, &stored, &request).map(|()| camera)
        };

        // Sent back unchanged: the stored addresses, byte for byte.
        let kept = keep(shown.clone(), json!({})).unwrap();
        assert_eq!(kept.url, stored.url);
        assert_eq!(kept.sub_url, stored.sub_url);
        assert_eq!(kept.streams, stored.streams);

        // Streams reordered keep their own values (matched by id).
        let mut reordered = shown.clone();
        reordered.streams.reverse();
        let kept = keep(reordered, json!({})).unwrap();
        assert_eq!(kept.streams[0].url, "rtsp://cam/b?password=second");
        assert_eq!(kept.streams[1].url, "rtsp://cam/a?password=first");

        // Another path or parameters on the same host (its scheme's port
        // written or not): the hidden values are kept, the rest as sent.
        let mut changed = shown.clone();
        changed.url =
            "rtsp://CAM/live?token=REDACTED;stream=main&token=typed#token=REDACTED".into();
        changed.sub_url = Some("rtsp://cam/sub?subtype=1".into());
        let kept = keep(changed, json!({})).unwrap();
        assert_eq!(
            kept.url,
            "rtsp://CAM/live?token=t1;stream=main&token=typed#token=t3"
        );
        assert_eq!(kept.sub_url.as_deref(), Some("rtsp://cam/sub?subtype=1"));

        // A new login typed in, or the username cleared, changes nothing
        // about the address's own parameters.
        let typed = keep(
            shown.clone(),
            json!({"username": "admin", "password_b64": "bmV3"}),
        )
        .unwrap();
        assert_eq!(typed.url, stored.url);
        let cleared = keep(shown.clone(), json!({"username": ""})).unwrap();
        assert_eq!(cleared.sub_url, stored.sub_url);

        // Another host, or a parameter the camera never had: refused, never
        // stored or sent as REDACTED.
        for url in [
            "rtsp://elsewhere/main?channel=1&token=REDACTED",
            "rtsp://cam:8554/main?token=REDACTED",
            "rtsp://cam/main?apikey=REDACTED",
            "rtsp://cam/main?token=a;token=b&token=c;token=REDACTED",
        ] {
            let mut moved = shown.clone();
            moved.url = url.into();
            assert_eq!(
                keep(moved, json!({})).map(|camera| camera.url),
                Err(HIDDEN_VALUE_NOT_SAVED.to_owned()),
                "{url}"
            );
        }
    }

    #[test]
    fn security_a_saved_camera_is_tested_with_its_hidden_parameters_at_its_own_address_only() {
        let stored = query_camera();
        assert_eq!(
            login_for_test(&stored, "rtsp://cam/main?token=REDACTED", None),
            Ok(("rtsp://cam/main?token=t1".into(), None, None))
        );
        assert_eq!(
            url_for_test(
                &stored,
                "rtsp://cam/main?token=REDACTED;token=REDACTED#state=1&token=REDACTED"
            ),
            Ok("rtsp://cam/main?token=t1;token=t2#state=1&token=t3".into())
        );
        assert_eq!(
            url_for_test(&stored, "rtsp://cam/b?password=REDACTED&pwd=REDACTED"),
            Ok("rtsp://cam/b?password=first&pwd=s%26b".into())
        );
        assert_eq!(
            url_for_test(&stored, "rtsp://u:p@cam/b?channel=1"),
            Ok("rtsp://u:p@cam/b?channel=1".into())
        );
        assert_eq!(
            login_for_test(&stored, "rtsp://other/main?token=REDACTED", None),
            Err(HIDDEN_VALUE_NOT_SAVED.into())
        );
        // Parameters are never sent to ask a device for its streams, so a
        // camera whose only secret is one may be checked anywhere.
        assert_eq!(login_for_device(&stored, "10.0.0.20", None), Ok(None));
    }

    #[test]
    fn new_addresses_require_real_credential_values() {
        for url in [
            "rtsp://cam/a?channel=1;token=REDACTED",
            "http://cam/a#x=1&API%2DKEY=REDACTED;state=1",
            "rtsp://cam/a?pass=typed;pass=REDACTED",
        ] {
            assert_eq!(
                validate_new_address(url),
                Err(HIDDEN_VALUE_NOT_SAVED.into())
            );
        }
        for url in [
            "rtsp://cam/a?token=real;channel=REDACTED&bypass=REDACTED",
            "rtsp://cam/a?token=REDACTED-extra",
            "rtsp://cam/a?token=",
            "rtsp://cam/token=REDACTED",
            "/srv/clip?token=REDACTED",
            "/srv/clip://dir?token=REDACTED",
            "file://localhost/clip?token=REDACTED",
            "/dev/video0",
            r"mfvideo:\\?\usb#token=REDACTED;auth=REDACTED",
        ] {
            assert_eq!(validate_new_address(url), Ok(()), "{url}");
        }
    }

    #[test]
    fn security_portal_round_trip_keeps_hidden_parameters_unless_the_address_changes() {
        let stored = serde_json::to_value(query_camera()).unwrap();
        let mut shown = stored.clone();
        redact_camera(&mut shown);
        let mut unchanged = shown.clone();
        preserve_url_credentials(&stored, &mut unchanged);
        assert_eq!(unchanged["url"], stored["url"]);
        assert_eq!(unchanged["sub_url"], stored["sub_url"]);
        assert_eq!(unchanged["streams"], stored["streams"]);
        // An explicit value or another address is left as sent (a changed
        // address of the same host is for `keep_stored_login`).
        let mut changed = shown.clone();
        changed["url"] = json!("rtsp://cam:554/main?channel=1&token=new&token=REDACTED");
        changed["sub_url"] = json!("rtsp://cam/sub?channel=1&subtype=1&pwd=typed");
        let expected = changed.clone();
        preserve_url_credentials(&stored, &mut changed);
        assert_eq!(changed["url"], expected["url"]);
        assert_eq!(changed["sub_url"], expected["sub_url"]);
        // Text that is not an address field is compared as it was answered.
        let notes = json!({"notes": "see http://u:p@cam/?token=t"});
        let mut sent = json!({"notes": "see http://cam/?token=t"});
        preserve_url_credentials(&notes, &mut sent);
        assert_eq!(sent, notes);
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
