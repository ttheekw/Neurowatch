//! Restreaming settings (`config.json` `restream`): the RTSP server's
//! address and port, the host name put in the addresses it shows, an
//! optional login, and the composite views (Stitched, Motion, Smart).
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
/// Most cameras an exclusion list may name.
const MAX_EXCLUDED: usize = 1024;
const MAX_NAME_CHARS: usize = 64;
const MAX_PASSWORD_CHARS: usize = 200;

const PASSWORD_FOR_NEW_NAME: &str = "Enter the restreaming password again for the new user name";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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
    pub composite: CompositeConfig,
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

/// The video format the composite views are sent in. Cameras' own addresses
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompositeConfig {
    pub width: u32,
    pub height: u32,
    /// Frames per second of the composite views.
    pub fps: u32,
    pub codec: VideoFormat,
    /// How long a camera stays in the Motion and Smart views after its last
    /// activity.
    pub inactivity_secs: u32,
    /// Cameras left out of the composite views. An exclusion list, so a
    /// camera added later is included.
    pub excluded_cameras: Vec<CameraId>,
}

impl Default for RestreamConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_address: DEFAULT_BIND_ADDRESS.into(),
            port: DEFAULT_PORT,
            advertise_host: None,
            access: RestreamAccess::default(),
            composite: CompositeConfig::default(),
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
            excluded_cameras: Vec::new(),
        }
    }
}

impl CompositeConfig {
    /// Whether `camera_id` belongs in the composite views.
    pub fn includes(&self, camera_id: &str) -> bool {
        !self.excluded_cameras.iter().any(|id| id == camera_id)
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
    pub composite: CompositeConfig,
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
            composite: self.composite.clone(),
        }
    }

    /// `changes` trimmed and checked, with a password left as
    /// [`KEPT_SECRET`] (or left out) taken from these stored settings.
    ///
    /// The HA1 includes the user name, so a kept password cannot follow a
    /// new user name: the password has to be typed again.
    pub fn replaced_by(&self, changes: RestreamChanges) -> Result<RestreamConfig, String> {
        let username = changes.access.username.trim().to_owned();
        let password_ha1 = match changes.access.password.as_deref() {
            None | Some(KEPT_SECRET) => {
                if !self.access.password_ha1.is_empty() && username != self.access.username {
                    return Err(PASSWORD_FOR_NEW_NAME.into());
                }
                self.access.password_ha1.clone()
            }
            Some("") => String::new(),
            Some(password) => {
                check_password(password)?;
                check_username(&username)?;
                password_ha1(&username, password)
            }
        };
        let advertise_host = changes
            .advertise_host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_owned);
        let mut excluded_cameras: Vec<CameraId> = Vec::new();
        for id in changes.composite.excluded_cameras {
            let id = id.trim().to_owned();
            if !id.is_empty() && !excluded_cameras.contains(&id) {
                excluded_cameras.push(id);
            }
        }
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
            composite: CompositeConfig {
                excluded_cameras,
                ..changes.composite
            },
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
        let composite = &self.composite;
        if !RESOLUTIONS.contains(&(composite.width, composite.height)) {
            return Err("The composite view size is 640x360, 1280x720 or 1920x1080".into());
        }
        if composite.fps == 0 || composite.fps > MAX_FPS {
            return Err(format!(
                "The composite view frame rate is 1–{MAX_FPS} frames per second"
            ));
        }
        if !(MIN_INACTIVITY_SECS..=MAX_INACTIVITY_SECS).contains(&composite.inactivity_secs) {
            return Err(format!(
                "A camera stays in the Motion and Smart views {MIN_INACTIVITY_SECS}–{MAX_INACTIVITY_SECS} seconds after its last activity"
            ));
        }
        if composite.excluded_cameras.len() > MAX_EXCLUDED
            || composite
                .excluded_cameras
                .iter()
                .any(|id| id.is_empty() || id.len() > 128 || id.chars().any(char::is_control))
        {
            return Err("The list of cameras left out of the composite views is not valid".into());
        }
        Ok(())
    }
}

/// 1–64 printable characters, without `:` (Basic authentication splits on
/// it) or `"` (Digest quotes the name).
fn check_username(name: &str) -> Result<(), String> {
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
        assert_eq!(
            (config.composite.width, config.composite.height),
            (1280, 720)
        );
        assert_eq!(config.composite.fps, 10);
        assert_eq!(config.composite.inactivity_secs, 30);
        assert!(config.composite.excluded_cameras.is_empty());
        assert!(config.is_default());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn a_partial_document_takes_defaults_for_what_it_leaves_out() {
        let config: RestreamConfig =
            serde_json::from_value(json!({"enabled": true, "composite": {"fps": 5}})).unwrap();
        assert!(config.enabled);
        assert_eq!(config.port, DEFAULT_PORT);
        assert_eq!(config.composite.fps, 5);
        assert_eq!(config.composite.width, 1280);
        assert_eq!(config.composite.inactivity_secs, 30);
        // Unknown keys (from a newer version) are ignored.
        let newer: RestreamConfig =
            serde_json::from_value(json!({"port": 9554, "future": 1})).unwrap();
        assert_eq!(newer.port, 9554);
    }

    #[test]
    fn a_full_section_round_trips() {
        let mut config = with_login();
        config.advertise_host = Some("nvr.local".into());
        config.composite = CompositeConfig {
            width: 1920,
            height: 1080,
            fps: 15,
            codec: VideoFormat::H265,
            inactivity_secs: 60,
            excluded_cameras: vec!["cam-a".into()],
        };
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
            c.composite.excluded_cameras = vec![" a ".into(), "a".into(), " ".into(), "b".into()];
        })
        .unwrap();
        assert_eq!(saved.bind_address, "127.0.0.1");
        assert_eq!(saved.advertise_host.as_deref(), Some("nvr.local"));
        assert_eq!(saved.composite.excluded_cameras, vec!["a", "b"]);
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
        assert!(accepted(|c| c.composite.fps = 1).is_ok());
        assert!(accepted(|c| c.composite.fps = 30).is_ok());
        assert!(accepted(|c| c.composite.inactivity_secs = 5).is_ok());
        assert!(accepted(|c| c.composite.inactivity_secs = 600).is_ok());
        assert!(accepted(|c| {
            c.composite.width = 1920;
            c.composite.height = 1080;
        })
        .is_ok());

        assert!(accepted(|c| c.port = 0).is_err());
        assert!(accepted(|c| c.bind_address = "everywhere".into()).is_err());
        assert!(accepted(|c| c.advertise_host = Some("rtsp://nvr".into())).is_err());
        assert!(accepted(|c| c.advertise_host = Some("nvr:8554".into())).is_err());
        assert!(accepted(|c| c.advertise_host = Some("nvr/x".into())).is_err());
        assert!(accepted(|c| c.composite.fps = 0).is_err());
        assert!(accepted(|c| c.composite.fps = 31).is_err());
        assert!(accepted(|c| c.composite.inactivity_secs = 4).is_err());
        assert!(accepted(|c| c.composite.inactivity_secs = 601).is_err());
        assert!(accepted(|c| c.composite.width = 1000).is_err());
        assert!(accepted(|c| {
            c.composite.width = 1920;
            c.composite.height = 720;
        })
        .is_err());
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
    fn composite_inclusion_follows_the_exclusion_list() {
        let composite = CompositeConfig {
            excluded_cameras: vec!["b".into()],
            ..CompositeConfig::default()
        };
        assert!(composite.includes("a"));
        assert!(!composite.includes("b"));
    }
}
