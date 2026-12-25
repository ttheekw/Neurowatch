//! Find my camera again: a network camera whose IP address changed (a DHCP
//! lease renewed, a router or power restart, a firmware update), found again
//! by its hardware identity and moved to its new address under the same
//! camera id, so its recordings, schedules, zones, privacy masks, bookmarks
//! and events stay with it.
//!
//! This module holds the wire types of the `camera.relocate.*` methods and
//! the one configuration change they make ([`CameraConfig::moved_to`]); the
//! node's search and its safety rules live in the backend
//! (`nw-backend/src/camera_recovery.rs`).

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use crate::camera::{CameraConfig, CameraId};

/// `{}` → [`MoveList`]: the moves waiting for an administrator, and the
/// moves made lately.
pub const METHOD_LIST: &str = "camera.relocate.list";
/// `{"camera_id", "new_ip"}` → [`AppliedMove`]: take a waiting suggestion.
pub const METHOD_APPLY: &str = "camera.relocate.apply";
/// `{"camera_id", "new_ip"}` → `{"ok": true}`: never suggest that address
/// for that camera again (until the camera is searched for by hand).
pub const METHOD_DISMISS: &str = "camera.relocate.dismiss";
/// `{"camera_id"}` → [`FindResult`]: search for an offline camera now.
pub const METHOD_FIND: &str = "camera.relocate.find";

/// What tied the found device to the camera. Never its maker or model alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchedBy {
    Serial,
    Mac,
    SerialAndMac,
}

impl MatchedBy {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Serial => "serial number",
            Self::Mac => "MAC address",
            Self::SerialAndMac => "serial number and MAC address",
        }
    }
}

/// A camera found at another address, waiting for an administrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveSuggestion {
    pub camera_id: CameraId,
    pub camera_name: String,
    pub old_ip: String,
    pub new_ip: String,
    pub matched_by: MatchedBy,
    /// When it was found, in milliseconds since the Unix epoch.
    pub detected_at: i64,
}

impl MoveSuggestion {
    /// The question the desktop asks.
    pub fn prompt(&self) -> String {
        format!(
            "Camera '{}' moved to {}. Update address?",
            self.camera_name, self.new_ip
        )
    }
}

/// A move the recorder made: confirmed by an administrator, or automatic
/// for a camera that follows its address ([`CameraConfig::auto_follow_ip`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedMove {
    pub camera_id: CameraId,
    pub camera_name: String,
    pub old_ip: String,
    pub new_ip: String,
    pub automatic: bool,
    /// Milliseconds since the Unix epoch.
    pub at: i64,
}

impl AppliedMove {
    /// The event's text.
    pub fn describe(&self) -> String {
        if self.automatic {
            format!(
                "Camera '{}' moved to {} (updated automatically)",
                self.camera_name, self.new_ip
            )
        } else {
            format!(
                "Camera '{}' moved from {} to {}",
                self.camera_name, self.old_ip, self.new_ip
            )
        }
    }
}

/// `camera.relocate.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveList {
    pub pending: Vec<MoveSuggestion>,
    /// The latest moves made, newest last (a few only).
    #[serde(default)]
    pub moved: Vec<AppliedMove>,
    /// Goes up with every move made: a desktop that sees it change reloads
    /// its cameras.
    #[serde(default)]
    pub revision: u64,
}

/// How a search for one camera ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindStatus {
    /// Found at one other address, and suggested.
    Found,
    /// Found, and its address updated (the camera follows its address).
    Updated,
    /// More than one device matches: nothing is suggested.
    Ambiguous,
    /// The one match refused the camera's saved username and password; it
    /// is not asked again.
    AuthRefused,
    /// No device on the network matches.
    NotFound,
    /// Nothing identifies the camera yet (no MAC address or serial number
    /// was learned while it streamed).
    NoIdentity,
    /// One device matches but could not be confirmed (it did not answer the
    /// check): nothing is suggested.
    Unverified,
}

/// `camera.relocate.find`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindResult {
    pub status: FindStatus,
    pub camera_id: CameraId,
    /// One sentence for the operator.
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_by: Option<MatchedBy>,
}

/// Why a camera cannot be moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveError {
    /// A USB or local camera, a file, or another address without a host.
    NotNetworkCamera,
    /// Its address is a host name, not an IPv4 address: a name follows the
    /// camera by itself.
    NotIpAddress,
    /// It is already there.
    SameAddress,
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotNetworkCamera => "Only network cameras can be moved to another address.",
            Self::NotIpAddress => "The camera is configured by host name, not by IP address.",
            Self::SameAddress => "The camera already uses that address.",
        })
    }
}

impl std::error::Error for MoveError {}

/// Schemes of network camera addresses: RTSP (and `rtspsrc`'s variants),
/// HTTP(S) and RTMP.
fn is_network_scheme(scheme: &str) -> bool {
    let scheme = scheme.to_ascii_lowercase();
    scheme.starts_with("rtsp")
        || scheme.starts_with("rtmp")
        || scheme == "http"
        || scheme == "https"
}

/// The byte range of a network URL's host (brackets of an IPv6 literal
/// included), after any `user:password@` and before any `:port`.
fn host_span(url: &str) -> Option<(usize, usize)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() || !is_network_scheme(scheme) {
        return None;
    }
    let start = scheme.len() + 3;
    let authority = rest.get(..rest.find(['/', '?', '#']).unwrap_or(rest.len()))?;
    let host_from = authority.rfind('@').map_or(0, |at| at + 1);
    let host_port = authority.get(host_from..)?;
    let host_len = if host_port.starts_with('[') {
        host_port.find(']')? + 1
    } else {
        host_port.rfind(':').unwrap_or(host_port.len())
    };
    (host_len > 0).then_some((start + host_from, start + host_from + host_len))
}

/// The host of a network camera URL, without credentials, port or IPv6
/// brackets; None for anything else (a USB device, a file).
pub fn url_host(url: &str) -> Option<&str> {
    let (start, end) = host_span(url)?;
    url.get(start..end)
        .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
}

/// The IPv4 address a network camera URL names, if it names one.
pub fn url_ipv4(url: &str) -> Option<Ipv4Addr> {
    url_host(url)?.parse().ok()
}

/// `url` with its host `old_host` replaced by `new_host`; scheme,
/// credentials, port, path, query and fragment are kept as they are. None
/// when the URL is not a network URL or names another host.
pub fn replace_host(url: &str, old_host: &str, new_host: &str) -> Option<String> {
    let (start, end) = host_span(url)?;
    let host = url
        .get(start..end)?
        .trim_start_matches('[')
        .trim_end_matches(']');
    if !host.eq_ignore_ascii_case(old_host) {
        return None;
    }
    Some(format!(
        "{}{new_host}{}",
        url.get(..start)?,
        url.get(end..)?
    ))
}

impl CameraConfig {
    /// The camera moved to `new_ip`: every address of it at its old IP
    /// (main, sub and listed streams, ONVIF services) now at the new one,
    /// with the same id and every other setting. Addresses at another host
    /// are left alone.
    pub fn moved_to(&self, new_ip: Ipv4Addr) -> Result<CameraConfig, MoveError> {
        let old_host = url_host(&self.url).ok_or(MoveError::NotNetworkCamera)?;
        let old_ip: Ipv4Addr = old_host.parse().map_err(|_| MoveError::NotIpAddress)?;
        if old_ip == new_ip {
            return Err(MoveError::SameAddress);
        }
        let old = old_host.to_owned();
        let new = new_ip.to_string();
        let follow = |url: &str| replace_host(url, &old, &new);
        let mut moved = self.clone();
        moved.url = follow(&self.url).ok_or(MoveError::NotNetworkCamera)?;
        if let Some(sub) = moved.sub_url.as_mut() {
            if let Some(changed) = follow(sub) {
                *sub = changed;
            }
        }
        for stream in &mut moved.streams {
            if let Some(changed) = follow(&stream.url) {
                stream.url = changed;
            }
        }
        if let Some(onvif) = moved.onvif.as_mut() {
            if let Some(changed) = follow(&onvif.device_url) {
                onvif.device_url = changed;
            }
            for url in [onvif.events_url.as_mut(), onvif.ptz_url.as_mut()]
                .into_iter()
                .flatten()
            {
                if let Some(changed) = follow(url) {
                    *url = changed;
                }
            }
        }
        Ok(moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::{CameraStream, OnvifEndpoint};

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    #[test]
    fn hosts_are_read_from_network_urls_only() {
        assert_eq!(
            url_host("rtsp://admin:p%40ss@192.168.1.64:554/Streaming/Channels/101"),
            Some("192.168.1.64")
        );
        assert_eq!(url_host("RTSPS://10.0.0.2/live"), Some("10.0.0.2"));
        assert_eq!(url_host("http://10.0.0.2"), Some("10.0.0.2"));
        assert_eq!(url_host("rtsp://[fe80::1]:554/a"), Some("fe80::1"));
        assert_eq!(url_host("rtsp://cam.local/a"), Some("cam.local"));
        assert_eq!(url_ipv4("rtsp://cam.local/a"), None);
        assert_eq!(url_ipv4("rtsp://u:p@10.1.2.3:8554/a"), Some(ip("10.1.2.3")));
        for local in [
            "/dev/video0",
            "v4l2:///dev/video0",
            "file:///home/me/clip.mp4",
            "usb://0",
            "rtsp://",
            "rtsp://:554/a",
            "",
        ] {
            assert_eq!(url_host(local), None, "{local}");
        }
    }

    #[test]
    fn a_host_is_replaced_keeping_scheme_credentials_port_path_and_query() {
        assert_eq!(
            replace_host(
                "rtsp://admin:s3cr%3At@192.168.1.64:554/Streaming/Channels/101?transportmode=unicast#x",
                "192.168.1.64",
                "192.168.1.77"
            )
            .as_deref(),
            Some("rtsp://admin:s3cr%3At@192.168.1.77:554/Streaming/Channels/101?transportmode=unicast#x")
        );
        assert_eq!(
            replace_host("rtsps://10.0.0.2/live", "10.0.0.2", "10.0.0.9").as_deref(),
            Some("rtsps://10.0.0.9/live")
        );
        assert_eq!(
            replace_host("https://10.0.0.2:8443", "10.0.0.2", "10.0.0.9").as_deref(),
            Some("https://10.0.0.9:8443")
        );
        assert_eq!(
            replace_host("http://10.0.0.2?x=1", "10.0.0.2", "10.0.0.9").as_deref(),
            Some("http://10.0.0.9?x=1")
        );
        // A password holding "@" keeps it: the host follows the last one.
        assert_eq!(
            replace_host("rtsp://a:b@c@10.0.0.2/x", "10.0.0.2", "10.0.0.9").as_deref(),
            Some("rtsp://a:b@c@10.0.0.9/x")
        );
        // Another host, a prefix of the host, or not a network URL: nothing.
        assert_eq!(
            replace_host("rtsp://10.0.0.3/x", "10.0.0.2", "10.0.0.9"),
            None
        );
        assert_eq!(
            replace_host("rtsp://10.0.0.22/x", "10.0.0.2", "10.0.0.9"),
            None
        );
        assert_eq!(replace_host("/dev/video0", "10.0.0.2", "10.0.0.9"), None);
        // A path that happens to hold the address is not touched.
        assert_eq!(
            replace_host("rtsp://10.0.0.2/10.0.0.2/a", "10.0.0.2", "10.0.0.9").as_deref(),
            Some("rtsp://10.0.0.9/10.0.0.2/a")
        );
    }

    fn camera() -> CameraConfig {
        let mut cam = CameraConfig::new(
            "Gate",
            "rtsp://admin:pw@192.168.1.64:554/Streaming/Channels/101",
        );
        cam.id = "cam-gate".into();
        cam.sub_url = Some("rtsp://admin:pw@192.168.1.64:554/Streaming/Channels/102".into());
        cam.streams = vec![
            CameraStream {
                id: "1".into(),
                name: "Main".into(),
                url: "rtsp://192.168.1.64:554/Streaming/Channels/101".into(),
                width: Some(1920),
                height: Some(1080),
            },
            CameraStream {
                id: "2".into(),
                name: "Relay".into(),
                url: "rtsp://10.9.9.9/relay".into(),
                width: None,
                height: None,
            },
        ];
        cam.onvif = Some(OnvifEndpoint {
            device_url: "http://192.168.1.64/onvif/device_service".into(),
            events_url: Some("http://192.168.1.64/onvif/Events".into()),
            ptz_url: Some("http://192.168.1.64:8080/onvif/PTZ".into()),
            allow_password_text: true,
        });
        cam.privacy_masks = vec![crate::privacy::PrivacyMask::rect(0.1, 0.1, 0.4, 0.4)];
        cam.notes = "by the gate".into();
        cam
    }

    #[test]
    fn a_moved_camera_keeps_its_id_and_every_setting_but_its_addresses() {
        let cam = camera();
        let moved = cam.moved_to(ip("192.168.1.77")).unwrap();
        assert_eq!(moved.id, cam.id);
        assert_eq!(
            moved.url,
            "rtsp://admin:pw@192.168.1.77:554/Streaming/Channels/101"
        );
        assert_eq!(
            moved.sub_url.as_deref(),
            Some("rtsp://admin:pw@192.168.1.77:554/Streaming/Channels/102")
        );
        assert_eq!(
            moved.streams[0].url,
            "rtsp://192.168.1.77:554/Streaming/Channels/101"
        );
        assert_eq!(
            moved.streams[1].url, "rtsp://10.9.9.9/relay",
            "another host"
        );
        let onvif = moved.onvif.clone().unwrap();
        assert_eq!(onvif.device_url, "http://192.168.1.77/onvif/device_service");
        assert_eq!(
            onvif.events_url.as_deref(),
            Some("http://192.168.1.77/onvif/Events")
        );
        assert_eq!(
            onvif.ptz_url.as_deref(),
            Some("http://192.168.1.77:8080/onvif/PTZ")
        );
        assert!(onvif.allow_password_text);
        // Everything else is the same camera.
        let mut back = moved.clone();
        back.url = cam.url.clone();
        back.sub_url = cam.sub_url.clone();
        back.streams = cam.streams.clone();
        back.onvif = cam.onvif.clone();
        assert_eq!(back, cam);
    }

    #[test]
    fn cameras_without_an_ip_address_are_not_moved() {
        let usb = CameraConfig::new("USB", "/dev/video0");
        assert_eq!(
            usb.moved_to(ip("10.0.0.9")).unwrap_err(),
            MoveError::NotNetworkCamera
        );
        let named = CameraConfig::new("Named", "rtsp://cam.local/a");
        assert_eq!(
            named.moved_to(ip("10.0.0.9")).unwrap_err(),
            MoveError::NotIpAddress
        );
        let cam = camera();
        assert_eq!(
            cam.moved_to(ip("192.168.1.64")).unwrap_err(),
            MoveError::SameAddress
        );
        assert!(!MoveError::NotIpAddress.to_string().is_empty());
    }

    #[test]
    fn a_camera_without_optional_addresses_moves_its_main_url() {
        let cam = CameraConfig::new("Plain", "rtsp://10.0.0.2/live");
        let moved = cam.moved_to(ip("10.0.0.3")).unwrap();
        assert_eq!(moved.url, "rtsp://10.0.0.3/live");
        assert!(moved.sub_url.is_none() && moved.onvif.is_none() && moved.streams.is_empty());
    }

    #[test]
    fn wire_types_use_snake_case_and_read_their_own_output() {
        let suggestion = MoveSuggestion {
            camera_id: "cam-1".into(),
            camera_name: "Gate".into(),
            old_ip: "192.168.1.64".into(),
            new_ip: "192.168.1.77".into(),
            matched_by: MatchedBy::SerialAndMac,
            detected_at: 1_766_000_000_000,
        };
        let value = serde_json::to_value(&suggestion).unwrap();
        assert_eq!(value["matched_by"], "serial_and_mac");
        assert_eq!(
            serde_json::from_value::<MoveSuggestion>(value).unwrap(),
            suggestion
        );
        assert_eq!(
            suggestion.prompt(),
            "Camera 'Gate' moved to 192.168.1.77. Update address?"
        );
        let result = FindResult {
            status: FindStatus::AuthRefused,
            camera_id: "cam-1".into(),
            message: "x".into(),
            new_ip: None,
            matched_by: None,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["status"], "auth_refused");
        assert!(value.get("new_ip").is_none());
        for (status, name) in [
            (FindStatus::Found, "found"),
            (FindStatus::Updated, "updated"),
            (FindStatus::Ambiguous, "ambiguous"),
            (FindStatus::NotFound, "not_found"),
            (FindStatus::NoIdentity, "no_identity"),
            (FindStatus::Unverified, "unverified"),
        ] {
            assert_eq!(serde_json::to_value(status).unwrap(), name);
        }
        let list: MoveList = serde_json::from_value(serde_json::json!({"pending": []})).unwrap();
        assert_eq!(list, MoveList::default());
    }

    #[test]
    fn applied_moves_read_as_the_event_says() {
        let mut applied = AppliedMove {
            camera_id: "cam-1".into(),
            camera_name: "Gate".into(),
            old_ip: "192.168.1.64".into(),
            new_ip: "192.168.1.77".into(),
            automatic: false,
            at: 0,
        };
        assert_eq!(
            applied.describe(),
            "Camera 'Gate' moved from 192.168.1.64 to 192.168.1.77"
        );
        applied.automatic = true;
        assert_eq!(
            applied.describe(),
            "Camera 'Gate' moved to 192.168.1.77 (updated automatically)"
        );
        assert_eq!(MatchedBy::Mac.describe(), "MAC address");
    }
}
