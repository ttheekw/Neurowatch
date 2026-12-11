//! MQTT settings (`config.json` `mqtt`): the broker, its login, the topics
//! and Home Assistant discovery.
//!
//! The password is stored like alert channel secrets: in the private config
//! file only. `mqtt.get` never returns it ([`MqttConfig::masked`]); a client
//! sends [`KEPT_SECRET`] back to keep the stored one.

use serde::{Deserialize, Serialize};

pub use crate::alerts::KEPT_SECRET;

pub const DEFAULT_PORT: u16 = 1883;
pub const DEFAULT_TLS_PORT: u16 = 8883;
pub const DEFAULT_PREFIX: &str = "neurowatch";
pub const DEFAULT_DISCOVERY_PREFIX: &str = "homeassistant";

const FINGERPRINT_FORMAT: &str =
    "The certificate fingerprint is a SHA-256: 64 hexadecimal digits, colons optional";
const PASSWORD_FOR_NEW_ADDRESS: &str = "Enter the broker's password again for the new address";
const PASSWORD_WITHOUT_TLS: &str =
    "Enter the broker's password again to use it without an encrypted connection";
const PASSWORD_FOR_NEW_CERTIFICATE: &str =
    "Enter the broker's password again for the new certificate settings";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MqttConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The broker's host name or address, without a scheme.
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Encrypt the connection (MQTT over TLS). The broker's certificate is
    /// checked against the public certificate authorities, or against
    /// [`Self::ca_file`] or [`Self::fingerprint`] when one is set.
    #[serde(default)]
    pub tls: bool,
    /// With TLS: a PEM file (absolute path on this computer) holding the
    /// certificate authority that signed the broker's certificate, e.g. the
    /// one a Home Assistant Mosquitto broker was set up with. Only the
    /// certificates in it are trusted then, with the usual name and date
    /// checks. Empty: the public certificate authorities.
    #[serde(default)]
    pub ca_file: String,
    /// With TLS: the SHA-256 fingerprint of the broker's own certificate
    /// (`AB:CD:…`), for a broker with a self-signed certificate. Only that
    /// certificate is accepted; its name and dates are not checked, the TLS
    /// handshake still is. Empty: none.
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// Every topic starts with this, e.g. `neurowatch/front_door/person`.
    /// Give each recorder on the same broker its own.
    #[serde(default = "default_prefix")]
    pub topic_prefix: String,
    /// Announce cameras to Home Assistant (MQTT discovery).
    #[serde(default = "yes")]
    pub discovery: bool,
    #[serde(default = "default_discovery_prefix")]
    pub discovery_prefix: String,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}
fn default_prefix() -> String {
    DEFAULT_PREFIX.into()
}
fn default_discovery_prefix() -> String {
    DEFAULT_DISCOVERY_PREFIX.into()
}
fn yes() -> bool {
    true
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: DEFAULT_PORT,
            tls: false,
            ca_file: String::new(),
            fingerprint: String::new(),
            username: String::new(),
            password: String::new(),
            topic_prefix: default_prefix(),
            discovery: true,
            discovery_prefix: default_discovery_prefix(),
        }
    }
}

impl MqttConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The settings with the password replaced by [`KEPT_SECRET`].
    pub fn masked(&self) -> Self {
        let mut masked = self.clone();
        if !masked.password.is_empty() {
            masked.password = KEPT_SECRET.into();
        }
        masked
    }

    /// `changes` checked, with a password left as [`KEPT_SECRET`] taken from
    /// these (stored) settings.
    pub fn replaced_by(&self, mut changes: MqttConfig) -> Result<MqttConfig, String> {
        changes.host = changes.host.trim().to_owned();
        changes.topic_prefix = changes.topic_prefix.trim().to_owned();
        changes.discovery_prefix = changes.discovery_prefix.trim().to_owned();
        changes.ca_file = changes.ca_file.trim().to_owned();
        let fingerprint = changes.fingerprint.trim();
        if !fingerprint.is_empty() {
            changes.fingerprint = crate::camera_tls::normalize_fingerprint(fingerprint)
                .ok_or_else(|| FINGERPRINT_FORMAT.to_owned())?;
        } else {
            changes.fingerprint.clear();
        }
        if changes.password == KEPT_SECRET {
            if !self.password.is_empty() {
                if let Some(reason) = self.password_reentry(&changes) {
                    return Err(reason.into());
                }
            }
            changes.password = self.password.clone();
        }
        changes.validate()?;
        Ok(changes)
    }

    /// Why the stored password may not be kept for `changes` (already
    /// trimmed and normalized), in words; `None` when it may.
    ///
    /// The stored password goes only to the broker address it was entered
    /// for, and the saved password is not reused when the connection's trust
    /// settings change: TLS turned off, or a CA file or certificate
    /// fingerprint set, changed or cleared. Other edits (port, topics,
    /// discovery, turning TLS on) keep it.
    fn password_reentry(&self, changes: &MqttConfig) -> Option<&'static str> {
        if !changes.host.eq_ignore_ascii_case(self.host.trim()) {
            return Some(PASSWORD_FOR_NEW_ADDRESS);
        }
        if self.tls && !changes.tls {
            return Some(PASSWORD_WITHOUT_TLS);
        }
        let stored_fingerprint = self.fingerprint.trim();
        let stored_fingerprint = crate::camera_tls::normalize_fingerprint(stored_fingerprint)
            .unwrap_or_else(|| stored_fingerprint.to_owned());
        if changes.ca_file != self.ca_file.trim() || changes.fingerprint != stored_fingerprint {
            return Some(PASSWORD_FOR_NEW_CERTIFICATE);
        }
        None
    }

    /// Whether a user name or password would be sent without TLS.
    pub fn credentials_without_tls(&self) -> bool {
        !self.tls && (!self.username.is_empty() || !self.password.is_empty())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.enabled && self.host.is_empty() {
            return Err("Enter the MQTT broker's address".into());
        }
        if !self.host.is_empty() && !valid_host(&self.host) {
            return Err(
                "The broker's address is a host name or IP address, without mqtt:// or a port"
                    .into(),
            );
        }
        if self.port == 0 {
            return Err("The broker's port is 1–65535".into());
        }
        for (name, value) in [("user name", &self.username), ("password", &self.password)] {
            if value.chars().count() > 200 || value.chars().any(char::is_control) {
                return Err(format!(
                    "The MQTT {name} is at most 200 printable characters"
                ));
            }
        }
        if !self.ca_file.is_empty() {
            let path = std::path::Path::new(&self.ca_file);
            if self.ca_file.len() > 4096
                || self.ca_file.chars().any(char::is_control)
                || !path.is_absolute()
            {
                return Err("The CA certificate file is a full path to a PEM file".into());
            }
        }
        if !self.fingerprint.is_empty()
            && crate::camera_tls::normalize_fingerprint(&self.fingerprint).is_none()
        {
            return Err(FINGERPRINT_FORMAT.into());
        }
        if !self.ca_file.is_empty() && !self.fingerprint.is_empty() {
            return Err(
                "Use either a CA certificate file or a certificate fingerprint, not both".into(),
            );
        }
        valid_prefix(&self.topic_prefix).map_err(|e| format!("Topic prefix: {e}"))?;
        valid_prefix(&self.discovery_prefix)
            .map_err(|e| format!("Home Assistant discovery prefix: {e}"))?;
        Ok(())
    }
}

fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'))
        && !host.contains("://")
        // A port goes in its own field; an IPv6 address is written in brackets.
        && (host.starts_with('[') || !host.contains(':'))
}

/// 1–64 characters of letters, digits, `_`, `-` and inner `/`; no MQTT
/// wildcards, no empty levels.
fn valid_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() || prefix.len() > 64 {
        return Err("use 1–64 characters".into());
    }
    if !prefix
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/'))
    {
        return Err("use letters, digits, _, - and /".into());
    }
    if prefix.split('/').any(str::is_empty) {
        return Err("no empty level (// or a / at either end)".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled() -> MqttConfig {
        MqttConfig {
            enabled: true,
            host: "broker.local".into(),
            username: "nw".into(),
            password: "s3cret".into(),
            ..MqttConfig::default()
        }
    }

    #[test]
    fn a_kept_password_never_goes_to_another_broker() {
        // Security review 2026-11-20, finding 6.
        let stored = enabled();
        let moved = MqttConfig {
            host: "broker.attacker.example".into(),
            ..stored.masked()
        };
        let refused = stored.replaced_by(moved).unwrap_err();
        assert!(refused.contains("again for the new address"), "{refused}");
        let retyped = MqttConfig {
            host: "broker.attacker.example".into(),
            password: "typed".into(),
            ..stored.masked()
        };
        assert_eq!(stored.replaced_by(retyped).unwrap().password, "typed");
        let same = MqttConfig {
            host: " BROKER.local ".into(),
            ..stored.masked()
        };
        assert_eq!(stored.replaced_by(same).unwrap().password, "s3cret");
    }

    fn ca_path(name: &str) -> String {
        if cfg!(windows) {
            format!(r"C:\certs\{name}")
        } else {
            format!("/etc/neurowatch/{name}")
        }
    }

    /// Stored settings with TLS on, a login and the given trust.
    fn over_tls(ca_file: &str, fingerprint: &str) -> MqttConfig {
        MqttConfig {
            tls: true,
            port: DEFAULT_TLS_PORT,
            ca_file: ca_file.into(),
            fingerprint: fingerprint.into(),
            ..enabled()
        }
    }

    #[test]
    fn a_kept_password_is_asked_for_again_when_the_trust_settings_change() {
        let hex = "ab".repeat(32);
        let other_hex = "cd".repeat(32);
        let pinned = ["AB"; 32].join(":");
        let cases: Vec<(&str, MqttConfig, MqttConfig, &str)> = vec![
            (
                "TLS turned off",
                over_tls("", ""),
                MqttConfig {
                    tls: false,
                    port: DEFAULT_PORT,
                    ..over_tls("", "").masked()
                },
                "without an encrypted connection",
            ),
            (
                "TLS turned off with a CA file",
                over_tls(&ca_path("ca.crt"), ""),
                MqttConfig {
                    tls: false,
                    ..over_tls(&ca_path("ca.crt"), "").masked()
                },
                "without an encrypted connection",
            ),
            (
                "CA file set",
                over_tls("", ""),
                MqttConfig {
                    ca_file: ca_path("ca.crt"),
                    ..over_tls("", "").masked()
                },
                "new certificate settings",
            ),
            (
                "CA file changed",
                over_tls(&ca_path("ca.crt"), ""),
                MqttConfig {
                    ca_file: ca_path("other.crt"),
                    ..over_tls(&ca_path("ca.crt"), "").masked()
                },
                "new certificate settings",
            ),
            (
                "CA file cleared",
                over_tls(&ca_path("ca.crt"), ""),
                MqttConfig {
                    ca_file: String::new(),
                    ..over_tls(&ca_path("ca.crt"), "").masked()
                },
                "new certificate settings",
            ),
            (
                "fingerprint set",
                over_tls("", ""),
                MqttConfig {
                    fingerprint: hex.clone(),
                    ..over_tls("", "").masked()
                },
                "new certificate settings",
            ),
            (
                "fingerprint changed",
                over_tls("", &pinned),
                MqttConfig {
                    fingerprint: other_hex,
                    ..over_tls("", &pinned).masked()
                },
                "new certificate settings",
            ),
            (
                "fingerprint cleared",
                over_tls("", &pinned),
                MqttConfig {
                    fingerprint: String::new(),
                    ..over_tls("", &pinned).masked()
                },
                "new certificate settings",
            ),
        ];
        for (name, stored, changes, words) in cases {
            let refused = stored.replaced_by(changes.clone()).unwrap_err();
            assert!(refused.contains("password again"), "{name}: {refused}");
            assert!(refused.contains(words), "{name}: {refused}");
            // Typed again, the same change is saved with the new password.
            let retyped = MqttConfig {
                password: "typed".into(),
                ..changes
            };
            let saved = stored.replaced_by(retyped).unwrap();
            assert_eq!(saved.password, "typed", "{name}");
        }
    }

    #[test]
    fn a_kept_password_stays_for_edits_that_keep_the_trust_settings() {
        let pinned = ["AB"; 32].join(":");
        let stored = over_tls("", &pinned);
        let kept = |changes: MqttConfig| stored.replaced_by(changes).map(|c| c.password);
        let masked = stored.masked();
        assert_eq!(kept(masked.clone()).unwrap(), "s3cret", "nothing changed");
        assert_eq!(
            kept(MqttConfig {
                topic_prefix: "site-a/neurowatch".into(),
                discovery: false,
                discovery_prefix: "ha".into(),
                port: 18883,
                username: "other".into(),
                enabled: false,
                ..masked.clone()
            })
            .unwrap(),
            "s3cret",
            "topics, discovery, port, user name and switching off keep it"
        );
        // The same fingerprint written another way is the same trust.
        assert_eq!(
            kept(MqttConfig {
                fingerprint: format!(" {} ", "ab".repeat(32)),
                ..masked.clone()
            })
            .unwrap(),
            "s3cret"
        );
        // The same CA file with spaces around it is the same trust.
        let with_ca = over_tls(&ca_path("ca.crt"), "");
        assert_eq!(
            with_ca
                .replaced_by(MqttConfig {
                    ca_file: format!("  {} ", ca_path("ca.crt")),
                    ..with_ca.masked()
                })
                .unwrap()
                .password,
            "s3cret"
        );
        // Turning TLS on is not a change that needs it.
        let plain = enabled();
        assert_eq!(
            plain
                .replaced_by(MqttConfig {
                    tls: true,
                    port: DEFAULT_TLS_PORT,
                    ..plain.masked()
                })
                .unwrap()
                .password,
            "s3cret"
        );
        // Without a stored password there is nothing to re-enter.
        let anonymous = MqttConfig {
            password: String::new(),
            ..stored.clone()
        };
        let off = anonymous
            .replaced_by(MqttConfig {
                tls: false,
                fingerprint: String::new(),
                ..anonymous.masked()
            })
            .unwrap();
        assert!(!off.tls && off.password.is_empty());
    }

    /// Sections saved before the certificate options (and one edited by hand
    /// with a fingerprint in another form) keep their password on a save
    /// that changes nothing about the connection.
    #[test]
    fn an_earlier_section_keeps_its_password_when_saved_unchanged() {
        for old in [
            serde_json::json!({
                "enabled": true, "host": "192.168.1.10", "port": 1883, "tls": false,
                "username": "nw", "password": "s3cret"
            }),
            serde_json::json!({
                "enabled": true, "host": "mqtt.example.com", "port": 8883, "tls": true,
                "username": "nw", "password": "s3cret"
            }),
            serde_json::json!({
                "enabled": true, "host": "ha.local", "port": 8883, "tls": true,
                "username": "nw", "password": "s3cret", "fingerprint": "ab".repeat(32)
            }),
        ] {
            let stored: MqttConfig = serde_json::from_value(old.clone()).unwrap();
            let saved = stored.replaced_by(stored.masked()).unwrap();
            assert_eq!(saved.password, "s3cret", "{old}");
            assert_eq!(
                saved
                    .replaced_by(MqttConfig {
                        topic_prefix: "site-b".into(),
                        ..saved.masked()
                    })
                    .unwrap()
                    .password,
                "s3cret",
                "{old}"
            );
        }
    }

    #[test]
    fn the_password_is_never_returned_and_kept_when_sent_back_masked() {
        let stored = enabled();
        let masked = stored.masked();
        assert_eq!(masked.password, KEPT_SECRET);
        let saved = stored.replaced_by(masked).unwrap();
        assert_eq!(saved.password, "s3cret");
        let changed = stored
            .replaced_by(MqttConfig {
                password: "new".into(),
                ..enabled()
            })
            .unwrap();
        assert_eq!(changed.password, "new");
        assert_eq!(MqttConfig::default().masked().password, "");
    }

    #[test]
    fn settings_are_checked() {
        let bad = |change: fn(&mut MqttConfig)| {
            let mut config = enabled();
            change(&mut config);
            config.validate().is_err()
        };
        assert!(enabled().validate().is_ok());
        assert!(bad(|c| c.host.clear()));
        assert!(bad(|c| c.host = "mqtt://broker".into()));
        assert!(bad(|c| c.host = "broker:1883".into()));
        assert!(bad(|c| c.port = 0));
        assert!(bad(|c| c.topic_prefix = "home/#".into()));
        assert!(bad(|c| c.topic_prefix = "/neurowatch".into()));
        assert!(bad(|c| c.discovery_prefix = String::new()));
        assert!(!bad(|c| c.topic_prefix = "site-a/neurowatch".into()));
        assert!(!bad(|c| c.host = "[fd00::1]".into()));
        // Switched off, nothing is required.
        assert!(MqttConfig::default().validate().is_ok());
    }

    #[test]
    fn a_stored_document_takes_defaults_for_what_it_leaves_out() {
        let config: MqttConfig =
            serde_json::from_value(serde_json::json!({"enabled": true, "host": "h"})).unwrap();
        assert_eq!(config.port, 1883);
        assert_eq!(config.topic_prefix, "neurowatch");
        assert!(config.discovery);
        assert_eq!(config.discovery_prefix, "homeassistant");
        assert!(config.ca_file.is_empty() && config.fingerprint.is_empty());
    }

    /// A section saved before the broker certificate options keeps working as
    /// it was: no switch to TLS, nothing to trust but what it had.
    #[test]
    fn a_section_saved_by_an_earlier_version_loads_unchanged() {
        let old = serde_json::json!({
            "enabled": true, "host": "192.168.1.10", "port": 1883, "tls": false,
            "username": "nw", "password": "s3cret", "topic_prefix": "neurowatch",
            "discovery": true, "discovery_prefix": "homeassistant"
        });
        let config: MqttConfig = serde_json::from_value(old).unwrap();
        assert!(!config.tls && config.port == 1883);
        assert!(config.ca_file.is_empty() && config.fingerprint.is_empty());
        assert!(config.validate().is_ok());
        let public_ca: MqttConfig = serde_json::from_value(
            serde_json::json!({"enabled": true, "host": "mqtt.example.com", "port": 8883, "tls": true}),
        )
        .unwrap();
        assert!(public_ca.tls && public_ca.ca_file.is_empty() && public_ca.fingerprint.is_empty());
        assert!(MqttConfig::default().is_default());
    }

    #[test]
    fn a_ca_file_or_a_fingerprint_is_checked_and_kept_in_one_form() {
        let ca_file = if cfg!(windows) {
            r"C:\certs\ca.crt"
        } else {
            "/etc/neurowatch/ca.crt"
        };
        let saved = enabled()
            .replaced_by(MqttConfig {
                tls: true,
                ca_file: format!("  {ca_file} "),
                ..enabled()
            })
            .unwrap();
        assert_eq!(saved.ca_file, ca_file);
        let hex = "ab".repeat(32);
        let pinned = enabled()
            .replaced_by(MqttConfig {
                tls: true,
                fingerprint: format!(" {hex} "),
                ..enabled()
            })
            .unwrap();
        assert_eq!(pinned.fingerprint, ["AB"; 32].join(":"));
        let refused = |change: MqttConfig| enabled().replaced_by(change).unwrap_err();
        let relative = refused(MqttConfig {
            ca_file: "ca.crt".into(),
            ..enabled()
        });
        assert!(relative.contains("full path"), "{relative}");
        let short = refused(MqttConfig {
            fingerprint: "AB:CD".into(),
            ..enabled()
        });
        assert!(short.contains("SHA-256"), "{short}");
        let both = refused(MqttConfig {
            ca_file: ca_file.into(),
            fingerprint: hex,
            ..enabled()
        });
        assert!(both.contains("not both"), "{both}");
        let blank = enabled()
            .replaced_by(MqttConfig {
                fingerprint: "   ".into(),
                ..enabled()
            })
            .unwrap();
        assert!(blank.fingerprint.is_empty());
    }

    #[test]
    fn a_login_without_tls_is_noticed() {
        assert!(enabled().credentials_without_tls());
        let password_only = MqttConfig {
            username: String::new(),
            ..enabled()
        };
        assert!(password_only.credentials_without_tls());
        let anonymous = MqttConfig {
            username: String::new(),
            password: String::new(),
            ..enabled()
        };
        assert!(!anonymous.credentials_without_tls());
        let tls = MqttConfig {
            tls: true,
            ..enabled()
        };
        assert!(!tls.credentials_without_tls());
    }
}
