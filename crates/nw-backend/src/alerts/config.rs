//! Alert settings (`config.json` `alerts`): where alerts go (channels) and
//! which events send them (rules).
//!
//! Channel secrets (a Telegram bot token, an ntfy access token, a webhook's
//! shared secret) are stored like camera passwords: in the private config
//! file only. `alerts.get` never returns them ([`AlertsConfig::masked`]); a
//! client sends [`KEPT_SECRET`] back to keep the stored one.

use nw_core::event::{EventKind, EventRecord, EventSource};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Stands for a stored secret in `alerts.get`, and keeps it in `alerts.set`.
pub const KEPT_SECRET: &str = "••••••••";
pub const MAX_CHANNELS: usize = 20;
pub const MAX_RULES: usize = 50;
pub const DEFAULT_NTFY_SERVER: &str = "https://ntfy.sh";
pub const DEFAULT_COOLDOWN_SEC: u32 = 60;
/// Most plugins one rule names.
pub const MAX_RULE_PLUGINS: usize = 64;
/// In a rule's `plugins`: any plugin that raises events.
pub const ANY_PLUGIN: &str = "*";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AlertsConfig {
    #[serde(default)]
    pub channels: Vec<AlertChannel>,
    #[serde(default)]
    pub rules: Vec<AlertRule>,
    /// The rules were moved to "event choices by source" (2026-11-28: plugin
    /// ids in `plugins`, no person/vehicle/animal/object kinds): done once,
    /// by [`migrate_document`]. A rule saved after that, with `motion`, means
    /// the camera's motion only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plugins_migrated: bool,
}

/// The kinds a rule may no longer name: what plugins find is chosen by plugin.
pub const REMOVED_KINDS: [&str; 4] = ["person", "vehicle", "animal", "object"];

/// Move saved rules to choices by source, before the typed configuration
/// loads (their old kinds no longer parse), once: [`AlertsConfig::plugins_migrated`].
///
/// - A rule naming `person`, `vehicle`, `animal` or `object` loses them and
///   takes any plugin (`plugins: ["*"]`).
/// - On the first run only, a rule naming `motion` also takes the Motion
///   plugin: `motion` meant every motion, the camera's or the plugin's, and
///   the plugin's now has its own choice.
///
/// `true` when the document changed (and is worth saving).
pub fn migrate_document(document: &mut Value) -> bool {
    let Some(alerts) = document.get_mut("alerts").and_then(Value::as_object_mut) else {
        return false;
    };
    let first_run = alerts.get("plugins_migrated") != Some(&Value::Bool(true));
    let mut changed = false;
    if let Some(rules) = alerts.get_mut("rules").and_then(Value::as_array_mut) {
        for rule in rules.iter_mut().filter_map(Value::as_object_mut) {
            let kinds = rule
                .get("kinds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let named = |name: &str| kinds.iter().any(|kind| kind == name);
            let removed = REMOVED_KINDS.iter().any(|name| named(name));
            let motion = first_run && named("motion");
            if !removed && !motion {
                continue;
            }
            let mut plugins: Vec<Value> = rule
                .get("plugins")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if removed {
                plugins = vec![json!(ANY_PLUGIN)];
            } else if !plugins
                .iter()
                .any(|p| p == ANY_PLUGIN || p == MOTION_PLUGIN)
            {
                plugins.push(json!(MOTION_PLUGIN));
            }
            let kept: Vec<Value> = kinds
                .into_iter()
                .filter(|kind| !REMOVED_KINDS.iter().any(|name| kind == name))
                .collect();
            rule.insert("kinds".into(), Value::Array(kept));
            rule.insert("plugins".into(), Value::Array(plugins));
            changed = true;
        }
    }
    if first_run {
        alerts.insert("plugins_migrated".into(), Value::Bool(true));
        changed = true;
    }
    changed
}

/// The Motion plugin's id (its manifest's, the `topic` of its events).
pub const MOTION_PLUGIN: &str = crate::plugin_host::legacy_motion::PLUGIN_ID;

/// Why `rules` (as a client sent them) cannot be used because they still name
/// a kind that plugins' events no longer have, in words a person can act on.
pub fn refuse_removed_kinds(rules: &Value) -> Result<(), String> {
    for rule in rules.as_array().into_iter().flatten() {
        let named = rule["kinds"].as_array().into_iter().flatten();
        if let Some(name) = named
            .filter_map(Value::as_str)
            .find(|name| REMOVED_KINDS.contains(name))
        {
            let rule_name = rule["name"].as_str().unwrap_or("A rule");
            return Err(format!(
                "{rule_name}: '{name}' is no longer a kind of event; choose the plugin that finds it"
            ));
        }
    }
    Ok(())
}

/// Somewhere alerts are sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertChannel {
    pub id: String,
    pub name: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// Send the event's saved picture too (webhook, ntfy, Telegram).
    #[serde(default)]
    pub attach_picture: bool,
    /// Export and send a short event clip (also send the picture when available).
    #[serde(default)]
    pub attach_clip: bool,
    #[serde(flatten)]
    pub target: ChannelTarget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChannelTarget {
    /// A notification on this computer's desktop (the NeuroWatch app shows it).
    Desktop,
    /// An HTTP POST of the alert as JSON; `secret` goes in `X-NeuroWatch-Token`.
    Webhook {
        url: String,
        #[serde(default)]
        secret: String,
    },
    /// A push notification through an ntfy server (`ntfy.sh` or your own).
    Ntfy {
        #[serde(default = "default_ntfy_server")]
        server: String,
        topic: String,
        #[serde(default)]
        token: String,
    },
    /// A Telegram message from your bot to a chat.
    Telegram { bot_token: String, chat_id: String },
}

/// Which events send alerts, when, and where.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertRule {
    pub id: String,
    pub name: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// Event kinds that fire it (the camera's own, and the recorder's and
    /// cloud's problems). `motion` is the camera's motion only: what a plugin
    /// raises is chosen in `plugins`. At least one kind or one plugin.
    #[serde(default)]
    pub kinds: Vec<EventKind>,
    /// Plugins whose alerts fire it: their manifest ids, or `"*"` for any
    /// plugin.
    #[serde(default)]
    pub plugins: Vec<String>,
    /// Cameras it watches; empty: every camera (and recorder-wide events).
    #[serde(default)]
    pub cameras: Vec<String>,
    /// When it is active, by the recorder's local clock; empty: always.
    #[serde(default)]
    pub schedule: Vec<AlertWindow>,
    /// After an alert, the same rule stays quiet this long for that camera.
    #[serde(default = "default_cooldown")]
    pub cooldown_sec: u32,
    /// Channel ids it sends to (at least one).
    pub channels: Vec<String>,
}

/// Days (Monday = 0) and a time of day; `end` before `start` runs overnight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertWindow {
    pub days: Vec<u8>,
    pub start: String,
    pub end: String,
}

fn enabled() -> bool {
    true
}
fn default_ntfy_server() -> String {
    DEFAULT_NTFY_SERVER.into()
}
fn default_cooldown() -> u32 {
    DEFAULT_COOLDOWN_SEC
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 60 && !name.chars().any(char::is_control)
}

/// An http(s) URL without credentials or fragments.
fn web_url(value: &str) -> Result<reqwest::Url, String> {
    let url =
        reqwest::Url::parse(value.trim()).map_err(|_| format!("'{value}' is not a web address"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("use an http:// or https:// address".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("put no user name or password in the address".into());
    }
    Ok(url)
}

impl ChannelTarget {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Webhook { .. } => "webhook",
            Self::Ntfy { .. } => "ntfy",
            Self::Telegram { .. } => "telegram",
        }
    }

    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Desktop => Ok(()),
            Self::Webhook { url, secret } => {
                web_url(url)?;
                if secret.chars().count() > 200 || secret.chars().any(char::is_control) {
                    return Err("the webhook secret is at most 200 printable characters".into());
                }
                Ok(())
            }
            Self::Ntfy {
                server,
                topic,
                token,
            } => {
                web_url(server)?;
                if topic.is_empty()
                    || topic.len() > 64
                    || !topic
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err("an ntfy topic is 1–64 letters, digits, - or _".into());
                }
                if token.len() > 200 || !token.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err("the ntfy access token is not valid".into());
                }
                Ok(())
            }
            Self::Telegram { bot_token, chat_id } => {
                let (number, rest) = bot_token.split_once(':').unwrap_or(("", ""));
                if number.is_empty()
                    || !number.bytes().all(|b| b.is_ascii_digit())
                    || rest.len() < 20
                    || rest.len() > 100
                    || !rest
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err(
                        "a Telegram bot token looks like 123456:ABC-… (from @BotFather)".into(),
                    );
                }
                let numeric = chat_id
                    .strip_prefix('-')
                    .unwrap_or(chat_id)
                    .bytes()
                    .all(|b| b.is_ascii_digit());
                let username = chat_id.strip_prefix('@').is_some_and(|name| {
                    (5..=32).contains(&name.len())
                        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                });
                if chat_id.is_empty() || chat_id.len() > 40 || !(numeric || username) {
                    return Err(
                        "a Telegram chat id is a number (e.g. -1001234) or @channelname".into(),
                    );
                }
                Ok(())
            }
        }
    }

    /// The same target with its secrets replaced by [`KEPT_SECRET`].
    fn masked(&self) -> Self {
        let hide = |secret: &str| {
            if secret.is_empty() {
                String::new()
            } else {
                KEPT_SECRET.to_owned()
            }
        };
        match self {
            Self::Desktop => Self::Desktop,
            Self::Webhook { url, secret } => Self::Webhook {
                url: url.clone(),
                secret: hide(secret),
            },
            Self::Ntfy {
                server,
                topic,
                token,
            } => Self::Ntfy {
                server: server.clone(),
                topic: topic.clone(),
                token: hide(token),
            },
            Self::Telegram { bot_token, chat_id } => Self::Telegram {
                bot_token: hide(bot_token),
                chat_id: chat_id.clone(),
            },
        }
    }

    /// Put back secrets a client left as [`KEPT_SECRET`] (same channel, same
    /// kind, same destination). A kept secret never goes to a new address:
    /// otherwise anyone allowed to edit a channel, a remote manager included,
    /// could point it elsewhere and receive the stored secret (security
    /// review 2026-11-20, finding 6). Telegram's address is fixed.
    fn restore(&mut self, stored: Option<&Self>) -> Result<(), String> {
        let keep = |secret: &mut String, old: Option<&String>| {
            if secret == KEPT_SECRET {
                *secret = old.cloned().unwrap_or_default();
            }
        };
        let moved = |secret: &String, what: &str| -> Result<(), String> {
            if secret == KEPT_SECRET {
                Err(format!("Enter the {what} again for the new address"))
            } else {
                Ok(())
            }
        };
        match (self, stored) {
            (
                Self::Webhook { url, secret },
                Some(Self::Webhook {
                    url: old_url,
                    secret: old,
                }),
            ) => {
                if url.trim() != old_url.trim() {
                    return moved(secret, "webhook's secret");
                }
                keep(secret, Some(old))
            }
            (Self::Webhook { secret, .. }, _) => keep(secret, None),
            (
                Self::Ntfy { server, token, .. },
                Some(Self::Ntfy {
                    server: old_server,
                    token: old,
                    ..
                }),
            ) => {
                if server.trim().trim_end_matches('/') != old_server.trim().trim_end_matches('/') {
                    return moved(token, "ntfy access token");
                }
                keep(token, Some(old))
            }
            (Self::Ntfy { token, .. }, _) => keep(token, None),
            (Self::Telegram { bot_token, .. }, Some(Self::Telegram { bot_token: old, .. })) => {
                keep(bot_token, Some(old))
            }
            (Self::Telegram { bot_token, .. }, _) => keep(bot_token, None),
            (Self::Desktop, _) => {}
        }
        Ok(())
    }
}

impl AlertsConfig {
    /// Why these settings cannot be used, or `Ok`.
    pub fn validate(&self) -> Result<(), String> {
        if self.channels.len() > MAX_CHANNELS || self.rules.len() > MAX_RULES {
            return Err(format!(
                "at most {MAX_CHANNELS} channels and {MAX_RULES} rules"
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for channel in &self.channels {
            if !valid_id(&channel.id) || !ids.insert(channel.id.as_str()) {
                return Err(format!(
                    "channel id '{}' is invalid or repeated",
                    channel.id
                ));
            }
            if !valid_name(&channel.name) {
                return Err("a channel name is 1–60 printable characters".into());
            }
            channel
                .target
                .validate()
                .map_err(|e| format!("{}: {e}", channel.name))?;
        }
        let mut rule_ids = std::collections::HashSet::new();
        for rule in &self.rules {
            if !valid_id(&rule.id) || !rule_ids.insert(rule.id.as_str()) {
                return Err(format!("rule id '{}' is invalid or repeated", rule.id));
            }
            if !valid_name(&rule.name) {
                return Err("a rule name is 1–60 printable characters".into());
            }
            if rule.kinds.is_empty() && rule.plugins.is_empty() {
                return Err(format!(
                    "{}: choose at least one kind of event or plugin",
                    rule.name
                ));
            }
            if rule.kinds.contains(&EventKind::Object) {
                return Err(format!(
                    "{}: 'object' is no longer a kind of event; choose the plugin that finds it",
                    rule.name
                ));
            }
            if rule.plugins.len() > MAX_RULE_PLUGINS
                || rule
                    .plugins
                    .iter()
                    .any(|id| id != ANY_PLUGIN && !crate::events::store::valid_plugin_id(id))
            {
                return Err(format!("{}: invalid plugin list", rule.name));
            }
            if rule.channels.is_empty() || rule.channels.iter().any(|id| !ids.contains(id.as_str()))
            {
                return Err(format!(
                    "{}: choose at least one existing channel",
                    rule.name
                ));
            }
            if rule.cameras.len() > 256
                || rule
                    .cameras
                    .iter()
                    .any(|id| id.is_empty() || id.len() > 128)
            {
                return Err(format!("{}: invalid camera list", rule.name));
            }
            if rule.cooldown_sec > 86_400 {
                return Err(format!("{}: the quiet time is at most a day", rule.name));
            }
            if rule.schedule.len() > 28 {
                return Err(format!("{}: at most 28 time windows", rule.name));
            }
            for window in &rule.schedule {
                let start = crate::recording::policy::minute_of_day(&window.start);
                let end = crate::recording::policy::minute_of_day(&window.end);
                if window.days.is_empty()
                    || window.days.iter().any(|day| *day > 6)
                    || start.is_err()
                    || end.is_err()
                    || start == end
                {
                    return Err(format!(
                        "{}: each time window needs days and different start and end times (HH:MM)",
                        rule.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// For clients: secrets replaced by [`KEPT_SECRET`].
    pub fn masked(&self) -> Self {
        let mut masked = self.clone();
        for channel in &mut masked.channels {
            channel.target = channel.target.masked();
        }
        masked
    }

    /// `changes` (a client's full settings) with secrets left as
    /// [`KEPT_SECRET`] taken from `self`, validated. Settings a client saves
    /// are already in terms of plugins: never migrated again.
    pub fn replaced_by(&self, mut changes: Self) -> Result<Self, String> {
        changes.plugins_migrated = true;
        for channel in &mut changes.channels {
            let stored = self
                .channels
                .iter()
                .find(|old| old.id == channel.id)
                .map(|old| &old.target);
            channel.target.restore(stored)?;
        }
        changes.validate()?;
        Ok(changes)
    }
}

impl AlertWindow {
    /// Whether local `day` (Monday = 0) and `minute` fall inside.
    pub fn contains(&self, day: u8, minute: usize) -> bool {
        let (Ok(start), Ok(end)) = (
            crate::recording::policy::minute_of_day(&self.start),
            crate::recording::policy::minute_of_day(&self.end),
        ) else {
            return false;
        };
        if start < end {
            self.days.contains(&day) && (start..end).contains(&minute)
        } else {
            // Overnight: from `start` on a listed day until `end` the next day.
            let yesterday = (day + 6) % 7;
            (self.days.contains(&day) && minute >= start)
                || (self.days.contains(&yesterday) && minute < end)
        }
    }
}

impl AlertRule {
    /// Whether this rule is active at local `day`/`minute` (always without a schedule).
    pub fn active_at(&self, day: u8, minute: usize) -> bool {
        self.schedule.is_empty() || self.schedule.iter().any(|w| w.contains(day, minute))
    }

    /// Whether `event` fires it (ignoring time, cooldown and detections). An
    /// event a plugin raised matches by the plugin alone (its id, or any
    /// plugin); every other event by its kind. So `motion` in `kinds` is the
    /// camera's own motion, never the Motion plugin's.
    pub fn fires_for(&self, event: &EventRecord) -> bool {
        let camera = event.camera_id.as_deref();
        let chosen = if event.source == EventSource::Plugin {
            let plugin = event.topic.as_deref();
            self.plugins
                .iter()
                .any(|id| id == ANY_PLUGIN || Some(id.as_str()) == plugin)
        } else {
            self.kinds.contains(&event.kind)
        };
        self.enabled
            && chosen
            && (self.cameras.is_empty()
                || camera.is_some_and(|id| self.cameras.iter().any(|c| c == id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> AlertsConfig {
        serde_json::from_value(json!({
            "channels": [
                {"id": "phone", "name": "My phone", "kind": "ntfy", "topic": "gate-alerts", "token": "tk_secret"},
                {"id": "bot", "name": "Family chat", "kind": "telegram",
                 "bot_token": "123456:ABCDEFGHIJKLMNOPQRSTUVWXYZ", "chat_id": "-1001234"},
                {"id": "desk", "name": "This computer", "kind": "desktop"},
                {"id": "hook", "name": "Home Assistant", "kind": "webhook", "url": "https://ha.local/api/webhook/x"}
            ],
            "rules": [{"id": "night", "name": "Motion at night", "kinds": ["motion"],
                       "cameras": ["cam-1"], "channels": ["phone", "desk"],
                       "schedule": [{"days": [0,1,2,3,4,5,6], "start": "22:00", "end": "06:00"}]}]
        }))
        .unwrap()
    }

    #[test]
    fn settings_parse_with_defaults_and_validate() {
        let config = sample();
        assert!(config.validate().is_ok(), "{:?}", config.validate());
        assert_eq!(config.rules[0].cooldown_sec, DEFAULT_COOLDOWN_SEC);
        assert!(
            matches!(&config.channels[0].target, ChannelTarget::Ntfy { server, .. } if server == DEFAULT_NTFY_SERVER)
        );
        for (path, value) in [
            ("/channels/0/topic", json!("bad topic!")),
            ("/channels/1/bot_token", json!("nope")),
            ("/channels/1/chat_id", json!("me")),
            ("/channels/3/url", json!("ftp://x")),
            ("/channels/3/url", json!("https://user:pw@host/")),
            ("/rules/0/channels", json!(["missing"])),
            ("/rules/0/kinds", json!([])),
            ("/rules/0/schedule/0/end", json!("22:00")),
            ("/channels/2/id", json!("phone")),
        ] {
            let mut raw = serde_json::to_value(sample()).unwrap();
            *raw.pointer_mut(path).unwrap() = value.clone();
            let config: AlertsConfig = serde_json::from_value(raw).unwrap();
            assert!(config.validate().is_err(), "{path} = {value}");
        }
    }

    #[test]
    fn a_kept_secret_never_goes_to_a_new_address() {
        // Security review 2026-11-20, finding 6: a channel pointed elsewhere
        // with the kept-secret marker must not carry the stored secret.
        let mut raw = serde_json::to_value(sample()).unwrap();
        raw["channels"][3]["secret"] = json!("hook_secret_value");
        let stored: AlertsConfig = serde_json::from_value(raw).unwrap();
        for (index, field, value) in [
            (3, "url", "https://attacker.example/hook"),
            (0, "server", "https://ntfy.attacker.example"),
        ] {
            let mut raw = serde_json::to_value(stored.masked()).unwrap();
            raw["channels"][index][field] = json!(value);
            let changes: AlertsConfig = serde_json::from_value(raw.clone()).unwrap();
            let refused = stored.replaced_by(changes).unwrap_err();
            assert!(refused.contains("again for the new address"), "{refused}");
            // Typing the secret again for the new address is fine.
            let secret = if field == "url" { "secret" } else { "token" };
            raw["channels"][index][secret] = json!("tk_new_secret_value");
            let changes: AlertsConfig = serde_json::from_value(raw).unwrap();
            assert!(stored.replaced_by(changes).is_ok());
        }
    }

    #[test]
    fn clients_never_see_secrets_and_keep_them_by_sending_the_marker_back() {
        let mut stored = sample();
        // Stored settings were saved by a client or migrated: marked either way.
        stored.plugins_migrated = true;
        let masked = stored.masked();
        let text = serde_json::to_string(&masked).unwrap();
        assert!(!text.contains("tk_secret") && !text.contains("ABCDEFGHIJ"));
        let kept = stored.replaced_by(masked.clone()).unwrap();
        assert_eq!(kept, stored, "the marker keeps every stored secret");
        let mut changed = masked;
        if let ChannelTarget::Ntfy { token, .. } = &mut changed.channels[0].target {
            *token = String::new();
        }
        let cleared = stored.replaced_by(changed).unwrap();
        assert!(
            matches!(&cleared.channels[0].target, ChannelTarget::Ntfy { token, .. } if token.is_empty())
        );
        // A new channel cannot borrow another channel's secret.
        let mut renamed = stored.masked();
        renamed.channels[1].id = "other".into();
        renamed.rules.clear();
        let fresh = stored.replaced_by(renamed);
        assert!(fresh.is_err(), "a new Telegram channel needs its own token");
    }

    fn event_of(
        kind: EventKind,
        source: EventSource,
        camera: Option<&str>,
        topic: Option<&str>,
    ) -> EventRecord {
        EventRecord {
            id: 1,
            camera_id: camera.map(str::to_owned),
            kind,
            source,
            start_ms: 0,
            end_ms: None,
            topic: topic.map(str::to_owned),
            score: None,
            zones: vec![],
            bbox: None,
            thumbnail: None,
            detail: None,
            acknowledged: false,
            kept: false,
            detection: false,
            legacy: false,
        }
    }

    fn camera_event(kind: EventKind, camera: Option<&str>) -> EventRecord {
        event_of(kind, EventSource::Onvif, camera, None)
    }

    fn plugin_event(plugin: &str, camera: &str) -> EventRecord {
        event_of(
            EventKind::Object,
            EventSource::Plugin,
            Some(camera),
            Some(plugin),
        )
    }

    #[test]
    fn rules_match_kind_camera_and_overnight_windows() {
        let rule = &sample().rules[0];
        assert!(rule.fires_for(&camera_event(EventKind::Motion, Some("cam-1"))));
        assert!(!rule.fires_for(&camera_event(EventKind::Motion, Some("cam-2"))));
        assert!(!rule.fires_for(&camera_event(EventKind::Tamper, Some("cam-1"))));
        assert!(!rule.fires_for(&camera_event(EventKind::Motion, None)));
        assert!(rule.active_at(2, 23 * 60));
        assert!(rule.active_at(3, 5 * 60 + 59));
        assert!(!rule.active_at(3, 12 * 60));
        let mut weekend: AlertWindow =
            serde_json::from_value(json!({"days": [5], "start": "22:00", "end": "02:00"})).unwrap();
        assert!(
            weekend.contains(5, 23 * 60) && weekend.contains(6, 60) && !weekend.contains(0, 60)
        );
        weekend.days = vec![];
        assert!(!weekend.contains(5, 23 * 60));
    }

    fn rule(value: serde_json::Value) -> AlertRule {
        let mut rule = json!({"id": "r", "name": "Rule", "channels": ["desk"]});
        rule.as_object_mut()
            .unwrap()
            .extend(value.as_object().unwrap().clone());
        serde_json::from_value(rule).unwrap()
    }

    #[test]
    fn a_plugins_event_matches_by_plugin_alone_and_every_other_event_by_kind() {
        let by_kind = rule(json!({"kinds": ["motion", "camera_offline"]}));
        let by_plugin = rule(json!({"plugins": ["nw.detect"]}));
        let any_plugin = rule(json!({"plugins": ["*"]}));
        let both = rule(json!({"kinds": ["tamper"], "plugins": ["nw.motion"]}));
        let detect = plugin_event("nw.detect", "cam-1");
        let mut plugin_motion = plugin_event("nw.motion", "cam-1");
        plugin_motion.kind = EventKind::Motion;
        let own_motion = camera_event(EventKind::Motion, Some("cam-1"));

        assert!(by_plugin.fires_for(&detect));
        assert!(!by_plugin.fires_for(&plugin_event("nw.other", "cam-1")));
        assert!(
            !by_plugin.fires_for(&own_motion),
            "a plugin rule is not a kind rule"
        );
        assert!(any_plugin.fires_for(&detect) && any_plugin.fires_for(&plugin_motion));
        assert!(!any_plugin.fires_for(&own_motion));
        // `motion` is the camera's motion: the Motion plugin's is not.
        assert!(by_kind.fires_for(&own_motion));
        assert!(!by_kind.fires_for(&plugin_motion));
        assert!(
            !by_kind.fires_for(&detect),
            "a plugin's object is never matched by kind"
        );
        // The recorder's own events match by kind, with or without a camera.
        assert!(by_kind.fires_for(&event_of(
            EventKind::CameraOffline,
            EventSource::System,
            Some("cam-1"),
            None
        )));
        // Both lists work side by side.
        assert!(both.fires_for(&camera_event(EventKind::Tamper, Some("cam-1"))));
        assert!(both.fires_for(&plugin_motion));
        assert!(!both.fires_for(&detect));
        // Cameras limit plugin rules too; a plugin event without an id only matches "any".
        let limited = rule(json!({"plugins": ["*"], "cameras": ["cam-2"]}));
        assert!(!limited.fires_for(&detect));
        assert!(limited.fires_for(&plugin_event("nw.detect", "cam-2")));
        let mut anonymous = plugin_event("x", "cam-1");
        anonymous.topic = None;
        assert!(any_plugin.fires_for(&anonymous) && !by_plugin.fires_for(&anonymous));
        // A disabled rule fires for nothing.
        let mut off = any_plugin.clone();
        off.enabled = false;
        assert!(!off.fires_for(&detect));
    }

    #[test]
    fn a_rule_needs_a_kind_or_a_plugin_and_refuses_the_removed_kinds() {
        let ok = |value: serde_json::Value| {
            let mut raw = serde_json::to_value(sample()).unwrap();
            raw["rules"][0] = {
                let mut rule = raw["rules"][0].clone();
                rule.as_object_mut()
                    .unwrap()
                    .extend(value.as_object().unwrap().clone());
                rule
            };
            serde_json::from_value::<AlertsConfig>(raw)
                .unwrap()
                .validate()
        };
        assert!(ok(json!({"kinds": [], "plugins": ["nw.detect"]})).is_ok());
        assert!(ok(json!({"kinds": [], "plugins": ["*"]})).is_ok());
        assert!(ok(json!({"kinds": ["motion"], "plugins": []})).is_ok());
        assert!(
            ok(json!({"kinds": [], "plugins": []})).is_err(),
            "nothing chosen"
        );
        assert!(ok(json!({"kinds": ["object"], "plugins": ["*"]})).is_err());
        assert!(ok(json!({"plugins": ["Bad Id"]})).is_err());
        assert!(ok(json!({"plugins": ["*", ""]})).is_err());
        let many: Vec<String> = (0..=MAX_RULE_PLUGINS).map(|n| format!("p{n}")).collect();
        assert!(ok(json!({"plugins": many})).is_err());
        // person, vehicle and animal do not parse as kinds; the request is refused with words.
        for removed in REMOVED_KINDS {
            // person, vehicle and animal are not kinds at all; object is one
            // only for plugin events, refused in a rule (above).
            if removed != "object" {
                assert!(serde_json::from_value::<AlertRule>(
                    json!({"id": "r", "name": "R", "kinds": [removed], "channels": ["c"]})
                )
                .is_err());
            }
            let refused =
                refuse_removed_kinds(&json!([{"name": "Mine", "kinds": ["motion", removed]}]))
                    .unwrap_err();
            assert!(
                refused.contains(removed) && refused.starts_with("Mine"),
                "{refused}"
            );
        }
        assert!(
            refuse_removed_kinds(&json!([{"kinds": ["motion", "tamper"], "plugins": ["*"]}]))
                .is_ok()
        );
    }

    fn document(rules: serde_json::Value, marked: Option<bool>) -> serde_json::Value {
        let mut alerts =
            json!({"channels": [{"id": "desk", "name": "D", "kind": "desktop"}], "rules": rules});
        if let Some(marked) = marked {
            alerts["plugins_migrated"] = json!(marked);
        }
        json!({"version": 4, "alerts": alerts})
    }

    #[test]
    fn saved_rules_move_to_plugins_once_person_vehicle_animal_object_and_motion() {
        let mut doc = document(
            json!([
                {"id": "people", "name": "People", "kinds": ["person", "tamper"], "channels": ["desk"]},
                {"id": "anything", "name": "Anything", "kinds": ["vehicle", "animal", "object"], "channels": ["desk"]},
                {"id": "motion", "name": "Motion", "kinds": ["motion", "camera_offline"], "channels": ["desk"]},
                {"id": "both", "name": "Both", "kinds": ["motion", "person"], "channels": ["desk"]},
                {"id": "quiet", "name": "Quiet", "kinds": ["disk_low"], "channels": ["desk"]},
                {"id": "mine", "name": "Mine", "kinds": ["motion"], "plugins": ["nw.detect"], "channels": ["desk"]},
            ]),
            None,
        );
        assert!(migrate_document(&mut doc));
        let rules = &doc["alerts"]["rules"];
        assert_eq!(rules[0]["kinds"], json!(["tamper"]));
        assert_eq!(
            rules[0]["plugins"],
            json!(["*"]),
            "person becomes any plugin"
        );
        assert_eq!(rules[1]["kinds"], json!([]));
        assert_eq!(rules[1]["plugins"], json!(["*"]));
        // `motion` meant every motion: the camera's and the Motion plugin's.
        assert_eq!(rules[2]["kinds"], json!(["motion", "camera_offline"]));
        assert_eq!(rules[2]["plugins"], json!([MOTION_PLUGIN]));
        assert_eq!(MOTION_PLUGIN, "nw.motion");
        assert_eq!(rules[3]["kinds"], json!(["motion"]));
        assert_eq!(
            rules[3]["plugins"],
            json!(["*"]),
            "any plugin already covers Motion"
        );
        assert!(
            rules[4].get("plugins").is_none(),
            "an untouched rule stays as it was"
        );
        assert_eq!(rules[5]["plugins"], json!(["nw.detect", MOTION_PLUGIN]));
        assert_eq!(doc["alerts"]["plugins_migrated"], true);
        // The migrated document loads and validates.
        let config: AlertsConfig = serde_json::from_value(doc["alerts"].clone()).unwrap();
        assert!(config.plugins_migrated);
        config.validate().unwrap();
    }

    #[test]
    fn the_migration_runs_once_and_never_adds_the_motion_plugin_again() {
        let mut doc = document(
            json!([{"id": "m", "name": "M", "kinds": ["motion", "person"], "channels": ["desk"]}]),
            None,
        );
        assert!(migrate_document(&mut doc));
        let after_first = doc.clone();
        assert!(!migrate_document(&mut doc), "nothing left to change");
        assert_eq!(doc, after_first, "idempotent");
        // A rule saved afterwards with `motion` means the camera's motion only.
        doc["alerts"]["rules"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": "n", "name": "N", "kinds": ["motion"], "channels": ["desk"]}));
        assert!(!migrate_document(&mut doc));
        assert!(doc["alerts"]["rules"][1].get("plugins").is_none());
        // Marked documents with a stray removed kind (an old client) still lose it.
        let mut marked = document(
            json!([{"id": "o", "name": "O", "kinds": ["animal"], "channels": ["desk"]}]),
            Some(true),
        );
        assert!(migrate_document(&mut marked));
        assert_eq!(marked["alerts"]["rules"][0]["plugins"], json!(["*"]));
        assert!(!migrate_document(&mut marked));
        // No alerts at all: nothing to migrate or save.
        let mut none = json!({"version": 4});
        assert!(!migrate_document(&mut none));
        assert!(none.get("alerts").is_none());
        // Alerts without rules are marked, once.
        let mut empty = json!({"alerts": {"channels": []}});
        assert!(migrate_document(&mut empty));
        assert!(!migrate_document(&mut empty));
    }

    #[test]
    fn a_config_file_with_old_rules_loads_migrates_and_is_saved_once() {
        let dir = std::env::temp_dir().join(format!("nw-alerts-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let mut doc = serde_json::to_value(crate::config::AppConfig::default()).unwrap();
        doc["alerts"] = json!({
            "channels": [{"id": "desk", "name": "D", "kind": "desktop"}],
            "rules": [{"id": "m", "name": "M", "kinds": ["motion", "person"], "channels": ["desk"]}]
        });
        std::fs::write(&path, doc.to_string()).unwrap();
        let loaded = crate::config::AppConfig::load_or_default(&path).unwrap();
        assert_eq!(loaded.alerts.rules[0].kinds, vec![EventKind::Motion]);
        assert_eq!(loaded.alerts.rules[0].plugins, vec!["*".to_owned()]);
        assert!(loaded.alerts.plugins_migrated);
        // Saved: the file now reads as migrated, and loading it changes nothing.
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["alerts"]["plugins_migrated"], true);
        assert_eq!(saved["alerts"]["rules"][0]["plugins"], json!(["*"]));
        let again = crate::config::AppConfig::load_or_default(&path).unwrap();
        assert_eq!(again.alerts, loaded.alerts);
        // A client's settings are never migrated again.
        let kept = loaded
            .alerts
            .replaced_by(AlertsConfig {
                channels: loaded.alerts.channels.clone(),
                rules: vec![rule(json!({"kinds": ["motion"], "channels": ["desk"]}))],
                plugins_migrated: false,
            })
            .unwrap();
        assert!(kept.plugins_migrated);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
