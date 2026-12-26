//! What a request changed in the configuration, as audit entries: the
//! configuration as JSON before and after it ran, compared.
//!
//! Cameras are matched by id, users by name; every other setting is
//! compared by its leaf path (`recording.segment_minutes`), arrays as one
//! value. Window layout the desktop saves as it is moved or resized is left
//! out. Secrets never appear: see [`super::redact`].

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use super::redact::{join, redact_value};
use super::{Action, Caller, NewEntry};

/// Most entries one request writes; the rest are counted in one more.
pub const MAX_ENTRIES_PER_CHANGE: usize = 50;

/// Top-level keys that are not compared as settings: compared on their own
/// (cameras, accounts), window layout saved on every move or resize (`wall`,
/// `ui`, `desktop`), or managed by the recorder itself.
const NOT_SETTINGS: &[&str] = &[
    "cameras",
    "cameras_over_limit",
    "accounts",
    "wall",
    "ui",
    "desktop",
    "version",
];

/// Settings the recorder keeps for itself: each recording location's
/// identity marker (`crate::storage_guard`).
const MANAGED: &[&str] = &["recording.storage_ids"];

fn managed(path: &str) -> bool {
    MANAGED.iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// Camera fields left out: the wall layout places cameras.
const CAMERA_LAYOUT: &[&str] = &["wall_position"];

/// The entries for the change from `before` to `after` (two
/// serializations of `AppConfig`), made by `caller`.
pub fn entries(caller: &Caller, before: &Value, after: &Value) -> Vec<NewEntry> {
    let mut out = Vec::new();
    accounts(caller, before, after, &mut out);
    cameras(caller, before, after, &mut out);
    settings(caller, before, after, &mut out);
    if out.len() > MAX_ENTRIES_PER_CHANGE {
        let more = out.len() - MAX_ENTRIES_PER_CHANGE;
        out.truncate(MAX_ENTRIES_PER_CHANGE);
        out.push(NewEntry::new(
            caller,
            Action::SettingChanged,
            "(more)",
            json!({ "count": more }),
            true,
        ));
    }
    out
}

fn accounts(caller: &Caller, before: &Value, after: &Value, out: &mut Vec<NewEntry>) {
    let users = |config: &Value| -> BTreeMap<String, Value> {
        config
            .pointer("/accounts/users")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|user| {
                let name = user.get("username")?.as_str()?;
                Some((name.to_ascii_lowercase(), user.clone()))
            })
            .collect()
    };
    let (old, new) = (users(before), users(after));
    let name = |user: &Value| user["username"].as_str().unwrap_or_default().to_owned();
    for (key, user) in &new {
        match old.get(key) {
            None => out.push(NewEntry::new(
                caller,
                Action::UserCreated,
                name(user),
                json!({ "role": user["role"], "cameras": user["cameras"] }),
                true,
            )),
            Some(was) => {
                let mut details = Map::new();
                for field in ["role", "cameras"] {
                    if was[field] != user[field] {
                        details.insert(
                            field.into(),
                            json!({ "old": was[field], "new": user[field] }),
                        );
                    }
                }
                // The password itself (salt, hash, rounds) is only compared.
                if was["password"] != user["password"] {
                    details.insert("password_reset".into(), json!(true));
                }
                if !details.is_empty() {
                    out.push(NewEntry::new(
                        caller,
                        Action::UserChanged,
                        name(user),
                        Value::Object(details),
                        true,
                    ));
                }
            }
        }
    }
    for (key, user) in &old {
        if !new.contains_key(key) {
            out.push(NewEntry::new(
                caller,
                Action::UserDeleted,
                name(user),
                Value::Null,
                true,
            ));
        }
    }
    // Directory users are made at sign-in; an admin can only remove one.
    let directory_users = |config: &Value| -> Vec<String> {
        config
            .pointer("/accounts/directory_users")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|user| Some(user.get("username")?.as_str()?.to_lowercase()))
            .collect()
    };
    let remaining = directory_users(after);
    for name in directory_users(before) {
        if !remaining.contains(&name) {
            out.push(NewEntry::new(
                caller,
                Action::UserDeleted,
                name,
                json!({ "source": "directory" }),
                true,
            ));
        }
    }
    // Single sign-on users likewise.
    let oidc_users = |config: &Value| -> Vec<String> {
        config
            .pointer("/accounts/oidc_users")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|user| Some(user.get("username")?.as_str()?.to_lowercase()))
            .collect()
    };
    let remaining = oidc_users(after);
    for name in oidc_users(before) {
        if !remaining.contains(&name) {
            out.push(NewEntry::new(
                caller,
                Action::UserDeleted,
                name,
                json!({ "source": "oidc" }),
                true,
            ));
        }
    }
    // And SAML users.
    let saml_users = |config: &Value| -> Vec<String> {
        config
            .pointer("/accounts/saml_users")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|user| Some(user.get("username")?.as_str()?.to_lowercase()))
            .collect()
    };
    let remaining = saml_users(after);
    for name in saml_users(before) {
        if !remaining.contains(&name) {
            out.push(NewEntry::new(
                caller,
                Action::UserDeleted,
                name,
                json!({ "source": "saml" }),
                true,
            ));
        }
    }
    let enabled = |config: &Value| config.pointer("/accounts/enabled").and_then(Value::as_bool);
    let (was, now) = (
        enabled(before).unwrap_or(false),
        enabled(after).unwrap_or(false),
    );
    if was != now {
        out.push(NewEntry::new(
            caller,
            Action::SignInRequirementChanged,
            "accounts.enabled",
            json!({ "old": was, "new": now }),
            true,
        ));
    }
}

/// Cameras by id: running ones and those held over the camera limit (a
/// camera moving between the two is not a change).
fn camera_map(config: &Value) -> BTreeMap<String, Map<String, Value>> {
    ["cameras", "cameras_over_limit"]
        .iter()
        .filter_map(|key| config.get(*key).and_then(Value::as_array))
        .flatten()
        .filter_map(|camera| {
            let mut fields = camera.as_object()?.clone();
            for layout in CAMERA_LAYOUT {
                fields.remove(*layout);
            }
            Some((fields.get("id")?.as_str()?.to_owned(), fields))
        })
        .collect()
}

fn cameras(caller: &Caller, before: &Value, after: &Value, out: &mut Vec<NewEntry>) {
    let (old, new) = (camera_map(before), camera_map(after));
    let name = |fields: &Map<String, Value>, id: &str| {
        fields
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .unwrap_or(id)
            .to_owned()
    };
    for (id, camera) in &new {
        match old.get(id) {
            None => {
                // Its main settings; nested ones (recording, motion…) are
                // their defaults or what the dialog chose, and long.
                let fields: Map<String, Value> = camera
                    .iter()
                    .filter(|(_, value)| !value.is_object() && !value.is_array())
                    .map(|(key, value)| (key.clone(), redact_value(&join("cameras", key), value)))
                    .collect();
                out.push(NewEntry::new(
                    caller,
                    Action::CameraAdded,
                    name(camera, id),
                    json!({ "camera_id": id, "fields": fields }),
                    true,
                ));
            }
            Some(was) => {
                let (mut old_leaves, mut new_leaves) = (BTreeMap::new(), BTreeMap::new());
                for (key, value) in was {
                    leaves(key, value, &mut old_leaves);
                }
                for (key, value) in camera {
                    leaves(key, value, &mut new_leaves);
                }
                let changed = changed_leaves(&old_leaves, &new_leaves);
                if changed.is_empty() {
                    continue;
                }
                let changed: Map<String, Value> = changed
                    .into_iter()
                    .map(|(path, old, new)| {
                        let at = join("cameras", &path);
                        let details = json!({
                            "old": redact_value(&at, &old),
                            "new": redact_value(&at, &new),
                        });
                        (path, details)
                    })
                    .collect();
                out.push(NewEntry::new(
                    caller,
                    Action::CameraChanged,
                    name(camera, id),
                    json!({ "camera_id": id, "changed": changed }),
                    true,
                ));
            }
        }
    }
    for (id, camera) in &old {
        if !new.contains_key(id) {
            out.push(NewEntry::new(
                caller,
                Action::CameraRemoved,
                name(camera, id),
                json!({ "camera_id": id }),
                true,
            ));
        }
    }
}

/// The sections a saved configuration leaves out while they are at their
/// defaults (`skip_serializing_if`), by JSON pointer, with those defaults.
/// A parent comes before the sections inside it. A section added to the
/// configuration with `skip_serializing_if` belongs here too.
fn omitted_sections() -> [(&'static str, Value); 9] {
    fn default_of<T: Default + serde::Serialize>() -> Value {
        serde_json::to_value(T::default()).unwrap_or_default()
    }
    [
        ("/exports", default_of::<crate::config::ExportsConfig>()),
        (
            "/exports/watermark",
            default_of::<crate::export::watermark::WatermarkConfig>(),
        ),
        (
            "/recording/archive",
            default_of::<crate::config::ArchiveConfig>(),
        ),
        (
            "/recording/retention_target",
            default_of::<crate::config::RetentionTargetConfig>(),
        ),
        ("/alerts", default_of::<crate::alerts::AlertsConfig>()),
        ("/mqtt", default_of::<crate::mqtt::MqttConfig>()),
        ("/restream", default_of::<crate::restream::RestreamConfig>()),
        (
            "/plugins",
            default_of::<crate::plugin_host::PluginsConfig>(),
        ),
        (
            "/daily_proof",
            default_of::<crate::recording::proof::DailyProofConfig>(),
        ),
    ]
}

/// `config` with each section it leaves out at its defaults written out in
/// full. Otherwise the first change in such a section (turning the export
/// watermark on writes `exports`) would list its other values as changed
/// from nothing. A section that is written is never mixed with defaults.
fn with_omitted_sections(config: &Value) -> Value {
    let mut config = config.clone();
    for (pointer, default) in omitted_sections() {
        let Some((parent, key)) = pointer.rsplit_once('/') else {
            continue;
        };
        let parent = if parent.is_empty() {
            Some(&mut config)
        } else {
            config.pointer_mut(parent)
        };
        if let Some(fields) = parent.and_then(Value::as_object_mut) {
            fields.entry(key).or_insert(default);
        }
    }
    config
}

fn settings(caller: &Caller, before: &Value, after: &Value, out: &mut Vec<NewEntry>) {
    let collect = |config: &Value| {
        let config = with_omitted_sections(config);
        let mut found = BTreeMap::new();
        for (key, value) in config.as_object().into_iter().flatten() {
            if !NOT_SETTINGS.contains(&key.as_str()) {
                leaves(key, value, &mut found);
            }
        }
        found.retain(|path, _| !managed(path));
        found
    };
    let (old, new) = (collect(before), collect(after));
    for (path, old, new) in changed_leaves(&old, &new) {
        let details = json!({
            "old": redact_value(&path, &old),
            "new": redact_value(&path, &new),
        });
        out.push(NewEntry::new(
            caller,
            Action::SettingChanged,
            path,
            details,
            true,
        ));
    }
}

/// `value`'s leaves by dotted path under `path`: objects are walked into,
/// anything else (arrays too) is one leaf.
fn leaves(path: &str, value: &Value, found: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(fields) if !fields.is_empty() => {
            for (key, value) in fields {
                leaves(&join(path, key), value, found);
            }
        }
        other => {
            found.insert(path.to_owned(), other.clone());
        }
    }
}

/// Paths whose value differs (missing on one side counts as null).
fn changed_leaves(
    old: &BTreeMap<String, Value>,
    new: &BTreeMap<String, Value>,
) -> Vec<(String, Value, Value)> {
    let mut paths: Vec<&String> = old.keys().chain(new.keys()).collect();
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter_map(|path| {
            let was = old.get(path).cloned().unwrap_or(Value::Null);
            let now = new.get(path).cloned().unwrap_or(Value::Null);
            (was != now).then(|| (path.clone(), was, now))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{LocalUser, PasswordHash, Role};
    use crate::config::AppConfig;

    fn caller() -> Caller {
        Caller {
            actor: "ann".into(),
            source: String::new(),
            label: None,
        }
    }

    fn json_of(config: &AppConfig) -> Value {
        serde_json::to_value(config).unwrap()
    }

    fn camera(id: &str, url: &str) -> nw_core::camera::CameraConfig {
        let mut camera = nw_core::camera::CameraConfig::new(id, url);
        camera.id = id.into();
        camera
    }

    fn summary(entries: &[NewEntry]) -> Vec<(&'static str, String)> {
        entries
            .iter()
            .map(|e| (e.action.code(), e.target.clone()))
            .collect()
    }

    #[test]
    fn settings_record_their_path_old_and_new_value_but_not_window_layout() {
        let before = AppConfig::default();
        let mut after = before.clone();
        after.recording.segment_minutes = 7;
        after.audit.retention_days = 30;
        after.wall.rows = 4;
        after.ui.theme = "light".into();
        after.version += 1;
        after
            .recording
            .storage_ids
            .insert("/srv/recordings".into(), "marker-id".into());
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(
            summary(&entries),
            [
                ("setting_changed", "audit.retention_days".to_owned()),
                ("setting_changed", "recording.segment_minutes".to_owned()),
            ]
        );
        assert_eq!(entries[1].details["old"], before.recording.segment_minutes);
        assert_eq!(entries[1].details["new"], 7);
        assert_eq!(entries[1].actor, "ann");
        assert!(entries.iter().all(|e| e.ok));
    }

    /// Turning the export watermark on, and a camera's own choice, are
    /// recorded like any other setting and camera change.
    #[test]
    fn the_export_watermark_settings_are_recorded() {
        let mut before = AppConfig::default();
        before.cameras.push(camera("cam-1", "rtsp://192.0.2.5/1"));
        let mut after = before.clone();
        after.exports.watermark.enabled = true;
        after.cameras[0].watermark = nw_core::camera::WatermarkMode::Off;
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(
            summary(&entries),
            [
                ("camera_changed", "cam-1".to_owned()),
                ("setting_changed", "exports.watermark.enabled".to_owned()),
            ]
        );
        assert_eq!(entries[0].details["changed"]["watermark"]["new"], "off");
        assert_eq!(entries[1].details["old"], false);
        assert_eq!(entries[1].details["new"], true);
    }

    /// Regression: the first watermark change wrote the `exports` section,
    /// which a configuration leaves out while it is at its defaults, and the
    /// other values in it (`exports.keep_days` and the watermark's corner
    /// and opacity) were logged as changed from nothing.
    #[test]
    fn a_section_first_written_logs_only_what_changed_in_it() {
        let before = AppConfig::default();
        assert!(
            json_of(&before).get("exports").is_none(),
            "the section is left out while it is at its defaults"
        );
        let mut after = before.clone();
        after.exports.watermark.enabled = true;
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(
            summary(&entries),
            [("setting_changed", "exports.watermark.enabled".to_owned())]
        );
        // And back: the section is left out again, nothing else changed.
        let back = super::entries(&caller(), &json_of(&after), &json_of(&before));
        assert_eq!(
            summary(&back),
            [("setting_changed", "exports.watermark.enabled".to_owned())]
        );
        assert_eq!(back[0].details["new"], false);

        // Other sections left out at their defaults behave the same.
        let mut archived = before.clone();
        archived.recording.archive.enabled = true;
        let archive_entries = super::entries(&caller(), &json_of(&before), &json_of(&archived));
        assert_eq!(
            summary(&archive_entries),
            [("setting_changed", "recording.archive.enabled".to_owned())]
        );
    }

    /// Filling in the defaults hides nothing: a real `keep_days` change is
    /// still logged, with its real old and new values, whether the section
    /// appears, disappears or stays.
    #[test]
    fn real_keep_days_changes_are_still_logged() {
        let default = AppConfig::default();
        let mut kept = default.clone();
        kept.exports.keep_days = 30;
        let mut kept_and_marked = kept.clone();
        kept_and_marked.exports.watermark.enabled = true;
        let mut marked = default.clone();
        marked.exports.watermark.enabled = true;

        for (before, after, old, new) in [
            (&default, &kept, 0, 30),
            (&kept, &default, 30, 0),
            (&kept_and_marked, &marked, 30, 0),
            (&marked, &kept_and_marked, 0, 30),
        ] {
            let entries = entries(&caller(), &json_of(before), &json_of(after));
            assert_eq!(
                summary(&entries),
                [("setting_changed", "exports.keep_days".to_owned())]
            );
            assert_eq!(entries[0].details["old"], old);
            assert_eq!(entries[0].details["new"], new);
        }
        // Both at once: both logged.
        let entries = entries(&caller(), &json_of(&default), &json_of(&kept_and_marked));
        assert_eq!(
            summary(&entries),
            [
                ("setting_changed", "exports.keep_days".to_owned()),
                ("setting_changed", "exports.watermark.enabled".to_owned()),
            ]
        );
    }

    #[test]
    fn secret_settings_are_redacted() {
        let before = AppConfig::default();
        let mut after = before.clone();
        after.mqtt.host = "broker.local".into();
        after.mqtt.username = "nw-broker-user".into();
        after.mqtt.password = "mqtt-secret".into();
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        let text = serde_json::to_string(&summary(&entries)).unwrap()
            + &entries
                .iter()
                .map(|e| e.details.to_string())
                .collect::<String>();
        assert!(
            !text.contains("mqtt-secret") && !text.contains("nw-broker-user"),
            "{text}"
        );
        let password = entries
            .iter()
            .find(|e| e.target == "mqtt.password")
            .unwrap();
        // A default MQTT section is not saved: it is compared as its
        // defaults, an empty password.
        assert_eq!(password.details, json!({"old": "", "new": "[redacted]"}));
        let host = entries.iter().find(|e| e.target == "mqtt.host").unwrap();
        assert_eq!(host.details["new"], "broker.local");
    }

    /// The restreaming section is left out while at its defaults: its first
    /// change logs only what changed, and its login never reaches the log.
    #[test]
    fn the_first_restreaming_change_logs_only_what_changed_without_the_login() {
        let before = AppConfig::default();
        let mut after = before.clone();
        after.restream.enabled = true;
        after.restream.port = 9554;
        after.restream.access.username = "tv-user".into();
        after.restream.access.password_ha1 = crate::restream::config::password_ha1("tv-user", "pw");
        after.restream.streams = vec![json!({"id": "a", "name": "Shop", "access": {
            "mode": "own", "username": "tv-user", "password_ha1":
            after.restream.access.password_ha1}})];
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(
            summary(&entries),
            [
                ("setting_changed", "restream.access.password_ha1".to_owned()),
                ("setting_changed", "restream.access.username".to_owned()),
                ("setting_changed", "restream.enabled".to_owned()),
                ("setting_changed", "restream.port".to_owned()),
                ("setting_changed", "restream.streams".to_owned()),
            ]
        );
        let text = entries
            .iter()
            .map(|e| e.details.to_string())
            .collect::<String>();
        assert!(
            !text.contains("tv-user") && !text.contains(&after.restream.access.password_ha1),
            "{text}"
        );
    }

    #[test]
    fn cameras_added_changed_and_removed_name_what_changed_without_credentials() {
        let mut before = AppConfig::default();
        before
            .cameras
            .push(camera("cam-1", "rtsp://u:old-secret@192.0.2.5/1"));
        before.cameras.push(camera("cam-2", "rtsp://192.0.2.6/1"));
        let mut after = before.clone();
        after.cameras[0].url = "rtsp://u:new-secret@192.0.2.7/1".into();
        after.cameras[0].password_b64 = Some("bmV3LXNlY3JldA==".into());
        after.cameras[0].wall_position = Some(nw_core::camera::WallPosition {
            page: 0,
            row: 1,
            col: 1,
            row_span: 1,
            col_span: 1,
        });
        after.cameras.remove(1);
        let mut added = camera("cam-3", "rtsp://admin:add-secret@192.0.2.8/1");
        added.name = "Yard".into();
        added.username = Some("admin".into());
        after.cameras.push(added);
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(
            summary(&entries),
            [
                ("camera_changed", "cam-1".to_owned()),
                ("camera_added", "Yard".to_owned()),
                ("camera_removed", "cam-2".to_owned()),
            ]
        );
        let changed = &entries[0].details["changed"];
        assert_eq!(entries[0].details["camera_id"], "cam-1");
        assert_eq!(changed["url"]["old"], "rtsp://192.0.2.5/1");
        assert_eq!(changed["url"]["new"], "rtsp://192.0.2.7/1");
        assert_eq!(changed["password_b64"]["new"], "[redacted]");
        assert!(
            changed.get("wall_position").is_none(),
            "layout is not a change"
        );
        assert_eq!(entries[1].details["fields"]["username"], "[redacted]");
        assert_eq!(entries[2].details, json!({"camera_id": "cam-2"}));
        let text: String = entries.iter().map(|e| e.details.to_string()).collect();
        for secret in [
            "old-secret",
            "new-secret",
            "bmV3LXNlY3JldA==",
            "add-secret",
            "admin",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        // Moving between running and held over the limit is no change.
        let mut held = before.clone();
        let moved = held.cameras.remove(1);
        held.cameras_over_limit.push(moved);
        assert!(super::entries(&caller(), &json_of(&before), &json_of(&held)).is_empty());
    }

    #[test]
    fn users_created_changed_and_deleted_never_show_the_password() {
        let user = |name: &str, role: Role| LocalUser {
            username: name.into(),
            role,
            cameras: vec![],
            password: PasswordHash {
                salt: format!("{name}-salt"),
                hash: format!("{name}-hash"),
                iterations: 1,
            },
            two_step: None,
        };
        let mut before = AppConfig::default();
        before.accounts.users = vec![user("root", Role::Admin), user("guard", Role::Viewer)];
        let mut after = before.clone();
        after.accounts.enabled = true;
        after.accounts.users[1].role = Role::Operator;
        after.accounts.users[1].password.hash = "guard-hash-2".into();
        after.accounts.users.remove(0);
        after.accounts.users.push(user("op", Role::Operator));
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(
            summary(&entries),
            [
                ("user_changed", "guard".to_owned()),
                ("user_created", "op".to_owned()),
                ("user_deleted", "root".to_owned()),
                ("sign_in_requirement_changed", "accounts.enabled".to_owned()),
            ]
        );
        assert_eq!(
            entries[0].details,
            json!({"role": {"old": "viewer", "new": "operator"}, "password_reset": true})
        );
        assert_eq!(
            entries[1].details,
            json!({"role": "operator", "cameras": []})
        );
        assert_eq!(entries[3].details, json!({"old": false, "new": true}));
        let text: String = entries.iter().map(|e| e.details.to_string()).collect();
        assert!(!text.contains("salt") && !text.contains("hash"), "{text}");
    }

    #[test]
    fn removing_a_directory_user_is_recorded() {
        use crate::accounts::directory::DirectoryUser;
        use crate::accounts::Role;
        let directory_user = |name: &str| DirectoryUser {
            username: format!("directory:{name}"),
            dn: format!("CN={name},DC=example,DC=com"),
            role: Role::Viewer,
            cameras: vec![],
            two_step: None,
        };
        let mut before = AppConfig::default();
        before.accounts.directory_users = vec![directory_user("ann"), directory_user("bob")];
        let mut after = before.clone();
        after.accounts.directory_users.remove(0);
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(
            summary(&entries),
            [("user_deleted", "directory:ann".to_owned())]
        );
        assert_eq!(entries[0].details, json!({"source": "directory"}));
    }

    #[test]
    fn removing_a_single_sign_on_user_is_recorded() {
        use crate::accounts::oidc::OidcUser;
        use crate::accounts::Role;
        let user = |name: &str| OidcUser {
            username: format!("oidc:{name}"),
            issuer: "https://idp.example.com".into(),
            subject: format!("sub-{name}"),
            display_name: String::new(),
            email: String::new(),
            role: Role::Viewer,
            cameras: vec![],
            two_step: None,
        };
        let mut before = AppConfig::default();
        before.accounts.oidc_users = vec![user("ann"), user("bob")];
        let mut after = before.clone();
        after.accounts.oidc_users.remove(1);
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(summary(&entries), [("user_deleted", "oidc:bob".to_owned())]);
        assert_eq!(entries[0].details, json!({"source": "oidc"}));
        // Nothing about the subject or tokens.
        assert!(!entries[0].details.to_string().contains("sub-"));
    }

    #[test]
    fn removing_a_saml_user_is_recorded() {
        use crate::accounts::saml::SamlUser;
        use crate::accounts::Role;
        let user = |name: &str| SamlUser {
            username: format!("saml:{name}"),
            idp_entity_id: "https://idp.example.com".into(),
            name_id: format!("nameid-{name}"),
            display_name: String::new(),
            email: String::new(),
            role: Role::Viewer,
            cameras: vec![],
            two_step: None,
        };
        let mut before = AppConfig::default();
        before.accounts.saml_users = vec![user("ann"), user("bob")];
        let mut after = before.clone();
        after.accounts.saml_users.remove(1);
        let entries = entries(&caller(), &json_of(&before), &json_of(&after));
        assert_eq!(summary(&entries), [("user_deleted", "saml:bob".to_owned())]);
        assert_eq!(entries[0].details, json!({"source": "saml"}));
        assert!(!entries[0].details.to_string().contains("nameid-"));
    }

    #[test]
    fn many_changes_at_once_are_capped_with_a_count() {
        let mut before = json!({});
        let mut after = json!({});
        for n in 0..60 {
            before[format!("k{n:02}")] = json!(0);
            after[format!("k{n:02}")] = json!(1);
        }
        let entries = entries(&caller(), &before, &after);
        assert_eq!(entries.len(), MAX_ENTRIES_PER_CHANGE + 1);
        let more = entries.last().unwrap();
        assert_eq!(more.target, "(more)");
        assert_eq!(more.details, json!({"count": 10}));
    }

    #[test]
    fn nothing_changed_records_nothing() {
        let config = json_of(&AppConfig::default());
        assert!(entries(&caller(), &config, &config).is_empty());
    }
}
