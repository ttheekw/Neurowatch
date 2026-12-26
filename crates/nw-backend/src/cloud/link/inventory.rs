//! Allowlisted camera inventory reported to NeuroWatch Cloud.
//!
//! Only an opaque camera id, a display name, a coarse status, whether local
//! recording is on, which of its streams browser live view can forward
//! (with their codecs once seen) and each stream's picture size and measured
//! frame rate and bitrate (which Cloud Backup qualities fit it) ever leave
//! the node. Stream URLs, credentials,
//! network addresses and storage paths are never read into this type; unsafe
//! display names are replaced rather than sent. Since 2026-11-17 also the
//! camera's hardware (MAC, serial, maker, model: `camera_identity`), so the
//! cloud notices another camera put in the same place.

use std::collections::{BTreeMap, HashMap, HashSet};

use nw_core::camera::CameraConfig;
use serde::Serialize;

/// The operating system's timezone as an IANA name ("Asia/Colombo"), for the
/// recorder's system time zone (`local_time`, and through it the inventory's
/// `timezone`); `None` when it cannot be read or is not a plain
/// name of at most 64 characters. Reads `/etc/localtime`, or on Windows the
/// zone's id through Win32 (`windows_zone`, never WinRT: that crashed 0.1.12):
/// cheap, and not cached so a changed zone follows on the next report.
pub fn system_timezone() -> Option<String> {
    #[cfg(windows)]
    let name = super::windows_zone::current();
    #[cfg(not(windows))]
    let name = iana_time_zone::get_timezone().ok();
    name.filter(|name| is_timezone_name(name))
}

/// The recorder's time zone for the inventory's `timezone`: the IANA name of
/// the zone its local times follow (`local_time::effective`), so the portal's
/// email alert times and quota day follow the recorder's time zone setting.
/// That is the setting when one is chosen, else the system zone as the
/// clock reads it: `TZ` when it is set (a container's usual way, `TZ` being
/// an IANA name), else the operating system's zone. `None` when that zone has
/// no IANA name (a POSIX `TZ` rule) or nothing sets a zone at all, as before.
/// Read again on every report, so a changed setting follows on the next one.
pub fn recorder_timezone() -> Option<String> {
    reported_timezone(crate::local_time::effective())
}

/// The inventory's `timezone` for the effective zone `zone`.
pub(crate) fn reported_timezone(zone: crate::local_time::EffectiveZone) -> Option<String> {
    // With nothing setting a zone the C library uses UTC; that is a guess,
    // not a zone the recorder was given, so it is left out as before.
    if zone.source == crate::local_time::ZoneSource::Utc {
        return None;
    }
    zone.name.filter(|name| is_timezone_name(name))
}

/// A plausible IANA name: 1 to 64 characters of letters, digits and `/ _ + -`.
pub(crate) fn is_timezone_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'+' | b'-'))
}

/// Matches the cloud's `MAX_CAMERAS`.
pub const MAX_REPORTED_CAMERAS: usize = 256;
const MAX_NAME_CHARS: usize = 64;

/// The streams browser live view can forward (`"main"`, `"sub"`), each with
/// its codec (`"h264"`, `"h265"`) once seen, else `null`. A stream left out
/// cannot be watched in a browser.
pub type LiveStreams = BTreeMap<&'static str, Option<&'static str>>;

/// A stream's picture size and measured rates, as last seen (`"main"`,
/// `"sub"`); a stream not seen yet is left out.
pub type StreamVideos = BTreeMap<&'static str, StreamVideo>;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct StreamVideo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Pictures a second, to a tenth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
}

impl From<crate::streams::VideoFormat> for StreamVideo {
    fn from(format: crate::streams::VideoFormat) -> Self {
        Self {
            width: format.width.filter(|w| (1..=16_384).contains(w)),
            height: format.height.filter(|h| (1..=16_384).contains(h)),
            // Rounded first, then checked: 0.04 fps (a stream that barely
            // delivered) rounded to 0.0, which portals before 2026-11-30
            // refused, and with it the whole inventory, on every report.
            fps: format
                .fps
                .filter(|fps| fps.is_finite())
                .map(|fps| (fps * 10.0).round() / 10.0)
                .filter(|fps| *fps > 0.0 && *fps <= 1000.0),
            bitrate_bps: format.video_bps.filter(|bps| *bps <= 10_000_000_000),
        }
    }
}

/// That this recorder can transcode H.265 for a browser that cannot play it,
/// and how: the encoder a transcode would use now (`VA-API`, `NVENC`,
/// `Quick Sync`, `Media Foundation`, `V4L2`, or `CPU`: the VP8 fallback).
/// Sent for a camera with an H.265 stream; a recorder without this field
/// cannot transcode, and the portal then falls back (an H.264 sub stream).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct TranscodeSupport {
    pub encoder: &'static str,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CameraSnapshot {
    pub camera_id: String,
    pub name: String,
    pub status: &'static str,
    pub recording: bool,
    /// Left out when not known, so the cloud keeps its earlier assumption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveStreams>,
    /// Left out unless a stream of the camera is H.265 (see [`TranscodeSupport`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcode: Option<TranscodeSupport>,
    /// Left out when no stream has been seen yet. (Not `video`: the cloud
    /// refuses that key anywhere, as a guard against media in reports.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formats: Option<StreamVideos>,
    /// Which physical camera this is, when known (`camera_identity`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<crate::camera_identity::CameraHardware>,
    /// Over the free edition's camera limit: kept but not run, so not
    /// ticketed or charged. Left out when false (the signed payload then
    /// matches what a portal without the field expects).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    /// What a rule can name on this camera: the kinds its own ONVIF events
    /// offer and the plugins bound to it that raise events (`event_sources`).
    /// Left out until known, and when the portal refused it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_sources: Option<crate::event_sources::CameraSources>,
}

/// Build the cloud snapshot from local config and supervisor states.
#[cfg(test)]
pub fn camera_inventory(
    cameras: &[CameraConfig],
    states: &HashMap<String, String>,
) -> Vec<CameraSnapshot> {
    camera_inventory_with_live(cameras, states, |_| None, |_| None, |_| None)
}

/// [`camera_inventory`], also reporting each camera's live streams.
pub fn camera_inventory_with_live(
    cameras: &[CameraConfig],
    states: &HashMap<String, String>,
    live: impl Fn(&CameraConfig) -> Option<LiveStreams>,
    formats: impl Fn(&CameraConfig) -> Option<StreamVideos>,
    hardware: impl Fn(&CameraConfig) -> Option<crate::camera_identity::CameraHardware>,
) -> Vec<CameraSnapshot> {
    let cameras = cameras
        .get(..cameras.len().min(MAX_REPORTED_CAMERAS))
        .unwrap_or(cameras);
    // Ids and names come from configuration order (a replacement id such as
    // `camera-3` must not change); the list is then in wall order, so the
    // portal's plan, which serves the first cameras reported, serves the ones
    // a free build would run.
    let mut listed: Vec<Option<CameraSnapshot>> = cameras
        .iter()
        .zip(reported_ids(cameras))
        .enumerate()
        .map(|(index, (camera, camera_id))| {
            Some(CameraSnapshot {
                camera_id,
                name: safe_name(&camera.name, index),
                status: cloud_status(states.get(&camera.id).map(String::as_str)),
                // Recording now: a segment is open. The camera's own switch is
                // not enough — "record all cameras" records cameras with it off,
                // and an offline camera records nothing.
                recording: states.get(&camera.id).map(String::as_str) == Some("recording_ready"),
                live: live(camera),
                transcode: None,
                formats: formats(camera).filter(|streams| !streams.is_empty()),
                hardware: hardware(camera).filter(|found| !found.is_empty()),
                held: false,
                event_sources: None,
            })
        })
        .collect();
    crate::edition::wall_order(cameras)
        .into_iter()
        .filter_map(|index| listed.get_mut(index).and_then(Option::take))
        .collect()
}

/// Report `held` cameras (by local id) after the running ones, marked
/// `held`: `cameras` came from [`camera_inventory_with_live`] over the
/// running cameras followed by the held ones. The running ones keep their
/// order, so the portal's plan still serves the first of them.
pub fn mark_held(cameras: &mut [CameraSnapshot], held_reported_ids: &HashSet<String>) {
    for camera in cameras.iter_mut() {
        camera.held = held_reported_ids.contains(&camera.camera_id);
    }
    cameras.sort_by_key(|camera| camera.held);
}

/// Set each camera's `event_sources`: `sources` is keyed by the camera's
/// reported id (a camera it has no entry for reports none).
pub fn report_event_sources(
    cameras: &mut [CameraSnapshot],
    mut sources: HashMap<String, crate::event_sources::CameraSources>,
) {
    for camera in cameras {
        camera.event_sources = sources.remove(&camera.camera_id);
    }
}

/// Says on every camera with an H.265 stream that this recorder can
/// transcode it, with `encoder` (see [`TranscodeSupport`]).
pub fn report_transcode(cameras: &mut [CameraSnapshot], encoder: &'static str) {
    for camera in cameras {
        let h265 = camera
            .live
            .as_ref()
            .is_some_and(|live| live.values().any(|codec| *codec == Some("h265")));
        camera.transcode = h265.then_some(TranscodeSupport { encoder });
    }
}

/// The id each camera is reported under, in order: its own id when that is
/// opaque, else a replacement such as `camera-3`.
fn reported_ids(cameras: &[CameraConfig]) -> Vec<String> {
    // Ids that are reported as-is; a replacement must not reuse one, because
    // the cloud rejects a whole snapshot that repeats a camera id.
    let mut used: HashSet<String> = cameras
        .iter()
        .filter(|camera| is_opaque_id(&camera.id))
        .map(|camera| camera.id.clone())
        .collect();
    cameras
        .iter()
        .enumerate()
        .map(|(index, camera)| {
            if is_opaque_id(&camera.id) {
                camera.id.clone()
            } else {
                replacement_id(index, &mut used)
            }
        })
        .collect()
}

/// Local camera id → the id the inventory reports it under, so other cloud
/// reports name cameras the way the portal knows them.
pub fn reported_camera_ids(cameras: &[CameraConfig]) -> HashMap<String, String> {
    let cameras = cameras
        .get(..cameras.len().min(MAX_REPORTED_CAMERAS))
        .unwrap_or(cameras);
    cameras
        .iter()
        .map(|camera| camera.id.clone())
        .zip(reported_ids(cameras))
        .collect()
}

fn cloud_status(state: Option<&str>) -> &'static str {
    match state {
        Some("streaming" | "recording_ready") => "streaming",
        Some("connecting") => "connecting",
        Some("reconnecting") => "reconnecting",
        // The portal knows no "unauthorized" (wrong password) and no
        // "certificate_changed": errors.
        Some(
            "error"
            | "teardown_failed"
            | crate::pipeline::supervisor::UNAUTHORIZED
            | crate::pipeline::supervisor::CERTIFICATE_CHANGED,
        ) => "error",
        Some("offline") => "offline",
        _ => "stopped",
    }
}

pub(crate) fn is_opaque_camera_id(id: &str) -> bool {
    is_opaque_id(id)
}

fn is_opaque_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn replacement_id(index: usize, used: &mut HashSet<String>) -> String {
    let base = format!("camera-{}", index + 1);
    let mut candidate = base.clone();
    let mut suffix = 2;
    while used.contains(&candidate) {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    used.insert(candidate.clone());
    candidate
}

fn safe_name(name: &str, index: usize) -> String {
    plain_name(name).unwrap_or_else(|| format!("Camera {}", index + 1))
}

/// `name` as the portal takes one, or `None` for one that could hold an
/// address or a login.
pub fn plain_name(name: &str) -> Option<String> {
    let name: String = name.trim().chars().take(MAX_NAME_CHARS).collect();
    let name = name.trim_end();
    let unsafe_text = name.is_empty()
        || name.contains("://")
        || name.contains('@')
        || name.chars().any(char::is_control)
        || contains_ipv4(name);
    (!unsafe_text).then(|| name.to_owned())
}

/// True if the text contains four dot-separated groups of 1–3 digits.
fn contains_ipv4(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .any(|token| {
            let groups: Vec<&str> = token.split('.').collect();
            groups.len() >= 4
                && groups
                    .windows(4)
                    .any(|w| w.iter().all(|g| (1..=3).contains(&g.len())))
        })
}

/// Most recorded ranges reported per camera; matches the cloud's limit.
pub const MAX_COVERAGE_RANGES: usize = 500;

/// When one camera has local recordings: whole-second UTC ranges only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CameraCoverage {
    pub camera_id: String,
    pub ranges: Vec<RecordedRange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecordedRange {
    pub start_at: String,
    pub end_at: String,
}

/// Build the cloud coverage report from millisecond ranges per camera.
///
/// Ranges round inwards to whole seconds, so everything reported is really
/// recorded. Cameras whose local id is not an opaque id are left out: the
/// inventory reports them under a replacement id that coverage cannot match.
pub fn camera_coverage(cameras: Vec<(String, Vec<(i64, i64)>)>) -> Vec<CameraCoverage> {
    cameras
        .into_iter()
        .filter(|(camera_id, _)| is_opaque_id(camera_id))
        .take(MAX_REPORTED_CAMERAS)
        .filter_map(|(camera_id, ranges)| {
            let mut ranges: Vec<RecordedRange> = ranges
                .into_iter()
                .filter_map(|(start_ms, end_ms)| {
                    let start =
                        start_ms.div_euclid(1000) + i64::from(start_ms.rem_euclid(1000) != 0);
                    let end = end_ms.div_euclid(1000);
                    if end <= start {
                        return None;
                    }
                    Some(RecordedRange {
                        start_at: utc_second(start)?,
                        end_at: utc_second(end)?,
                    })
                })
                .collect();
            let excess = ranges.len().saturating_sub(MAX_COVERAGE_RANGES);
            ranges.drain(..excess);
            (!ranges.is_empty()).then_some(CameraCoverage { camera_id, ranges })
        })
        .collect()
}

fn utc_second(seconds: i64) -> Option<String> {
    let at = time::OffsetDateTime::from_unix_timestamp(seconds).ok()?;
    at.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

#[cfg(test)]
mod status_tests {
    use super::cloud_status;

    #[test]
    fn cameras_are_reported_in_wall_order_with_their_own_ids() {
        use super::{camera_inventory, reported_camera_ids, CameraConfig, HashMap};
        use nw_core::camera::WallPosition;
        let camera = |id: &str, place: Option<(u32, u32, u32)>| {
            let mut camera = CameraConfig::new(id, format!("rtsp://cam.invalid/{id}"));
            camera.id = id.into();
            camera.wall_position = place.map(|(page, row, col)| WallPosition {
                page,
                row,
                col,
                row_span: 1,
                col_span: 1,
            });
            camera
        };
        let cameras = vec![
            camera("6ba7b810-9dad-11d1-80b4-00c04fd430c1", None),
            camera("6ba7b810-9dad-11d1-80b4-00c04fd430c2", Some((1, 0, 0))),
            camera("6ba7b810-9dad-11d1-80b4-00c04fd430c3", Some((0, 1, 0))),
            camera("6ba7b810-9dad-11d1-80b4-00c04fd430c4", Some((0, 0, 1))),
            camera("cam 5", None),
        ];
        let ids: Vec<String> = camera_inventory(&cameras, &HashMap::new())
            .into_iter()
            .map(|c| c.camera_id)
            .collect();
        let reported = reported_camera_ids(&cameras);
        assert_eq!(
            ids,
            [
                "6ba7b810-9dad-11d1-80b4-00c04fd430c4",
                "6ba7b810-9dad-11d1-80b4-00c04fd430c3",
                "6ba7b810-9dad-11d1-80b4-00c04fd430c2",
                "6ba7b810-9dad-11d1-80b4-00c04fd430c1",
                reported["cam 5"].as_str(),
            ],
            "placed by page, row and column, then unplaced in configuration order"
        );
    }

    #[test]
    fn a_camera_refusing_its_password_is_an_error_to_the_portal() {
        // The portal accepts only its own states; an unknown one would refuse
        // the whole inventory.
        assert_eq!(cloud_status(Some("unauthorized")), "error");
        assert_eq!(cloud_status(Some("certificate_changed")), "error");
        assert_eq!(cloud_status(Some("offline")), "offline");
        assert_eq!(cloud_status(Some("recording_ready")), "streaming");
    }

    #[test]
    fn held_cameras_are_reported_last_and_marked_and_the_field_is_absent_when_false() {
        use super::{camera_inventory, mark_held, reported_camera_ids, CameraConfig, HashMap};
        let camera = |id: &str| {
            let mut camera = CameraConfig::new(id, format!("rtsp://cam.invalid/{id}"));
            camera.id = id.into();
            camera
        };
        // Two running, one held that sorts between them in configuration order.
        let all = vec![camera("run-1"), camera("run-2"), camera("held-1")];
        let held: std::collections::HashSet<String> = ["held-1"]
            .iter()
            .filter_map(|id| reported_camera_ids(&all).get(*id).cloned())
            .collect();
        let mut cameras = camera_inventory(&all, &HashMap::new());
        mark_held(&mut cameras, &held);
        let order: Vec<(&str, bool)> = cameras
            .iter()
            .map(|c| (c.camera_id.as_str(), c.held))
            .collect();
        assert_eq!(
            order,
            [("run-1", false), ("run-2", false), ("held-1", true)]
        );
        // The portal signs and compares what is sent: `held` is present only
        // when true, so a recorder under the limit sends the same JSON as before.
        let sent = serde_json::to_value(&cameras).unwrap();
        assert!(sent[0].get("held").is_none() && sent[1].get("held").is_none());
        assert_eq!(sent[2]["held"], true);
    }
}

#[cfg(test)]
mod timezone_tests {
    use super::{recorder_timezone, reported_timezone, system_timezone};
    use crate::local_time::{self, testing, EffectiveZone, ZoneSource};
    use time::OffsetDateTime;

    /// The inventory's `timezone` with the system zone read from `tz` and
    /// `system` (the setting in force is the real one).
    fn reported_with(tz: Option<&str>, system: Option<&str>) -> Option<String> {
        reported_timezone(local_time::effective_at_with(
            OffsetDateTime::now_utc(),
            tz,
            system,
        ))
    }

    #[test]
    fn a_chosen_time_zone_is_reported_whatever_the_system_says() {
        let _zone = testing::change_blocking();
        local_time::set_zone(Some("Asia/Tokyo")).expect("valid");
        for (tz, system) in [
            (None, None),
            (None, Some("Europe/Berlin")),
            (Some("America/New_York"), Some("Europe/Berlin")),
            (Some("EST5EDT"), None),
            (Some(""), None),
        ] {
            assert_eq!(
                reported_with(tz, system).as_deref(),
                Some("Asia/Tokyo"),
                "TZ {tz:?}, system {system:?}"
            );
        }
    }

    #[test]
    fn without_a_setting_the_system_zone_is_reported() {
        let _zone = testing::change_blocking();
        assert_eq!(
            reported_with(None, Some("Europe/Berlin")).as_deref(),
            Some("Europe/Berlin")
        );
        assert_eq!(
            reported_with(None, Some("America/Argentina/Buenos_Aires")).as_deref(),
            Some("America/Argentina/Buenos_Aires")
        );
        // Nothing sets a zone: the clock is UTC by default, not by choice,
        // so nothing is reported, as before.
        assert_eq!(reported_with(None, None), None);
    }

    /// A container: no system zone (`/etc/localtime` removed), `TZ` set.
    #[cfg(unix)]
    #[test]
    fn without_a_system_zone_an_iana_tz_value_is_reported() {
        let _zone = testing::change_blocking();
        for tz in [
            "Asia/Tokyo",
            ":Asia/Tokyo",
            "/usr/share/zoneinfo/Asia/Tokyo",
        ] {
            assert_eq!(
                reported_with(Some(tz), None).as_deref(),
                Some("Asia/Tokyo"),
                "{tz}"
            );
        }
        // The C library reads `TZ` before the system's zone: so does this.
        assert_eq!(
            reported_with(Some("America/New_York"), Some("Europe/Berlin")).as_deref(),
            Some("America/New_York")
        );
        // A POSIX rule, an unknown name or an empty TZ (UTC) has no IANA name.
        for tz in ["JST-9", "EST5EDT,M3.2.0/2,M11.1.0/2", "Mars/Base", ""] {
            assert_eq!(reported_with(Some(tz), None), None, "{tz:?}");
            assert_eq!(
                reported_with(Some(tz), Some("Europe/Berlin")),
                None,
                "{tz:?}: the clock follows TZ, not the system zone"
            );
        }
    }

    #[test]
    fn only_plain_names_from_a_chosen_or_given_zone_are_reported() {
        let zone = |name: Option<&str>, source| EffectiveZone {
            name: name.map(str::to_owned),
            source,
            utc_offset_minutes: 0,
            abbreviation: "UTC".into(),
        };
        assert_eq!(
            reported_timezone(zone(Some("Asia/Tokyo"), ZoneSource::Setting)).as_deref(),
            Some("Asia/Tokyo")
        );
        assert_eq!(
            reported_timezone(zone(Some("Etc/UTC"), ZoneSource::System)).as_deref(),
            Some("Etc/UTC")
        );
        assert_eq!(
            reported_timezone(zone(Some("UTC"), ZoneSource::Tz)).as_deref(),
            Some("UTC")
        );
        assert_eq!(reported_timezone(zone(None, ZoneSource::Tz)), None);
        assert_eq!(reported_timezone(zone(Some("UTC"), ZoneSource::Utc)), None);
        assert_eq!(
            reported_timezone(zone(Some("Not A Zone"), ZoneSource::System)),
            None
        );
        let long = format!("America/{}", "A".repeat(64));
        assert_eq!(
            reported_timezone(zone(Some(&long), ZoneSource::System)),
            None
        );
    }

    /// Through the real resolver: each report reads the zone again, so a
    /// changed or cleared setting is what the next report carries.
    #[test]
    fn the_reported_zone_follows_the_setting_live() {
        let _zone = testing::change_blocking();
        let system = recorder_timezone();
        local_time::set_zone(Some("Pacific/Chatham")).expect("valid");
        assert_eq!(recorder_timezone().as_deref(), Some("Pacific/Chatham"));
        local_time::set_zone(Some("america/new_york")).expect("valid");
        assert_eq!(recorder_timezone().as_deref(), Some("America/New_York"));
        local_time::set_zone(Some("")).expect("cleared");
        let cleared = recorder_timezone();
        assert_eq!(cleared, system, "back to the system zone");
        local_time::set_zone(Some("Asia/Kolkata")).expect("valid");
        assert_eq!(recorder_timezone().as_deref(), Some("Asia/Kolkata"));
        local_time::set_zone(None).expect("cleared");
        assert_eq!(recorder_timezone(), system);

        // Without a setting it is the system zone as the clock reads it.
        if std::env::var_os("TZ").is_none() || cfg!(not(unix)) {
            let expected = system_timezone()
                .map(|name| local_time::validate(&name).ok().flatten().unwrap_or(name));
            assert_eq!(cleared, expected);
        }
    }
}
