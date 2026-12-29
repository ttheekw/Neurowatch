//! What the web portal may change about restreaming.
//!
//! The portal sets up the cameras' restreaming (on or off, and its login),
//! the combined streams, and what the web shows of those without a graphics
//! card. Where the recorder listens (its address and
//! port, and the host put in the addresses) is set only in the app on the
//! recorder's computer.
//!
//! Restreaming asks for no login by default, and listens on every network
//! interface. That is the choice of someone at the recorder; from the web,
//! nothing may be opened to the network without a login: restreaming is
//! switched on only with one set, and a stream is never set to need none.
//! What was already so on the recorder may stay so.

use serde_json::{json, Map, Value};

use crate::restream::config::RestreamConfig;
use crate::restream::streams::{self, LoginMode};

/// Restreaming's methods, for an owner or admin.
pub const METHODS: [&str; 5] = [
    "restream.get",
    "restream.update",
    "restream.add_stream",
    "restream.update_stream",
    "restream.remove_stream",
];

const NOT_FROM_PORTAL: &str = "this request is not allowed from the web portal";
const LISTENING: &str = "Where restreaming listens (its address and port) cannot be changed from \
     the web portal. Change it in the NeuroWatch app on the recorder's computer";
const NEEDS_LOGIN: &str =
    "Set a user name and password for restreaming first: without them, anyone on the recorder's \
     network could watch these cameras";
const STREAM_NEEDS_LOGIN: &str =
    "A stream that needs no login can only be set up in the NeuroWatch app on the recorder's computer";

/// What of a combined stream the portal sets. Not its place on the
/// desktop's video wall.
const STREAM_FIELDS: [&str; 12] = [
    "name",
    "kind",
    "path",
    "access",
    "width",
    "height",
    "fps",
    "codec",
    "inactivity_secs",
    "enlarged",
    "show_names",
    "cameras",
];

/// The portal's request `method` as the recorder runs it, beside the
/// settings `saved` now.
pub fn request(
    method: &str,
    params: &Map<String, Value>,
    saved: &RestreamConfig,
) -> Result<Map<String, Value>, String> {
    match method {
        "restream.get" => Ok(Map::new()),
        "restream.update" => update(params, saved),
        "restream.add_stream" => Ok(object(json!({"stream": stream(params, false)?}))),
        "restream.update_stream" => {
            let id = id(params)?;
            let open_already = streams::read(&saved.streams)
                .iter()
                .filter(|entry| entry.id == id)
                .filter_map(|entry| entry.stream.as_ref().ok())
                .any(|stream| stream.access.mode == LoginMode::None);
            Ok(object(
                json!({"id": id, "stream": stream(params, open_already)?}),
            ))
        }
        "restream.remove_stream" => Ok(object(json!({"id": id(params)?}))),
        _ => Err(NOT_FROM_PORTAL.to_owned()),
    }
}

fn update(
    params: &Map<String, Value>,
    saved: &RestreamConfig,
) -> Result<Map<String, Value>, String> {
    let sent = params
        .get("config")
        .and_then(Value::as_object)
        .ok_or("Invalid restreaming settings: expected an object")?;
    if ["bind_address", "port", "advertise_host"]
        .iter()
        .any(|field| sent.contains_key(*field))
    {
        return Err(LISTENING.to_owned());
    }
    let enabled = match sent.get("enabled") {
        None => saved.enabled,
        Some(value) => value.as_bool().ok_or("Invalid restreaming settings")?,
    };
    let login = match sent
        .get("access")
        .and_then(|access| access.get("require_login"))
    {
        None => saved.access.require_login,
        Some(value) => value.as_bool().ok_or("Invalid restreaming settings")?,
    };
    let open_already = saved.enabled && !saved.access.require_login;
    if enabled && !login && !open_already {
        return Err(NEEDS_LOGIN.to_owned());
    }
    let mut config = Map::new();
    for field in ["enabled", "access", "web_picture"] {
        if let Some(value) = sent.get(field) {
            config.insert(field.to_owned(), value.clone());
        }
    }
    Ok(object(json!({ "config": config })))
}

/// The stream a request sends, with only the portal's fields.
fn stream(params: &Map<String, Value>, open_already: bool) -> Result<Map<String, Value>, String> {
    let sent = params
        .get("stream")
        .and_then(Value::as_object)
        .ok_or("Invalid combined stream: expected an object")?;
    let mode = sent.get("access").and_then(|access| access.get("mode"));
    if mode.is_some_and(|mode| mode == "none") && !open_already {
        return Err(STREAM_NEEDS_LOGIN.to_owned());
    }
    Ok(STREAM_FIELDS
        .iter()
        .filter_map(|field| Some(((*field).to_owned(), sent.get(*field)?.clone())))
        .collect())
}

fn id(params: &Map<String, Value>) -> Result<String, String> {
    params
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| (1..=128).contains(&id.len()))
        .map(str::to_owned)
        .ok_or_else(|| "Missing 'id'".to_owned())
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(enabled: bool, require_login: bool) -> RestreamConfig {
        let mut config = RestreamConfig {
            enabled,
            ..RestreamConfig::default()
        };
        config.access.require_login = require_login;
        config
    }

    fn ask(method: &str, params: Value, saved: &RestreamConfig) -> Result<Value, String> {
        request(method, params.as_object().unwrap(), saved).map(Value::Object)
    }

    #[test]
    fn restreaming_is_switched_on_from_the_web_only_with_a_login() {
        let on = json!({"config": {"enabled": true}});
        let off = saved(false, false);
        assert_eq!(
            ask("restream.update", on.clone(), &off).unwrap_err(),
            NEEDS_LOGIN
        );
        // A login already set, or set with it, is enough.
        ask("restream.update", on, &saved(false, true)).unwrap();
        let with_login = json!({"config": {"enabled": true, "access":
            {"require_login": true, "username": "tv", "password": "pw"}}});
        assert_eq!(
            ask("restream.update", with_login.clone(), &off).unwrap(),
            with_login
        );
        // Nor is the login of what runs taken away.
        let no_login = json!({"config": {"access": {"require_login": false}}});
        assert_eq!(
            ask("restream.update", no_login, &saved(true, true)).unwrap_err(),
            NEEDS_LOGIN
        );
        // What the recorder's own user opened can still be changed or stopped.
        for enabled in [true, false] {
            let same = json!({"config": {"enabled": enabled}});
            ask("restream.update", same, &saved(true, false)).unwrap();
        }
        // Not a yes or no: never read as one.
        let odd = json!({"config": {"enabled": "true"}});
        assert!(ask("restream.update", odd, &off).is_err());
    }

    #[test]
    fn where_it_listens_is_not_changed_from_the_web() {
        for field in ["bind_address", "port", "advertise_host"] {
            let sent = json!({"config": {"enabled": false, field: "x"}});
            assert_eq!(
                ask("restream.update", sent, &saved(true, true)).unwrap_err(),
                LISTENING
            );
        }
    }

    #[test]
    fn a_stream_is_never_opened_without_a_login_from_the_web() {
        let sent = json!({"id": "a", "stream": {"access": {"mode": "none"}}});
        let mut config = saved(true, true);
        for method in ["restream.add_stream", "restream.update_stream"] {
            assert_eq!(
                ask(method, sent.clone(), &config).unwrap_err(),
                STREAM_NEEDS_LOGIN
            );
        }
        config.streams = vec![json!({"id": "a", "name": "Shop", "kind": "smart",
            "path": "shop", "access": {"mode": "none"}})];
        ask("restream.update_stream", sent.clone(), &config).unwrap();
        assert!(ask("restream.add_stream", sent, &config).is_err());
    }

    #[test]
    fn requests_keep_only_the_portals_own_fields() {
        let config = saved(false, true);
        let sent = json!({"id": "a", "extra": 1, "stream": {"name": "Shop", "kind": "smart",
            "cameras": ["c"], "show_names": false, "wall": {"shown": true}, "id": "b", "extra": 1}});
        let kept = json!({"name": "Shop", "kind": "smart", "cameras": ["c"], "show_names": false});
        assert_eq!(
            ask("restream.add_stream", sent.clone(), &config).unwrap(),
            json!({ "stream": kept })
        );
        assert_eq!(
            ask("restream.update_stream", sent.clone(), &config).unwrap(),
            json!({"id": "a", "stream": kept})
        );
        assert_eq!(
            ask("restream.remove_stream", sent.clone(), &config).unwrap(),
            json!({"id": "a"})
        );
        assert_eq!(ask("restream.get", sent, &config).unwrap(), json!({}));
        for method in ["restream.watch", "restream.place_tiles", "restream."] {
            assert_eq!(
                ask(method, json!({}), &config).unwrap_err(),
                NOT_FROM_PORTAL
            );
        }
    }

    #[test]
    fn what_the_web_shows_without_a_graphics_card_is_the_webs_to_set() {
        let sent = json!({"config": {"web_picture": "off"}});
        assert_eq!(
            ask("restream.update", sent.clone(), &saved(false, false)).unwrap(),
            sent
        );
    }
}
