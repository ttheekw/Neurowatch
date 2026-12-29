//! Restreaming settings (`config.json` `restream`): the RTSP server's
//! address and port, the host name put in the addresses it shows, an
//! optional login, and the combined streams a user added
//! ([`super::streams`]).
//!
//! Nothing in this section can stop the recorder from starting: the combined
//! streams are kept as they were written and read later, and settings that
//! cannot be read leave restreaming off with the reason
//! ([`RestreamConfig::problem`]).
//!
//! The login's password is never stored: only its Digest HA1
//! (`MD5(user:NeuroWatch:password)`), which both Digest and Basic
//! authentication check against. `restream.get` returns
//! [`KEPT_SECRET`] in its place ([`RestreamConfig::masked`]); a client sends
//! it back to keep the stored one.

use std::net::IpAddr;

use md5::{Digest as _, Md5};
use nw_core::camera::CameraId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::alerts::KEPT_SECRET;

/// The RTSP port used unless another is chosen.
pub const DEFAULT_PORT: u16 = 8554;
/// Every interface, IPv4.
pub const DEFAULT_BIND_ADDRESS: &str = "0.0.0.0";
/// The Digest realm, part of every stored HA1.
pub const REALM: &str = "NeuroWatch";
/// Composite view output sizes a client may choose.
pub const RESOLUTIONS: [(u32, u32); 3] = [(640, 360), (1280, 720), (1920, 1080)];
pub const DEFAULT_WIDTH: u32 = 1280;
pub const DEFAULT_HEIGHT: u32 = 720;
pub const DEFAULT_FPS: u32 = 10;
pub const MAX_FPS: u32 = 30;
pub const DEFAULT_INACTIVITY_SECS: u32 = 30;
pub const MIN_INACTIVITY_SECS: u32 = 5;
pub const MAX_INACTIVITY_SECS: u32 = 600;
/// Most cameras a combined stream may name.
const MAX_NAMED: usize = 1024;
const MAX_NAME_CHARS: usize = 64;
const MAX_PASSWORD_CHARS: usize = 200;

const PASSWORD_FOR_NEW_NAME: &str = "Enter the restreaming password again for the new user name";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Value")]
pub struct RestreamConfig {
    /// Run the RTSP server. Off on a fresh install.
    pub enabled: bool,
    /// The local address the server listens on (`0.0.0.0`: every IPv4
    /// interface).
    pub bind_address: String,
    pub port: u16,
    /// The host put in the addresses shown to users; `None` uses the
    /// detected LAN IPv4 address (`super::net`).
    pub advertise_host: Option<String>,
    /// Who may watch. Not called "auth": the audit log treats every field
    /// with that in its name as a secret.
    pub access: RestreamAccess,
    /// What the web portal shows of the combined streams where no graphics
    /// card can encode them.
    pub web_picture: WebPicture,
    /// The combined streams, each as it was written ([`super::streams::read`]).
    pub streams: Vec<Value>,
    /// Why the section in the settings file could not be read (restreaming is
    /// off then); never written.
    #[serde(skip)]
    pub problem: Option<String>,
}

/// The section as it is written, without the combined streams.
#[derive(Deserialize)]
#[serde(default)]
struct Stored {
    enabled: bool,
    bind_address: String,
    port: u16,
    advertise_host: Option<String>,
    access: RestreamAccess,
    web_picture: WebPicture,
}

impl Default for Stored {
    fn default() -> Self {
        let config = RestreamConfig::default();
        Self {
            enabled: config.enabled,
            bind_address: config.bind_address,
            port: config.port,
            advertise_host: config.advertise_host,
            access: config.access,
            web_picture: config.web_picture,
        }
    }
}

/// Reads the section whatever it holds. Settings that cannot be read are the
/// defaults, switched off: a login that cannot be read never means none.
impl From<Value> for RestreamConfig {
    fn from(mut section: Value) -> Self {
        let streams = match section.get_mut("streams").map(Value::take) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(streams)) => streams,
            // Not a list: kept as one entry that cannot be read.
            Some(other) => vec![other],
        };
        match serde_json::from_value::<Stored>(section) {
            Ok(stored) => Self {
                enabled: stored.enabled,
                bind_address: stored.bind_address,
                port: stored.port,
                advertise_host: stored.advertise_host,
                access: stored.access,
                web_picture: stored.web_picture,
                streams,
                problem: None,
            },
            Err(_) => Self {
                streams,
                problem: Some(
                    "The restreaming settings in the settings file could not be read, so \
                     restreaming is off. Check them here and save them again"
                        .into(),
                ),
                ..Self::default()
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RestreamAccess {
    /// Ask RTSP clients for the user name and password below.
    pub require_login: bool,
    pub username: String,
    /// Lowercase hex `MD5(username:REALM:password)`; empty when no password
    /// is set. The plain password is never stored.
    pub password_ha1: String,
}

/// The video format a combined stream is sent in. Cameras' own addresses
/// always pass on what the camera sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoFormat {
    /// H.264 with a hardware encoder, else VP8 on the CPU.
    #[default]
    Auto,
    /// H.264, hardware only.
    H264,
    /// H.265, hardware only.
    H265,
    /// VP8, on the CPU.
    Vp8,
}

impl VideoFormat {
    pub const ALL: [VideoFormat; 4] = [Self::Auto, Self::H264, Self::H265, Self::Vp8];

    /// As people read it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automatic",
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::Vp8 => "VP8",
        }
    }
}

/// What the web portal shows of a combined stream where the processor has to
/// encode it: no graphics card here does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebPicture {
    /// A smaller picture, fewer times a second ([`super::composite::web`]).
    #[default]
    Reduced,
    /// The size and rate of the stream's settings.
    Full,
    /// Nothing: combined streams are not watched on the web.
    Off,
}

/// What a Smart View shows of a camera it enlarges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnlargedStream {
    /// The main stream as soon as it is ready; the sub stream, enlarged,
    /// until then.
    #[default]
    Main,
    /// The sub stream, enlarged: no second stream is opened or decoded.
    Sub,
}

/// A combined stream's cameras and picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompositeConfig {
    pub width: u32,
    pub height: u32,
    /// Frames per second.
    pub fps: u32,
    pub codec: VideoFormat,
    /// How long a camera stays in the Motion and Smart views after its last
    /// activity.
    pub inactivity_secs: u32,
    pub enlarged: EnlargedStream,
    /// Whether each camera's name is drawn on its picture.
    pub show_names: bool,
    /// The cameras chosen; `None`: every camera, ones added later too.
    pub cameras: Option<Vec<CameraId>>,
}

impl Default for RestreamConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_address: DEFAULT_BIND_ADDRESS.into(),
            port: DEFAULT_PORT,
            advertise_host: None,
            access: RestreamAccess::default(),
            web_picture: WebPicture::default(),
            streams: Vec::new(),
            problem: None,
        }
    }
}

impl Default for CompositeConfig {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            fps: DEFAULT_FPS,
            codec: VideoFormat::Auto,
            inactivity_secs: DEFAULT_INACTIVITY_SECS,
            enlarged: EnlargedStream::Main,
            show_names: true,
            cameras: None,
        }
    }
}

impl CompositeConfig {
    /// Whether `camera_id` belongs in the stream.
    pub fn includes(&self, camera_id: &str) -> bool {
        self.cameras
            .as_ref()
            .is_none_or(|chosen| chosen.iter().any(|id| id == camera_id))
    }

    /// With each chosen camera named once.
    pub fn tidied(mut self) -> Self {
        if let Some(chosen) = self.cameras.take() {
            let mut cameras: Vec<CameraId> = Vec::with_capacity(chosen.len());
            for id in chosen {
                let id = id.trim().to_owned();
                if !id.is_empty() && !cameras.contains(&id) {
                    cameras.push(id);
                }
            }
            self.cameras = Some(cameras);
        }
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if !RESOLUTIONS.contains(&(self.width, self.height)) {
            return Err("The picture size is 640x360, 1280x720 or 1920x1080".into());
        }
        if self.fps == 0 || self.fps > MAX_FPS {
            return Err(format!("The frame rate is 1–{MAX_FPS} frames per second"));
        }
        if !(MIN_INACTIVITY_SECS..=MAX_INACTIVITY_SECS).contains(&self.inactivity_secs) {
            return Err(format!(
                "A camera is kept {MIN_INACTIVITY_SECS}–{MAX_INACTIVITY_SECS} seconds after its last activity"
            ));
        }
        if let Some(cameras) = &self.cameras {
            if cameras.is_empty() {
                return Err("Choose at least one camera".into());
            }
            if cameras.len() > MAX_NAMED
                || cameras
                    .iter()
                    .any(|id| id.is_empty() || id.len() > 128 || id.chars().any(char::is_control))
            {
                return Err("The list of cameras is not valid".into());
            }
        }
        Ok(())
    }
}

/// The settings as a client sees and sends them: the HA1 replaced by a
/// `password` that is [`KEPT_SECRET`] (one is stored), empty (none is) or,
/// sent back, a new password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RestreamChanges {
    pub enabled: bool,
    pub bind_address: String,
    pub port: u16,
    pub advertise_host: Option<String>,
    pub access: AccessChanges,
    pub web_picture: WebPicture,
}

/// What `restream.get` returns: the same shape a client sends back.
pub type RestreamConfigView = RestreamChanges;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessChanges {
    pub require_login: bool,
    pub username: String,
    /// [`KEPT_SECRET`] or left out: keep the stored password. Empty: clear
    /// it. Anything else: the new password.
    pub password: Option<String>,
}

impl Default for RestreamChanges {
    fn default() -> Self {
        RestreamConfig::default().masked()
    }
}

/// The HA1 to store for `username` and a `password` as a client sends it
/// ([`AccessChanges::password`]), beside the stored `old_name` and `old_ha1`.
///
/// The HA1 includes the user name, so a kept password cannot follow a new
/// user name: the password has to be typed again.
pub(super) fn stored_password(
    old_name: &str,
    old_ha1: &str,
    username: &str,
    password: Option<&str>,
) -> Result<String, String> {
    match password {
        None | Some(KEPT_SECRET) => {
            if !old_ha1.is_empty() && username != old_name {
                return Err(PASSWORD_FOR_NEW_NAME.into());
            }
            Ok(old_ha1.to_owned())
        }
        Some("") => Ok(String::new()),
        Some(password) => {
            check_password(password)?;
            check_username(username)?;
            Ok(password_ha1(username, password))
        }
    }
}

/// Lowercase hex `MD5(username:REALM:password)`, the Digest HA1.
pub fn password_ha1(username: &str, password: &str) -> String {
    format!(
        "{:x}",
        Md5::digest(format!("{username}:{REALM}:{password}").as_bytes())
    )
}

impl RestreamConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The settings with the stored HA1 replaced by [`KEPT_SECRET`] (or an
    /// empty password when none is stored).
    pub fn masked(&self) -> RestreamConfigView {
        RestreamChanges {
            enabled: self.enabled,
            bind_address: self.bind_address.clone(),
            port: self.port,
            advertise_host: self.advertise_host.clone(),
            access: AccessChanges {
                require_login: self.access.require_login,
                username: self.access.username.clone(),
                password: Some(if self.access.password_ha1.is_empty() {
                    String::new()
                } else {
                    KEPT_SECRET.to_owned()
                }),
            },
            web_picture: self.web_picture,
        }
    }

    /// `changes` trimmed and checked, with a password left as
    /// [`KEPT_SECRET`] (or left out) taken from these stored settings. The
    /// combined streams stay as they are.
    pub fn replaced_by(&self, changes: RestreamChanges) -> Result<RestreamConfig, String> {
        let username = changes.access.username.trim().to_owned();
        let password_ha1 = stored_password(
            &self.access.username,
            &self.access.password_ha1,
            &username,
            changes.access.password.as_deref(),
        )?;
        let advertise_host = changes
            .advertise_host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_owned);
        let next = RestreamConfig {
            enabled: changes.enabled,
            bind_address: changes.bind_address.trim().to_owned(),
            port: changes.port,
            advertise_host,
            access: RestreamAccess {
                require_login: changes.access.require_login,
                username,
                password_ha1,
            },
            web_picture: changes.web_picture,
            streams: self.streams.clone(),
            problem: None,
        };
        next.validate()?;
        Ok(next)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.bind_address.trim().parse::<IpAddr>().is_err() {
            return Err(
                "The restreaming listen address is an IP address, such as 0.0.0.0 for every network"
                    .into(),
            );
        }
        if self.port == 0 {
            return Err("The restreaming port is 1–65535".into());
        }
        if let Some(host) = &self.advertise_host {
            if !valid_host(host.trim()) {
                return Err(
                    "The advertised host is a host name or IP address, without rtsp:// or a port"
                        .into(),
                );
            }
        }
        let access = &self.access;
        if !access.username.is_empty() {
            check_username(&access.username)?;
        }
        if !access.password_ha1.is_empty()
            && (access.password_ha1.len() != 32
                || !access
                    .password_ha1
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)))
        {
            return Err("The stored restreaming password is damaged; enter it again".into());
        }
        if access.require_login {
            if access.username.is_empty() {
                return Err("Enter a user name for restreaming, or turn the login off".into());
            }
            if access.password_ha1.is_empty() {
                return Err("Enter a password for restreaming, or turn the login off".into());
            }
        }
        Ok(())
    }
}

/// 1–64 printable characters, without `:` (Basic authentication splits on
/// it) or `"` (Digest quotes the name).
pub(super) fn check_username(name: &str) -> Result<(), String> {
    let count = name.chars().count();
    if count == 0 {
        return Err("Enter a user name for restreaming".into());
    }
    if count > MAX_NAME_CHARS
        || name
            .chars()
            .any(|c| c.is_control() || c == ':' || c == '"' || c == '\\')
    {
        return Err(format!(
            "The restreaming user name is 1–{MAX_NAME_CHARS} printable characters, without : \" or \\"
        ));
    }
    Ok(())
}

fn check_password(password: &str) -> Result<(), String> {
    if password.chars().count() > MAX_PASSWORD_CHARS || password.chars().any(char::is_control) {
        return Err(format!(
            "The restreaming password is at most {MAX_PASSWORD_CHARS} printable characters"
        ));
    }
    Ok(())
}

/// A host name, an IPv4 address or a bracketed IPv6 address; no scheme, no
/// port, no path.
fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[') {
        return inner
            .strip_suffix(']')
            .is_some_and(|addr| addr.parse::<std::net::Ipv6Addr>().is_ok());
    }
    host.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && !host.starts_with(['.', '-'])
        && !host.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with_login() -> RestreamConfig {
        RestreamConfig {
            enabled: true,
            access: RestreamAccess {
                require_login: true,
                username: "tv".into(),
                password_ha1: password_ha1("tv", "s3cret"),
            },
            ..RestreamConfig::default()
        }
    }

    #[test]
    fn the_defaults_are_off_on_port_8554_with_30_seconds() {
        let config = RestreamConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.port, 8554);
        assert_eq!(config.bind_address, "0.0.0.0");
        assert_eq!(config.advertise_host, None);
        assert!(!config.access.require_login);
        assert!(
            config.streams.is_empty(),
            "no combined stream until one is added"
        );
        let view = CompositeConfig::default();
        assert_eq!((view.width, view.height, view.fps), (1280, 720, 10));
        assert_eq!(view.inactivity_secs, 30);
        assert_eq!(view.cameras, None);
        assert!(config.is_default());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn a_partial_document_takes_defaults_for_what_it_leaves_out() {
        let config: RestreamConfig =
            serde_json::from_value(json!({"enabled": true, "composite": {"fps": 5}})).unwrap();
        assert!(config.enabled);
        assert_eq!(config.port, DEFAULT_PORT);
        assert_eq!(config.problem, None);
        let view: CompositeConfig = serde_json::from_value(json!({"fps": 5})).unwrap();
        assert_eq!((view.fps, view.width, view.inactivity_secs), (5, 1280, 30));
        // Unknown keys (from a newer version) are ignored.
        let newer: RestreamConfig =
            serde_json::from_value(json!({"port": 9554, "future": 1})).unwrap();
        assert_eq!(newer.port, 9554);
    }

    #[test]
    fn a_full_section_round_trips() {
        let mut config = with_login();
        config.advertise_host = Some("nvr.local".into());
        // Kept exactly as written, readable or not.
        config.streams = vec![json!({"id": "a", "future": 1}), json!("damaged")];
        let text = serde_json::to_string(&config).unwrap();
        let back: RestreamConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back, config);
        assert!(!back.is_default());
    }

    #[test]
    fn the_password_is_never_returned_and_kept_when_sent_back_masked() {
        let stored = with_login();
        let masked = stored.masked();
        assert_eq!(masked.access.password.as_deref(), Some(KEPT_SECRET));
        let text = serde_json::to_string(&masked).unwrap();
        assert!(!text.contains(&stored.access.password_ha1), "{text}");
        assert!(!text.contains("password_ha1"), "{text}");
        let saved = stored.replaced_by(masked.clone()).unwrap();
        assert_eq!(saved, stored);
        // Left out entirely: kept too.
        let mut left_out = masked.clone();
        left_out.access.password = None;
        assert_eq!(stored.replaced_by(left_out).unwrap(), stored);
        // A new password is stored as its HA1.
        let mut changed = masked.clone();
        changed.access.password = Some("other".into());
        let saved = stored.replaced_by(changed).unwrap();
        assert_eq!(saved.access.password_ha1, password_ha1("tv", "other"));
        // No stored password: masked as empty.
        assert_eq!(
            RestreamConfig::default()
                .masked()
                .access
                .password
                .as_deref(),
            Some("")
        );
    }

    #[test]
    fn an_empty_password_clears_it() {
        let stored = RestreamConfig {
            access: RestreamAccess {
                require_login: false,
                ..with_login().access
            },
            ..with_login()
        };
        let mut cleared = stored.masked();
        cleared.access.password = Some(String::new());
        let saved = stored.replaced_by(cleared).unwrap();
        assert!(saved.access.password_ha1.is_empty());
        assert_eq!(saved.access.username, "tv");
        // With the login on, clearing it is refused.
        let mut cleared = with_login().masked();
        cleared.access.password = Some(String::new());
        let refused = with_login().replaced_by(cleared).unwrap_err();
        assert!(refused.contains("Enter a password"), "{refused}");
    }

    #[test]
    fn a_kept_password_cannot_follow_a_new_user_name() {
        let stored = with_login();
        let mut renamed = stored.masked();
        renamed.access.username = "kitchen".into();
        let refused = stored.replaced_by(renamed.clone()).unwrap_err();
        assert!(refused.contains("password again"), "{refused}");
        renamed.access.password = Some("s3cret".into());
        let saved = stored.replaced_by(renamed).unwrap();
        assert_eq!(saved.access.username, "kitchen");
        assert_eq!(saved.access.password_ha1, password_ha1("kitchen", "s3cret"));
        // Spaces around the same name are not a new name.
        let mut spaced = stored.masked();
        spaced.access.username = " tv ".into();
        assert_eq!(stored.replaced_by(spaced).unwrap(), stored);
    }

    #[test]
    fn a_login_needs_a_name_and_a_password() {
        let mut no_password = RestreamConfig::default().masked();
        no_password.access.require_login = true;
        no_password.access.username = "tv".into();
        let refused = RestreamConfig::default()
            .replaced_by(no_password.clone())
            .unwrap_err();
        assert!(refused.contains("password"), "{refused}");
        let mut no_name = no_password.clone();
        no_name.access.username = String::new();
        no_name.access.password = Some("pw".into());
        assert!(RestreamConfig::default().replaced_by(no_name).is_err());
        for bad in ["a:b", "a\"b", "a\u{7}b"] {
            let mut bad_name = no_password.clone();
            bad_name.access.username = bad.into();
            bad_name.access.password = Some("pw".into());
            assert!(
                RestreamConfig::default().replaced_by(bad_name).is_err(),
                "{bad:?}"
            );
        }
        let mut long_password = no_password;
        long_password.access.password = Some("x".repeat(201));
        assert!(RestreamConfig::default()
            .replaced_by(long_password)
            .is_err());
    }

    #[test]
    fn settings_are_trimmed_and_bounded() {
        let stored = RestreamConfig::default();
        let accepted = |change: fn(&mut RestreamChanges)| {
            let mut changes = stored.masked();
            change(&mut changes);
            stored.replaced_by(changes)
        };
        let saved = accepted(|c| {
            c.bind_address = " 127.0.0.1 ".into();
            c.advertise_host = Some("  nvr.local ".into());
        })
        .unwrap();
        assert_eq!(saved.bind_address, "127.0.0.1");
        assert_eq!(saved.advertise_host.as_deref(), Some("nvr.local"));
        assert_eq!(
            accepted(|c| c.advertise_host = Some("   ".into()))
                .unwrap()
                .advertise_host,
            None
        );
        assert!(accepted(|c| c.advertise_host = Some("[fd00::1]".into())).is_ok());
        assert!(accepted(|c| c.bind_address = "::".into()).is_ok());
        assert!(accepted(|c| c.port = 1).is_ok());
        assert!(accepted(|c| c.port = 65535).is_ok());

        assert!(accepted(|c| c.port = 0).is_err());
        assert!(accepted(|c| c.bind_address = "everywhere".into()).is_err());
        assert!(accepted(|c| c.advertise_host = Some("rtsp://nvr".into())).is_err());
        assert!(accepted(|c| c.advertise_host = Some("nvr:8554".into())).is_err());
        assert!(accepted(|c| c.advertise_host = Some("nvr/x".into())).is_err());
    }

    #[test]
    fn a_combined_streams_picture_and_cameras_are_bounded() {
        let ok = |value: serde_json::Value| {
            serde_json::from_value::<CompositeConfig>(value)
                .unwrap()
                .tidied()
                .validate()
                .is_ok()
        };
        for good in [
            json!({"fps": 1}),
            json!({"fps": 30}),
            json!({"inactivity_secs": 5}),
            json!({"inactivity_secs": 600}),
            json!({"width": 1920, "height": 1080}),
            json!({"cameras": [" a ", "a", "b"]}),
        ] {
            assert!(ok(good.clone()), "{good}");
        }
        for bad in [
            json!({"fps": 0}),
            json!({"fps": 31}),
            json!({"inactivity_secs": 4}),
            json!({"inactivity_secs": 601}),
            json!({"width": 1000}),
            json!({"width": 1920, "height": 720}),
            json!({"cameras": []}),
            json!({"cameras": [" "]}),
        ] {
            assert!(!ok(bad.clone()), "{bad}");
        }
        let tidy = CompositeConfig {
            cameras: Some(vec![" a ".into(), "a".into(), " ".into(), "b".into()]),
            ..CompositeConfig::default()
        }
        .tidied();
        assert_eq!(tidy.cameras, Some(vec!["a".into(), "b".into()]));
    }

    /// Recording comes first: whatever the section holds, it is read, and a
    /// login that cannot be read never turns into "no login".
    #[test]
    fn a_damaged_section_leaves_restreaming_off_and_never_fails() {
        for damaged in [
            json!("nonsense"),
            json!(5),
            json!([1, 2]),
            json!({"enabled": true, "port": "abc"}),
            json!({"enabled": true, "port": 700_000}),
            json!({"enabled": true, "access": {"require_login": "yes", "username": "tv"}}),
        ] {
            let config: RestreamConfig = serde_json::from_value(damaged.clone()).unwrap();
            assert!(!config.enabled, "{damaged}");
            assert!(config.problem.is_some(), "{damaged}");
        }
        let odd: RestreamConfig =
            serde_json::from_value(json!({"enabled": true, "streams": "what"})).unwrap();
        assert!(odd.enabled && odd.problem.is_none());
        assert_eq!(odd.streams, vec![json!("what")]);
        // Saved again from the page, the problem is gone, the streams stay.
        let saved = odd.replaced_by(odd.masked()).unwrap();
        assert_eq!(saved.streams, odd.streams);
    }

    #[test]
    fn a_damaged_stored_ha1_is_refused() {
        let mut config = with_login();
        config.access.password_ha1 = "not-hex".into();
        assert!(config.validate().is_err());
        config.access.password_ha1 = "A".repeat(32);
        assert!(config.validate().is_err());
    }

    #[test]
    fn the_ha1_matches_the_rfc_2617_example() {
        // RFC 2617 section 3.5: Mufasa / Circle Of Life in realm
        // testrealm@host.com; here with the NeuroWatch realm, checked by
        // the same formula.
        let md5 = |text: &str| format!("{:x}", Md5::digest(text.as_bytes()));
        assert_eq!(
            password_ha1("Mufasa", "Circle Of Life"),
            md5("Mufasa:NeuroWatch:Circle Of Life")
        );
        assert_eq!(
            md5("Mufasa:testrealm@host.com:Circle Of Life"),
            "939e7578ed9e3c518a452acee763bce9"
        );
    }

    #[test]
    fn every_camera_is_included_unless_some_are_chosen() {
        let mut view = CompositeConfig::default();
        assert!(view.includes("a") && view.includes("added later"));
        view.cameras = Some(vec!["a".into()]);
        assert!(view.includes("a") && !view.includes("b"));
    }

    #[test]
    fn the_web_picture_is_reduced_until_chosen_and_kept_by_other_changes() {
        // Settings from before there was a choice.
        let older = RestreamConfig::from(serde_json::json!({"enabled": true}));
        assert_eq!(older.web_picture, WebPicture::Reduced);
        assert!(older.enabled && older.problem.is_none());
        let mut chosen = older.masked();
        chosen.web_picture = WebPicture::Off;
        let saved = older.replaced_by(chosen).unwrap();
        assert_eq!(saved.web_picture, WebPicture::Off);
        let stored = serde_json::to_value(&saved).unwrap();
        assert_eq!(stored["web_picture"], "off");
        assert_eq!(RestreamConfig::from(stored).web_picture, WebPicture::Off);
        assert_eq!(saved.replaced_by(saved.masked()).unwrap(), saved);
    }
}
